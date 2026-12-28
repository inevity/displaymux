use super::{
    Capture, CaptureContext, CaptureError, CaptureEvent, CaptureSource, Position,
    error::MacosCaptureCreationError,
};
use bitflags::bitflags;
use core_foundation::{
    base::{CFRelease, TCFType, kCFAllocatorDefault},
    date::CFTimeInterval,
    number::{CFBooleanRef, kCFBooleanTrue},
    runloop::{CFRunLoop, CFRunLoopSource, kCFRunLoopCommonModes},
    string::{CFStringCreateWithCString, CFStringRef, kCFStringEncodingUTF8},
};
use core_graphics::{
    base::{CGError, kCGErrorSuccess},
    display::{CGDisplay, CGPoint},
    event::{
        CGEvent, CGEventFlags, CGEventTap, CGEventTapLocation, CGEventTapOptions,
        CGEventTapPlacement, CGEventTapProxy, CGEventType, CallbackResult, EventField,
    },
    event_source::{CGEventSource, CGEventSourceStateID},
};
use futures_core::Stream;
use input_event::{
    BTN_BACK, BTN_FORWARD, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, Event, KeyboardEvent,
    LAN_MOUSE_EVENT_SOURCE_USER_DATA, LAN_MOUSE_POSITION_EVENT_SOURCE_USER_DATA, PointerEvent,
};
use keycode::{KeyMap, KeyMapping};
use libc::c_void;
use once_cell::unsync::Lazy;
use std::{
    collections::HashMap,
    ffi::{CString, c_char},
    pin::Pin,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::{Context, Poll, ready},
    thread::{self},
    time::Duration,
};
use tokio::sync::{
    Mutex,
    mpsc::{self, Receiver, Sender, UnboundedSender},
    oneshot,
};

#[derive(Debug, Default, PartialEq)]
struct Bounds {
    xmin: f64,
    xmax: f64,
    ymin: f64,
    ymax: f64,
}

const EDGE_REARM_DISTANCE: f64 = 3.0;
const ACTIVE_DISPLAY_RETRY_INTERVAL: Duration = Duration::from_secs(1);

type DisplayGeometry = (u32, (f64, f64, f64, f64));

fn covering_bounds(rectangles: impl IntoIterator<Item = (f64, f64, f64, f64)>) -> Option<Bounds> {
    let mut bounds: Option<Bounds> = None;
    for (x, y, width, height) in rectangles {
        let xmax = x + width;
        let ymax = y + height;
        if !x.is_finite()
            || !y.is_finite()
            || !width.is_finite()
            || !height.is_finite()
            || width <= 0.0
            || height <= 0.0
            || !xmax.is_finite()
            || !ymax.is_finite()
        {
            return None;
        }
        match &mut bounds {
            Some(current) => {
                current.xmin = current.xmin.min(x);
                current.xmax = current.xmax.max(xmax);
                current.ymin = current.ymin.min(y);
                current.ymax = current.ymax.max(ymax);
            }
            None => {
                bounds = Some(Bounds {
                    xmin: x,
                    xmax,
                    ymin: y,
                    ymax,
                });
            }
        }
    }
    bounds
}

fn enumerate_displays() -> Result<Vec<DisplayGeometry>, MacosCaptureCreationError> {
    CGDisplay::active_displays()
        .map_err(MacosCaptureCreationError::ActiveDisplays)
        .map(|ids| {
            ids.into_iter()
                .map(|display| {
                    let bounds = CGDisplay::new(display).bounds();
                    (
                        display,
                        (
                            bounds.origin.x,
                            bounds.origin.y,
                            bounds.size.width,
                            bounds.size.height,
                        ),
                    )
                })
                .collect()
        })
}

fn point_in_bounds(bounds: &Bounds, location: CGPoint) -> bool {
    location.x >= bounds.xmin
        && location.x <= bounds.xmax
        && location.y >= bounds.ymin
        && location.y <= bounds.ymax
}

fn edge_contact_observed(
    bounds: &Bounds,
    position: Position,
    location: CGPoint,
    dx: f64,
    dy: f64,
) -> bool {
    point_in_bounds(bounds, location)
        && match position {
            Position::Left => dx < 0.0 && location.x + dx <= bounds.xmin,
            Position::Right => dx > 0.0 && location.x + dx >= bounds.xmax,
            Position::Top => dy < 0.0 && location.y + dy <= bounds.ymin,
            Position::Bottom => dy > 0.0 && location.y + dy >= bounds.ymax,
        }
}

fn edge_retreat_observed(
    bounds: &Bounds,
    position: Position,
    location: CGPoint,
    relative_x: f64,
    relative_y: f64,
) -> bool {
    if !point_in_bounds(bounds, location) {
        return false;
    }
    match position {
        Position::Left => relative_x > 0.0 && location.x >= bounds.xmin + EDGE_REARM_DISTANCE,
        Position::Right => relative_x < 0.0 && location.x <= bounds.xmax - EDGE_REARM_DISTANCE,
        Position::Top => relative_y > 0.0 && location.y >= bounds.ymin + EDGE_REARM_DISTANCE,
        Position::Bottom => relative_y < 0.0 && location.y <= bounds.ymax - EDGE_REARM_DISTANCE,
    }
}

fn lan_mouse_event_drives_return_barrier(
    event_type: CGEventType,
    source_user_data: i64,
    capture_active: bool,
) -> bool {
    source_user_data == LAN_MOUSE_EVENT_SOURCE_USER_DATA
        && !capture_active
        && matches!(event_type, CGEventType::MouseMoved)
}

fn crossing_requires_native_grab(lan_mouse_event: bool) -> bool {
    !lan_mouse_event
}

fn dispatch_capture_events(
    lan_mouse_event: bool,
    capture_position: Option<Position>,
    events: &[CaptureEvent],
    mut send: impl FnMut(Position, CaptureEvent),
) -> bool {
    if let Some(position) = capture_position {
        for &event in events {
            send(position, event);
        }
    }

    capture_position.is_some() && !lan_mouse_event
}

trait CursorOps {
    fn warp(&mut self, pos: CGPoint) -> Result<(), CaptureError>;
    fn disassociate(&mut self) -> Result<(), CaptureError>;
    fn reassociate(&mut self) -> Result<(), CaptureError>;
    fn hide(&mut self) -> Result<(), CaptureError>;
    fn show(&mut self) -> Result<(), CaptureError>;
}

struct NativeCursorOps<'a> {
    context: &'a CaptureContext,
    cursor_disassociated_flag: &'a AtomicBool,
}

impl CursorOps for NativeCursorOps<'_> {
    fn warp(&mut self, pos: CGPoint) -> Result<(), CaptureError> {
        log::trace!("Resetting cursor position to: {}, {}", pos.x, pos.y);
        CGDisplay::warp_mouse_cursor_position(pos).map_err(CaptureError::WarpCursor)
    }

    fn disassociate(&mut self) -> Result<(), CaptureError> {
        let err = unsafe { CGAssociateMouseAndMouseCursorPosition(0) };
        if err != kCGErrorSuccess {
            return Err(CaptureError::CoreGraphics(err));
        }
        self.cursor_disassociated_flag
            .store(true, Ordering::Release);
        Ok(())
    }

    fn reassociate(&mut self) -> Result<(), CaptureError> {
        let err = unsafe { CGAssociateMouseAndMouseCursorPosition(1) };
        if err != kCGErrorSuccess {
            return Err(CaptureError::CoreGraphics(err));
        }
        self.cursor_disassociated_flag
            .store(false, Ordering::Release);
        Ok(())
    }

    fn hide(&mut self) -> Result<(), CaptureError> {
        CGDisplay::hide_cursor(&CGDisplay::main()).map_err(CaptureError::CoreGraphics)?;
        self.context.set_cursor_hidden(true);
        Ok(())
    }

    fn show(&mut self) -> Result<(), CaptureError> {
        CGDisplay::show_cursor(&CGDisplay::main()).map_err(CaptureError::CoreGraphics)?;
        self.context.set_cursor_hidden(false);
        Ok(())
    }
}

struct CursorLifecycleState<'a> {
    current_pos: &'a mut Option<Position>,
    rearm_pos: &'a mut Option<Position>,
    cursor_hidden: &'a mut bool,
    cursor_disassociated: &'a mut bool,
}

impl CursorLifecycleState<'_> {
    fn disassociate(&mut self, ops: &mut impl CursorOps) -> Result<(), CaptureError> {
        if !*self.cursor_disassociated {
            ops.disassociate()?;
            *self.cursor_disassociated = true;
        }
        Ok(())
    }

    fn reassociate(&mut self, ops: &mut impl CursorOps) -> Result<(), CaptureError> {
        if *self.cursor_disassociated {
            ops.reassociate()?;
            *self.cursor_disassociated = false;
        }
        Ok(())
    }

    fn hide(&mut self, ops: &mut impl CursorOps) -> Result<(), CaptureError> {
        if !*self.cursor_hidden {
            ops.hide()?;
            *self.cursor_hidden = true;
        }
        Ok(())
    }

    fn show(&mut self, ops: &mut impl CursorOps) -> Result<(), CaptureError> {
        if *self.cursor_hidden {
            ops.show()?;
            *self.cursor_hidden = false;
        }
        Ok(())
    }

    fn restore(&mut self, ops: &mut impl CursorOps) -> Result<(), CaptureError> {
        let reassociate_result = self.reassociate(ops);
        let show_result = self.show(ops);
        reassociate_result.and(show_result)
    }

    fn start(
        &mut self,
        pos: Position,
        enter_position: CGPoint,
        ops: &mut impl CursorOps,
    ) -> Result<(), CaptureError> {
        ops.warp(enter_position)?;
        self.disassociate(ops)?;
        if let Err(err) = self.hide(ops) {
            if let Err(reassoc_err) = self.reassociate(ops) {
                log::warn!(
                    "failed to reassociate cursor after hide_cursor error during start: {reassoc_err}"
                );
            }
            return Err(err);
        }
        // Complete the native grab in the callback before publishing Begin.
        // A queued Grab could otherwise execute after a completed Release.
        *self.current_pos = Some(pos);
        *self.rearm_pos = None;
        Ok(())
    }

    fn on_motion(
        &mut self,
        geometry_valid: bool,
        ops: &mut impl CursorOps,
    ) -> Result<Option<Position>, CaptureError> {
        if !geometry_valid {
            *self.current_pos = None;
            self.restore(ops)?;
            return Ok(None);
        }
        Ok(*self.current_pos)
    }

    fn release(&mut self, ops: &mut impl CursorOps) -> Result<(), CaptureError> {
        let released_pos = *self.current_pos;
        let result = self.restore(ops);
        *self.current_pos = None;
        if result.is_ok() && released_pos.is_some() {
            *self.rearm_pos = released_pos;
        }
        result
    }

    fn destroy(&mut self, pos: Position, ops: &mut impl CursorOps) -> Result<(), CaptureError> {
        let mut result = Ok(());
        if *self.current_pos == Some(pos) {
            result = self.restore(ops);
            *self.current_pos = None;
        }
        if *self.rearm_pos == Some(pos) {
            *self.rearm_pos = None;
        }
        result
    }

    fn resume(
        &mut self,
        pos: Position,
        ops: &mut impl CursorOps,
        publish_begin: impl FnOnce() -> Result<(), CaptureError>,
    ) -> Result<(), CaptureError> {
        self.disassociate(ops)?;
        if let Err(err) = self.hide(ops) {
            if let Err(reassoc_err) = self.reassociate(ops) {
                log::warn!(
                    "failed to reassociate cursor after hide_cursor error during resume: {reassoc_err}"
                );
            }
            return Err(err);
        }
        *self.current_pos = Some(pos);
        *self.rearm_pos = None;
        if let Err(err) = publish_begin() {
            let restore_result = self.restore(ops);
            *self.current_pos = None;
            *self.rearm_pos = Some(pos);
            restore_result?;
            return Err(err);
        }
        Ok(())
    }

    fn disable_tap(&mut self, ops: &mut impl CursorOps) -> Result<(), CaptureError> {
        let result = self.restore(ops);
        *self.current_pos = None;
        *self.rearm_pos = None;
        result
    }
}

#[derive(Debug)]
struct InputCaptureState {
    /// active capture positions
    active_clients: Lazy<HashMap<Position, u64>>,
    context: CaptureContext,
    observed_context_epoch: u64,
    display_changing: Arc<AtomicBool>,
    display_generation: Arc<AtomicU64>,
    cached_display_generation: u64,
    /// the currently entered capture position, if any
    current_pos: Option<Position>,
    /// released edge waiting for authoritative inward pointer motion
    rearm_pos: Option<Position>,
    /// bounds of the input capture area
    bounds: Bounds,
    display_geometry: Vec<DisplayGeometry>,
    bounds_ready: bool,
    cursor_hidden: bool,
    cursor_disassociated: bool,
    cursor_disassociated_flag: Arc<AtomicBool>,
    /// current state of modifier keys
    modifier_state: XMods,
}

#[derive(Debug)]
enum ProducerEvent {
    Release(oneshot::Sender<bool>),
    ResumeIfFocused(Position, u64, oneshot::Sender<bool>),
    Create(Position, u64, oneshot::Sender<bool>),
    Destroy(Position, oneshot::Sender<bool>),
    EventTapDisabled,
    DisplayReconfigured,
}

impl InputCaptureState {
    fn new(context: CaptureContext) -> Result<Self, MacosCaptureCreationError> {
        let cursor_hidden = context.cursor_hidden();
        let mut res = Self {
            active_clients: Lazy::new(HashMap::new),
            observed_context_epoch: context.epoch(),
            context,
            display_changing: Arc::new(AtomicBool::new(false)),
            display_generation: Arc::new(AtomicU64::new(0)),
            cached_display_generation: 0,
            current_pos: None,
            rearm_pos: None,
            bounds: Bounds::default(),
            display_geometry: Vec::new(),
            bounds_ready: false,
            cursor_hidden,
            cursor_disassociated: false,
            cursor_disassociated_flag: Arc::new(AtomicBool::new(false)),
            modifier_state: Default::default(),
        };
        res.update_bounds()?;
        Ok(res)
    }

    fn crossed(&mut self, event: &CGEvent) -> Option<Position> {
        if !self.bounds_ready {
            return None;
        }
        let location = event.location();
        let relative_x = event.get_double_value_field(EventField::MOUSE_EVENT_DELTA_X);
        let relative_y = event.get_double_value_field(EventField::MOUSE_EVENT_DELTA_Y);

        for &position in self.active_clients.keys() {
            if edge_contact_observed(&self.bounds, position, location, relative_x, relative_y) {
                log::debug!("Crossed barrier into position: {position:?}");
                return Some(position);
            }
        }
        None
    }

    fn retreated_from_edge(&self, event: &CGEvent, position: Position) -> bool {
        if !self.bounds_ready {
            return false;
        }
        let location = event.location();
        let relative_x = event.get_double_value_field(EventField::MOUSE_EVENT_DELTA_X);
        let relative_y = event.get_double_value_field(EventField::MOUSE_EVENT_DELTA_Y);
        edge_retreat_observed(&self.bounds, position, location, relative_x, relative_y)
    }

    fn source(&self, position: Position, observation_epoch: u64) -> Option<CaptureSource> {
        self.active_clients.get(&position).map(|&registration| {
            let mut source = self.context.source(position, registration);
            // Quartz can invalidate the context from another thread while
            // this callback holds the native-state mutex. Keep the epoch
            // sampled before interpreting the event, never the newer one.
            source.context_epoch = observation_epoch;
            source
        })
    }

    // Get the max bounds of all displays
    fn update_bounds(&mut self) -> Result<(), MacosCaptureCreationError> {
        self.update_bounds_with(enumerate_displays)
    }

    fn update_bounds_with(
        &mut self,
        enumerate: impl FnOnce() -> Result<Vec<DisplayGeometry>, MacosCaptureCreationError>,
    ) -> Result<(), MacosCaptureCreationError> {
        let generation_before = self.display_generation.load(Ordering::Acquire);
        let result = enumerate().and_then(|mut geometry| {
            geometry.sort_by_key(|(display, _)| *display);
            covering_bounds(geometry.iter().map(|(_, rectangle)| *rectangle))
                .map(|bounds| (bounds, geometry))
                .ok_or(MacosCaptureCreationError::NoActiveDisplay)
        });
        match result {
            Ok((bounds, geometry)) => {
                if !self.bounds_ready || self.display_geometry != geometry {
                    self.context.invalidate();
                    self.rearm_pos = None;
                    tracing::info!(target: "lan_mouse::capture_diagnostics", event = "macos_capture_bounds", ?bounds, "Updated macOS capture bounds");
                }
                self.bounds = bounds;
                self.display_geometry = geometry;
                self.bounds_ready = true;
                if self.display_generation.load(Ordering::Acquire) == generation_before {
                    self.cached_display_generation = generation_before;
                }
                Ok(())
            }
            Err(error) => {
                if self.bounds_ready {
                    self.context.invalidate();
                }
                self.bounds_ready = false;
                self.rearm_pos = None;
                Err(error)
            }
        }
    }

    fn refresh_bounds_if_stale(&mut self) -> Result<bool, MacosCaptureCreationError> {
        self.refresh_bounds_if_stale_with(enumerate_displays)
    }

    fn refresh_bounds_if_stale_with(
        &mut self,
        enumerate: impl FnOnce() -> Result<Vec<DisplayGeometry>, MacosCaptureCreationError>,
    ) -> Result<bool, MacosCaptureCreationError> {
        let generation = self.display_generation.load(Ordering::Acquire);
        if self.bounds_ready && self.cached_display_generation == generation {
            return Ok(false);
        }
        self.update_bounds_with(enumerate)?;
        Ok(true)
    }

    fn synchronize_context(&mut self) -> u64 {
        let epoch = self.context.epoch();
        if self.observed_context_epoch != epoch {
            self.rearm_pos = None;
            self.observed_context_epoch = epoch;
        }
        epoch
    }

    fn refresh_for_motion(&mut self) -> bool {
        self.refresh_for_motion_with(enumerate_displays)
    }

    fn refresh_for_motion_with(
        &mut self,
        enumerate: impl FnOnce() -> Result<Vec<DisplayGeometry>, MacosCaptureCreationError>,
    ) -> bool {
        let epoch = self.synchronize_context();
        if self.display_changing.load(Ordering::Acquire) {
            return false;
        }
        match self.refresh_bounds_if_stale_with(enumerate) {
            Ok(false) => true,
            Ok(true) => {
                // A motion sampled across a configuration change cannot prove either
                // contact or retreat. The next sample starts a fresh gesture context.
                self.context.is_current(epoch)
                    && !self.display_changing.load(Ordering::Acquire)
                    && self.cached_display_generation
                        == self.display_generation.load(Ordering::Acquire)
            }
            Err(error) => {
                tracing::debug!(%error, "No current display geometry for capture");
                false
            }
        }
    }

    fn lifecycle_and_ops(&mut self) -> (CursorLifecycleState<'_>, NativeCursorOps<'_>) {
        let lifecycle = CursorLifecycleState {
            current_pos: &mut self.current_pos,
            rearm_pos: &mut self.rearm_pos,
            cursor_hidden: &mut self.cursor_hidden,
            cursor_disassociated: &mut self.cursor_disassociated,
        };
        let ops = NativeCursorOps {
            context: &self.context,
            cursor_disassociated_flag: &self.cursor_disassociated_flag,
        };
        (lifecycle, ops)
    }

    /// start the input capture by warping once to the edge, decoupling cursor motion, and hiding the cursor
    fn start_capture(&mut self, event: &CGEvent, position: Position) -> Result<(), CaptureError> {
        let mut location = event.location();
        let edge_offset = 1.0;
        // move cursor location to display bounds
        match position {
            Position::Left => location.x = self.bounds.xmin + edge_offset,
            Position::Right => location.x = self.bounds.xmax - edge_offset,
            Position::Top => location.y = self.bounds.ymin + edge_offset,
            Position::Bottom => location.y = self.bounds.ymax - edge_offset,
        };
        let (mut lifecycle, mut ops) = self.lifecycle_and_ops();
        lifecycle.start(position, location, &mut ops)
    }

    fn reassociate_cursor(&mut self) -> Result<(), CaptureError> {
        let (mut lifecycle, mut ops) = self.lifecycle_and_ops();
        lifecycle.reassociate(&mut ops)
    }

    fn restore_cursor(&mut self) -> Result<(), CaptureError> {
        let (mut lifecycle, mut ops) = self.lifecycle_and_ops();
        lifecycle.restore(&mut ops)
    }

    fn handle_producer_event(
        &mut self,
        producer_event: ProducerEvent,
        event_tx: &Sender<(CaptureSource, CaptureEvent)>,
    ) -> Result<(), CaptureError> {
        log::debug!("handling event: {producer_event:?}");
        match producer_event {
            ProducerEvent::Release(completion) => {
                let result = {
                    let (mut lifecycle, mut ops) = self.lifecycle_and_ops();
                    lifecycle.release(&mut ops)
                };
                self.context.release_delivery();
                let _ = completion.send(result.is_ok());
                result?;
            }
            ProducerEvent::ResumeIfFocused(pos, context_epoch, completion) => {
                self.synchronize_context();
                if self.display_changing.load(Ordering::Acquire)
                    || self.refresh_bounds_if_stale().is_err()
                {
                    let _ = completion.send(false);
                    return Ok(());
                }
                let result = if self.context.is_current(context_epoch)
                    && self.current_pos.is_none()
                    && self.rearm_pos == Some(pos)
                    && self.active_clients.contains_key(&pos)
                {
                    let source = self
                        .source(pos, context_epoch)
                        .expect("registered position");
                    let (mut lifecycle, mut ops) = self.lifecycle_and_ops();
                    lifecycle
                        .resume(pos, &mut ops, || {
                            event_tx.try_send((source, CaptureEvent::Begin)).map_err(|error| {
                                log::error!(
                                    "failed to queue resumed capture for {pos}: {error}; staying local"
                                );
                                CaptureError::CriticalQueueOverflow
                            })
                        })
                        .map(|()| true)
                } else {
                    Ok(false)
                };
                let _ = completion.send(result.as_ref().copied().unwrap_or(false));
                result?;
            }
            ProducerEvent::Create(p, registration, completion) => {
                self.active_clients.insert(p, registration);
                if self.rearm_pos == Some(p) {
                    self.rearm_pos = None;
                }
                let _ = completion.send(true);
            }
            ProducerEvent::Destroy(p, completion) => {
                let result = {
                    let (mut lifecycle, mut ops) = self.lifecycle_and_ops();
                    lifecycle.destroy(p, &mut ops)
                };
                self.active_clients.remove(&p);
                let _ = completion.send(result.is_ok());
                result?;
            }
            ProducerEvent::EventTapDisabled => {
                // Tap death can happen mid-capture (TCC Accessibility
                // revoked, tap-timeout, etc). Release state so we
                // don't leave the cursor hidden or disassociated even if
                // the outer task only logs this error rather than propagating.
                let result = {
                    let (mut lifecycle, mut ops) = self.lifecycle_and_ops();
                    lifecycle.disable_tap(&mut ops)
                };
                result?;
                return Err(CaptureError::EventTapDisabled);
            }
            ProducerEvent::DisplayReconfigured => {
                self.rearm_pos = None;
                if self.display_changing.load(Ordering::Acquire) {
                    return Ok(());
                }
                // The macOS display configuration changed — a monitor
                // was plugged in/out, the resolution changed, the
                // arrangement was rearranged, etc. Re-fetch the
                // active-display bounds so barrier crossings and the
                // cursor-warp on capture-start use the current
                // geometry instead of whatever was true at process
                // start.
                match self.refresh_bounds_if_stale() {
                    Ok(true) => log::info!("display reconfigured: {:?}", self.bounds),
                    Ok(false) => {}
                    Err(e) => log::warn!("failed to refresh display bounds: {e}"),
                }
            }
        };
        Ok(())
    }
}

fn get_events(
    ev_type: &CGEventType,
    ev: &CGEvent,
    result: &mut Vec<CaptureEvent>,
    modifier_state: &mut XMods,
) -> Result<(), CaptureError> {
    fn map_pointer_event(ev: &CGEvent) -> PointerEvent {
        PointerEvent::Motion {
            time: 0,
            dx: ev.get_double_value_field(EventField::MOUSE_EVENT_DELTA_X),
            dy: ev.get_double_value_field(EventField::MOUSE_EVENT_DELTA_Y),
        }
    }

    fn map_key(ev: &CGEvent) -> Result<u32, CaptureError> {
        let code = ev.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE);
        match KeyMap::from_key_mapping(KeyMapping::Mac(code as u16)) {
            Ok(k) => Ok(k.evdev as u32),
            Err(()) => Err(CaptureError::KeyMapError(code)),
        }
    }

    match ev_type {
        CGEventType::KeyDown => {
            let k = map_key(ev)?;
            result.push(CaptureEvent::Input(Event::Keyboard(KeyboardEvent::Key {
                time: 0,
                key: k,
                state: 1,
            })));
        }
        CGEventType::KeyUp => {
            let k = map_key(ev)?;
            result.push(CaptureEvent::Input(Event::Keyboard(KeyboardEvent::Key {
                time: 0,
                key: k,
                state: 0,
            })));
        }
        CGEventType::FlagsChanged => {
            let mut depressed = XMods::empty();
            let mut mods_locked = XMods::empty();
            let cg_flags = ev.get_flags();

            if cg_flags.contains(CGEventFlags::CGEventFlagShift) {
                depressed |= XMods::ShiftMask;
            }
            if cg_flags.contains(CGEventFlags::CGEventFlagControl) {
                depressed |= XMods::ControlMask;
            }
            if cg_flags.contains(CGEventFlags::CGEventFlagAlternate) {
                depressed |= XMods::Mod1Mask;
            }
            if cg_flags.contains(CGEventFlags::CGEventFlagCommand) {
                depressed |= XMods::Mod4Mask;
            }
            if cg_flags.contains(CGEventFlags::CGEventFlagAlphaShift) {
                depressed |= XMods::LockMask;
                mods_locked |= XMods::LockMask;
            }

            // check if pressed or released
            let state = if depressed > *modifier_state { 1 } else { 0 };
            *modifier_state = depressed;

            if let Ok(key) = map_key(ev) {
                let key_event = CaptureEvent::Input(Event::Keyboard(KeyboardEvent::Key {
                    time: 0,
                    key,
                    state,
                }));
                result.push(key_event);
            }

            let modifier_event = KeyboardEvent::Modifiers {
                depressed: depressed.bits(),
                latched: 0,
                locked: mods_locked.bits(),
                group: 0,
            };

            result.push(CaptureEvent::Input(Event::Keyboard(modifier_event)));
        }
        CGEventType::MouseMoved => {
            result.push(CaptureEvent::Input(Event::Pointer(map_pointer_event(ev))))
        }
        CGEventType::LeftMouseDragged => {
            result.push(CaptureEvent::Input(Event::Pointer(map_pointer_event(ev))))
        }
        CGEventType::RightMouseDragged => {
            result.push(CaptureEvent::Input(Event::Pointer(map_pointer_event(ev))))
        }
        CGEventType::OtherMouseDragged => {
            result.push(CaptureEvent::Input(Event::Pointer(map_pointer_event(ev))))
        }
        CGEventType::LeftMouseDown => {
            result.push(CaptureEvent::Input(Event::Pointer(PointerEvent::Button {
                time: 0,
                button: BTN_LEFT,
                state: 1,
            })))
        }
        CGEventType::LeftMouseUp => {
            result.push(CaptureEvent::Input(Event::Pointer(PointerEvent::Button {
                time: 0,
                button: BTN_LEFT,
                state: 0,
            })))
        }
        CGEventType::RightMouseDown => {
            result.push(CaptureEvent::Input(Event::Pointer(PointerEvent::Button {
                time: 0,
                button: BTN_RIGHT,
                state: 1,
            })))
        }
        CGEventType::RightMouseUp => {
            result.push(CaptureEvent::Input(Event::Pointer(PointerEvent::Button {
                time: 0,
                button: BTN_RIGHT,
                state: 0,
            })))
        }
        CGEventType::OtherMouseDown => {
            let btn_num = ev.get_integer_value_field(EventField::MOUSE_EVENT_BUTTON_NUMBER);
            let button = match btn_num {
                3 => BTN_BACK,
                4 => BTN_FORWARD,
                _ => BTN_MIDDLE,
            };
            result.push(CaptureEvent::Input(Event::Pointer(PointerEvent::Button {
                time: 0,
                button,
                state: 1,
            })))
        }
        CGEventType::OtherMouseUp => {
            let btn_num = ev.get_integer_value_field(EventField::MOUSE_EVENT_BUTTON_NUMBER);
            let button = match btn_num {
                3 => BTN_BACK,
                4 => BTN_FORWARD,
                _ => BTN_MIDDLE,
            };
            result.push(CaptureEvent::Input(Event::Pointer(PointerEvent::Button {
                time: 0,
                button,
                state: 0,
            })))
        }
        CGEventType::ScrollWheel => {
            if ev.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_IS_CONTINUOUS) != 0 {
                let v =
                    ev.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS_1);
                let h =
                    ev.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS_2);
                if v != 0 {
                    result.push(CaptureEvent::Input(Event::Pointer(PointerEvent::Axis {
                        time: 0,
                        axis: 0, // Vertical
                        value: -(v as f64),
                    })));
                }
                if h != 0 {
                    result.push(CaptureEvent::Input(Event::Pointer(PointerEvent::Axis {
                        time: 0,
                        axis: 1, // Horizontal
                        value: -(h as f64),
                    })));
                }
            } else {
                // line based scrolling
                const LINES_PER_STEP: i32 = 3;
                const V120_STEPS_PER_LINE: i32 = 120 / LINES_PER_STEP;
                let v = ev.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_1);
                let h = ev.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_2);
                if v != 0 {
                    result.push(CaptureEvent::Input(Event::Pointer(
                        PointerEvent::AxisDiscrete120 {
                            axis: 0, // Vertical
                            value: (v as i32).saturating_mul(-V120_STEPS_PER_LINE),
                        },
                    )));
                }
                if h != 0 {
                    result.push(CaptureEvent::Input(Event::Pointer(
                        PointerEvent::AxisDiscrete120 {
                            axis: 1, // Horizontal
                            value: (h as i32).saturating_mul(-V120_STEPS_PER_LINE),
                        },
                    )));
                }
            }
        }
        _ => (),
    }
    Ok(())
}

fn create_event_tap<'a>(
    client_state: Arc<Mutex<InputCaptureState>>,
    notify_tx: UnboundedSender<ProducerEvent>,
    event_tx: Sender<(CaptureSource, CaptureEvent)>,
) -> Result<CGEventTap<'a>, MacosCaptureCreationError> {
    // Shared slot for the tap's mach port pointer. Stored as `usize`
    // because raw pointers aren't `Send`, but the integer
    // representation is — and CGEventTapEnable is documented as
    // thread-safe. Set immediately after CGEventTap::new returns;
    // read by the callback to recover from a TapDisabledByTimeout.
    let tap_mach_port: Arc<OnceLock<usize>> = Arc::new(OnceLock::new());
    let tap_mach_port_cb = Arc::clone(&tap_mach_port);

    let cg_events_of_interest: Vec<CGEventType> = vec![
        CGEventType::LeftMouseDown,
        CGEventType::LeftMouseUp,
        CGEventType::RightMouseDown,
        CGEventType::RightMouseUp,
        CGEventType::OtherMouseDown,
        CGEventType::OtherMouseUp,
        CGEventType::MouseMoved,
        CGEventType::LeftMouseDragged,
        CGEventType::RightMouseDragged,
        CGEventType::OtherMouseDragged,
        CGEventType::ScrollWheel,
        CGEventType::KeyDown,
        CGEventType::KeyUp,
        CGEventType::FlagsChanged,
    ];

    let event_tap_callback = move |_proxy: CGEventTapProxy,
                                   event_type: CGEventType,
                                   cg_ev: &CGEvent| {
        log::trace!("Got event from tap: {event_type:?}");
        let mut state = client_state.blocking_lock();
        let observation_epoch = state.context.epoch();
        let mut capture_position = None;
        let mut retreat_position = None;
        let mut res_events = vec![];

        if matches!(event_type, CGEventType::TapDisabledByTimeout) {
            // The kernel disables the tap when our callback runs
            // longer than ~1s on a single event — typical causes
            // are heavy load, scheduler contention, or this
            // process being briefly suspended (e.g. App Nap on a
            // long idle). It is NOT a fatal condition: Apple's
            // documented recovery is to call CGEventTapEnable
            // and resume processing. Re-enable in place and KEEP
            // existing capture state so the user doesn't see the
            // cursor pop back to the local screen mid-session.
            if let Some(&port) = tap_mach_port_cb.get() {
                log::warn!("CGEventTap disabled by timeout — re-enabling");
                unsafe {
                    CGEventTapEnable(port as *mut c_void, true);
                }
            } else {
                log::error!(
                    "CGEventTap disabled by timeout, but mach port not yet stored — cannot re-enable"
                );
            }
            return CallbackResult::Keep;
        }

        if matches!(event_type, CGEventType::TapDisabledByUserInput) {
            // Deliberate kill — secure-input mode (e.g. password
            // field), TCC Accessibility revoked mid-session, or
            // the user disabling event-monitoring. We can't
            // recover from this; drop captured state synchronously
            // and return Keep on this event. Otherwise the
            // `current_pos.is_some()` branch below would drop this
            // event (and any racing callback still in flight) back
            // into `CallbackResult::Drop`, silently eating the
            // user's clicks and keypresses while the tap winds
            // down. Clear state + show the cursor here, then
            // notify the producer loop so the service can tear
            // down cleanly.
            log::error!("CGEventTap disabled by user input, releasing capture state");
            if state.current_pos.is_some() || state.cursor_disassociated || state.cursor_hidden {
                let _ = state.restore_cursor();
                state.current_pos = None;
            }
            state.context.invalidate();
            notify_tx
                .send(ProducerEvent::EventTapDisabled)
                .unwrap_or_else(|e| {
                    log::error!("Failed to send notification: {e}");
                });
            return CallbackResult::Keep;
        }

        let source_user_data = cg_ev.get_integer_value_field(EventField::EVENT_SOURCE_USER_DATA);
        if source_user_data == LAN_MOUSE_POSITION_EVENT_SOURCE_USER_DATA {
            state.rearm_pos = None;
            state.context.invalidate();
            return CallbackResult::Keep;
        }
        let lan_mouse_event = source_user_data == LAN_MOUSE_EVENT_SOURCE_USER_DATA;
        let drives_return_barrier = lan_mouse_event_drives_return_barrier(
            event_type,
            source_user_data,
            state.current_pos.is_some(),
        );
        if lan_mouse_event && !drives_return_barrier {
            return CallbackResult::Keep;
        }

        if matches!(
            event_type,
            CGEventType::MouseMoved
                | CGEventType::LeftMouseDragged
                | CGEventType::RightMouseDragged
                | CGEventType::OtherMouseDragged
        ) {
            let geometry_valid = state.refresh_for_motion();
            let motion_result = {
                let (mut lifecycle, mut ops) = state.lifecycle_and_ops();
                lifecycle.on_motion(geometry_valid, &mut ops)
            };
            if !geometry_valid {
                if let Err(error) = motion_result {
                    tracing::warn!(%error, "Could not restore cursor after geometry invalidation");
                }
                return CallbackResult::Keep;
            }
        }

        // Are we in a client?
        if let Some(current_pos) = state.current_pos {
            capture_position = Some(current_pos);
            get_events(
                &event_type,
                cg_ev,
                &mut res_events,
                &mut state.modifier_state,
            )
            .unwrap_or_else(|e| {
                log::error!("Failed to get events: {e}");
            });
        } else if matches!(event_type, CGEventType::MouseMoved) {
            if let Some(rearm_pos) = state.rearm_pos {
                if state.retreated_from_edge(cg_ev, rearm_pos) {
                    state.rearm_pos = None;
                    retreat_position = Some(rearm_pos);
                }
            } else if let Some(new_pos) = state.crossed(cg_ev) {
                // Did we cross a barrier?
                capture_position = Some(new_pos);
                if crossing_requires_native_grab(lan_mouse_event) {
                    if let Err(error) = state.start_capture(cg_ev, new_pos) {
                        tracing::warn!(%error, "Native capture did not start");
                        return CallbackResult::Keep;
                    }
                } else {
                    // Remote motion never grabs the local cursor. Still require an
                    // inward retreat before emitting the next return-edge contact.
                    state.rearm_pos = Some(new_pos);
                    let location = cg_ev.location();
                    tracing::info!(
                        target: "lan_mouse::capture_diagnostics",
                        event = "macos_return_edge",
                        position = ?new_pos,
                        x = location.x,
                        y = location.y,
                        dx = cg_ev.get_double_value_field(EventField::MOUSE_EVENT_DELTA_X),
                        dy = cg_ev.get_double_value_field(EventField::MOUSE_EVENT_DELTA_Y),
                        bounds = ?state.bounds,
                        "Remote pointer contacted a macOS return edge"
                    );
                }
                res_events.push(CaptureEvent::Begin);
            }
        }

        // Release is serviced by another task that needs this mutex. The
        // consumer can be awaiting that release while this queue is full.
        let source =
            capture_position.and_then(|position| state.source(position, observation_epoch));
        let retreat_source =
            retreat_position.and_then(|position| state.source(position, observation_epoch));
        drop(state);
        if let Some(source) = retreat_source {
            let _ = event_tx.blocking_send((source, CaptureEvent::EdgeRetreated));
        }
        let drop_event = dispatch_capture_events(
            lan_mouse_event,
            capture_position,
            &res_events,
            |_position, event| {
                // The event channel may already be closed when InputCapture is dropped.
                if let Some(source) = source {
                    let _ = event_tx.blocking_send((source, event));
                }
            },
        );
        if drop_event {
            // Returning Drop should stop the event from being processed
            // but core fundation still returns the event
            cg_ev.set_type(CGEventType::Null);
            CallbackResult::Drop
        } else {
            CallbackResult::Keep
        }
    };

    let tap = CGEventTap::new(
        CGEventTapLocation::Session,
        CGEventTapPlacement::HeadInsertEventTap,
        CGEventTapOptions::Default,
        cg_events_of_interest,
        event_tap_callback,
    )
    .map_err(|_| MacosCaptureCreationError::EventTapCreation)?;

    // Hand the mach port pointer to the callback so it can re-enable
    // the tap on TapDisabledByTimeout. The pointer is valid for the
    // lifetime of `tap` (which lives on the event-tap thread until
    // the run loop exits).
    let port_ptr = tap.mach_port().as_concrete_TypeRef() as usize;
    let _ = tap_mach_port.set(port_ptr);

    let tap_source: CFRunLoopSource = tap
        .mach_port()
        .create_runloop_source(0)
        .expect("Failed creating loop source");

    unsafe {
        CFRunLoop::get_current().add_source(&tap_source, kCFRunLoopCommonModes);
    }

    Ok(tap)
}

fn event_tap_thread(
    client_state: Arc<Mutex<InputCaptureState>>,
    event_tx: Sender<(CaptureSource, CaptureEvent)>,
    notify_tx: UnboundedSender<ProducerEvent>,
    ready: std::sync::mpsc::Sender<Result<CFRunLoop, MacosCaptureCreationError>>,
    exit: oneshot::Sender<()>,
) {
    let display_notifications = {
        let state = client_state.blocking_lock();
        DisplayNotifications {
            notify: notify_tx.clone(),
            context: state.context.clone(),
            changing: state.display_changing.clone(),
            generation: state.display_generation.clone(),
        }
    };

    let _tap = match create_event_tap(client_state.clone(), notify_tx, event_tx) {
        Err(e) => {
            ready.send(Err(e)).expect("channel closed");
            return;
        }
        Ok(tap) => tap,
    };

    // Register a Quartz display-reconfiguration callback so the
    // capture state's bounds get refreshed when the user plugs in a
    // monitor, changes resolution, or rearranges displays. The
    // callback runs on this thread's CFRunLoop. Box-leak the sender
    // so the C side has a stable user_info pointer; reclaim it after
    // the run loop exits.
    let display_user_info = Box::into_raw(Box::new(display_notifications)) as *mut c_void;
    let registered = unsafe {
        CGDisplayRegisterReconfigurationCallback(
            display_reconfiguration_callback,
            display_user_info,
        )
    };
    if registered != kCGErrorSuccess {
        // No registration owns this pointer when registration fails.
        unsafe {
            drop(Box::from_raw(
                display_user_info as *mut DisplayNotifications,
            ));
        }
        let _ = ready.send(Err(MacosCaptureCreationError::DisplayReconfiguration(
            registered,
        )));
        return;
    }

    // Subscribe before the final snapshot, and before exposing the backend.
    if let Err(error) = client_state.blocking_lock().update_bounds() {
        tracing::warn!(%error, "Capture is waiting for current display geometry");
    }
    ready
        .send(Ok(CFRunLoop::get_current()))
        .expect("channel closed");

    log::debug!("running CFRunLoop...");
    CFRunLoop::run_current();
    log::debug!("event tap thread exiting!...");

    {
        let mut state = client_state.blocking_lock();
        if state.cursor_disassociated {
            if let Err(error) = state.reassociate_cursor() {
                log::error!("failed to reassociate mouse cursor on event tap exit: {error}");
            }
        }
    }

    unsafe {
        let removed = CGDisplayRemoveReconfigurationCallback(
            display_reconfiguration_callback,
            display_user_info,
        );
        if removed == kCGErrorSuccess {
            drop(Box::from_raw(
                display_user_info as *mut DisplayNotifications,
            ));
        } else {
            // Quartz may still own the pointer. Retaining it avoids a callback
            // into freed memory; report the failed cleanup explicitly.
            tracing::error!(
                error = removed,
                "Could not unregister display callback; retaining its context"
            );
        }
    }

    let _ = exit.send(());
}

struct DisplayNotifications {
    notify: UnboundedSender<ProducerEvent>,
    context: CaptureContext,
    changing: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
}

/// Quartz display-reconfiguration callback. Fires twice per change:
/// once with `kCGDisplayBeginConfigurationFlag` set (BEFORE the
/// change is applied — the bounds are still stale at this point),
/// then again afterwards with the actual change flags (Add, Remove,
/// Mode, DesktopShapeChanged, etc.). Invalidate evidence before the change,
/// and refresh the snapshot after Quartz reports the completed configuration.
extern "C" fn display_reconfiguration_callback(_display: u32, flags: u32, user_info: *mut c_void) {
    const K_CG_DISPLAY_BEGIN_CONFIGURATION_FLAG: u32 = 1 << 0;
    if user_info.is_null() {
        return;
    }
    // SAFETY: event_tap_thread retains this allocation until successful
    // unregistration. Its shared fields support calls from Quartz threads.
    let notifications = unsafe { &*(user_info as *const DisplayNotifications) };
    let beginning = flags & K_CG_DISPLAY_BEGIN_CONFIGURATION_FLAG != 0;
    notifications.generation.fetch_add(1, Ordering::Release);
    notifications.changing.store(beginning, Ordering::Release);
    notifications.context.invalidate();
    if beginning {
        return;
    }
    if let Err(e) = notifications
        .notify
        .send(ProducerEvent::DisplayReconfigured)
    {
        log::warn!("failed to notify display reconfiguration: {e}");
    }
}

pub struct MacOSInputCapture {
    event_rx: Receiver<(CaptureSource, CaptureEvent)>,
    notify_tx: UnboundedSender<ProducerEvent>,
    run_loop: CFRunLoop,
    task: tokio::task::JoinHandle<()>,
    cursor_disassociated: Arc<AtomicBool>,
}

impl MacOSInputCapture {
    pub async fn new(context: CaptureContext) -> Result<Self, MacosCaptureCreationError> {
        request_macos_capture_permissions()?;

        let mut waiting_for_display = false;
        let state = loop {
            match InputCaptureState::new(context.clone()) {
                Ok(state) => {
                    if waiting_for_display {
                        log::info!("active display became available; enabling macOS input capture");
                    }
                    break state;
                }
                Err(MacosCaptureCreationError::NoActiveDisplay) => {
                    if !waiting_for_display {
                        log::warn!(
                            "no active display is available; waiting for display activation"
                        );
                        waiting_for_display = true;
                    }
                    tokio::time::sleep(ACTIVE_DISPLAY_RETRY_INTERVAL).await;
                }
                Err(error) => return Err(error),
            }
        };
        let cursor_disassociated = state.cursor_disassociated_flag.clone();
        let state = Arc::new(Mutex::new(state));
        let (event_tx, event_rx) = mpsc::channel(32);
        let producer_event_tx = event_tx.clone();
        let (notify_tx, mut notify_rx) = mpsc::unbounded_channel();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (tap_exit_tx, mut tap_exit_rx) = oneshot::channel();

        unsafe {
            configure_cf_settings()?;
        }

        log::info!("Enabling CGEvent tap");
        let event_tap_thread_state = state.clone();
        let event_tap_notify = notify_tx.clone();
        thread::spawn(move || {
            event_tap_thread(
                event_tap_thread_state,
                event_tx,
                event_tap_notify,
                ready_tx,
                tap_exit_tx,
            )
        });

        // wait for event tap creation result
        let run_loop = ready_rx.recv().expect("channel closed")?;

        let task: tokio::task::JoinHandle<()> = tokio::task::spawn_local(async move {
            loop {
                tokio::select! {
                    producer_event = notify_rx.recv() => {
                        let Some(producer_event) = producer_event else {
                            break;
                        };
                        let mut state = state.lock().await;
                        state.handle_producer_event(producer_event, &producer_event_tx).unwrap_or_else(|e| {
                            log::error!("Failed to handle producer event: {e}");
                        })
                    }
                    _ = &mut tap_exit_rx => break,
                }
            }
            // restore cursor association and visibility
            let _ = state.lock().await.restore_cursor();
        });

        Ok(Self {
            event_rx,
            notify_tx,
            run_loop,
            task,
            cursor_disassociated,
        })
    }
}

fn request_macos_capture_permissions() -> Result<(), MacosCaptureCreationError> {
    // Call both request functions unconditionally so macOS surfaces both
    // TCC prompts on the very first launch. TCC always returns `false` the
    // first time a permission is requested (the grant only becomes visible
    // on the next process launch), so returning early on the first failure
    // would skip the second prompt and force the user through an extra
    // relaunch just to see it.
    let accessibility = request_accessibility_permission();
    let input_monitoring = request_input_monitoring_permission();

    if !accessibility {
        return Err(MacosCaptureCreationError::AccessibilityPermission);
    }
    if !input_monitoring {
        return Err(MacosCaptureCreationError::InputMonitoringPermission);
    }
    Ok(())
}

fn request_accessibility_permission() -> bool {
    // Silent check. The GUI owns the one-time user-visible prompt at
    // startup (see lan_mouse_gtk::macos_privacy) so retries triggered by
    // clicking the "Reenable" button don't pop a fresh Accessibility
    // alert every time.
    unsafe { AXIsProcessTrusted() }
}

fn request_input_monitoring_permission() -> bool {
    // Silent check, same reasoning as above.
    unsafe { CGPreflightListenEventAccess() }
}

impl Drop for MacOSInputCapture {
    fn drop(&mut self) {
        self.run_loop.stop();
        if self.cursor_disassociated.load(Ordering::Acquire) {
            let err = unsafe { CGAssociateMouseAndMouseCursorPosition(1) };
            if err == kCGErrorSuccess {
                self.cursor_disassociated.store(false, Ordering::Release);
            } else {
                log::error!("failed to reassociate mouse cursor on drop: {err}");
            }
        }
    }
}

impl Capture for MacOSInputCapture {
    async fn create(&mut self, pos: Position, registration: u64) -> Result<(), CaptureError> {
        log::debug!("creating capture, {pos}");
        let (completion, result) = oneshot::channel();
        self.notify_tx
            .send(ProducerEvent::Create(pos, registration, completion))
            .map_err(|_| CaptureError::EventTapDisabled)?;
        if result.await.unwrap_or(false) {
            Ok(())
        } else {
            Err(CaptureError::EventTapDisabled)
        }
    }

    async fn destroy(&mut self, pos: Position) -> Result<(), CaptureError> {
        log::debug!("destroying capture {pos}");
        let (completion, result) = oneshot::channel();
        self.notify_tx
            .send(ProducerEvent::Destroy(pos, completion))
            .map_err(|_| CaptureError::EventTapDisabled)?;
        if result.await.unwrap_or(false) {
            Ok(())
        } else {
            Err(CaptureError::ReleaseIncomplete)
        }
    }

    async fn release(&mut self) -> Result<(), CaptureError> {
        let (completion_tx, completion_rx) = oneshot::channel();
        self.notify_tx
            .send(ProducerEvent::Release(completion_tx))
            .map_err(|_| CaptureError::EventTapDisabled)?;
        if completion_rx.await.unwrap_or(false) {
            Ok(())
        } else {
            Err(CaptureError::ReleaseIncomplete)
        }
    }

    async fn resume_if_focused(
        &mut self,
        pos: Position,
        context_epoch: u64,
    ) -> Result<bool, CaptureError> {
        let (completion_tx, completion_rx) = oneshot::channel();
        self.notify_tx
            .send(ProducerEvent::ResumeIfFocused(
                pos,
                context_epoch,
                completion_tx,
            ))
            .map_err(|_| CaptureError::EventTapDisabled)?;
        Ok(completion_rx.await.unwrap_or(false))
    }

    async fn terminate(&mut self) -> Result<(), CaptureError> {
        self.event_rx.close();
        let result = self.release().await;
        self.run_loop.stop();
        let _ = (&mut self.task).await;
        result
    }
}

impl Stream for MacOSInputCapture {
    type Item = Result<(CaptureSource, CaptureEvent), CaptureError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match ready!(self.event_rx.poll_recv(cx)) {
            None => Poll::Ready(None),
            Some(e) => Poll::Ready(Some(Ok(e))),
        }
    }
}

type CGSConnectionID = u32;

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn CGSSetConnectionProperty(
        cid: CGSConnectionID,
        targetCID: CGSConnectionID,
        key: CFStringRef,
        value: CFBooleanRef,
    ) -> CGError;
    fn _CGSDefaultConnection() -> CGSConnectionID;
}

extern "C" {
    fn CGEventSourceSetLocalEventsSuppressionInterval(
        event_source: CGEventSource,
        seconds: CFTimeInterval,
    );
    fn CGPreflightListenEventAccess() -> bool;
    /// Re-enable an event tap that was disabled by a
    /// `kCGEventTapDisabledByTimeout` event. The Apple-documented
    /// recovery path: see Quartz Event Services Reference. The `tap`
    /// argument is a `CFMachPortRef`; we pass the raw pointer so we
    /// can store it as `usize` for cross-thread sharing.
    fn CGEventTapEnable(tap: *mut c_void, enable: bool);

    /// Register a callback invoked when the display configuration
    /// changes (monitor add/remove, resolution change, mirror,
    /// rearrange, etc). See Quartz Display Services Reference.
    fn CGDisplayRegisterReconfigurationCallback(
        callback: extern "C" fn(u32, u32, *mut c_void),
        user_info: *mut c_void,
    ) -> CGError;
    fn CGDisplayRemoveReconfigurationCallback(
        callback: extern "C" fn(u32, u32, *mut c_void),
        user_info: *mut c_void,
    ) -> CGError;
    /// Decouple (`connected == 0`) or re-couple (`connected != 0`) the local
    /// mouse cursor position from mouse movement deltas.
    fn CGAssociateMouseAndMouseCursorPosition(connected: u32) -> CGError;
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> bool;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shifted_display_requires_a_real_outward_edge_contact() {
        let bounds = covering_bounds([
            (0.0, 0.0, 1280.0, 800.0),
            (-2209.0, -2160.0, 3840.0, 2160.0),
        ])
        .unwrap();
        assert!(!edge_contact_observed(
            &bounds,
            Position::Left,
            CGPoint::new(-288.0, -1080.0),
            1.0,
            0.0
        ));
        assert!(!edge_contact_observed(
            &bounds,
            Position::Left,
            CGPoint::new(-2209.0, -1080.0),
            1.0,
            0.0
        ));
        assert!(edge_contact_observed(
            &bounds,
            Position::Left,
            CGPoint::new(-2209.0, -1080.0),
            -1.0,
            0.0
        ));
        assert!(edge_contact_observed(
            &bounds,
            Position::Right,
            CGPoint::new(1630.0, -1080.0),
            1.0,
            0.0
        ));
        assert!(!edge_contact_observed(
            &bounds,
            Position::Left,
            CGPoint::new(-2300.0, -1080.0),
            -1.0,
            0.0
        ));
        assert!(covering_bounds([(0.0, 0.0, f64::NAN, 1.0)]).is_none());
        assert!(covering_bounds([]).is_none());
    }

    #[test]
    fn native_scroll_capture_uses_wire_direction_on_both_axes() {
        use core_graphics::event::ScrollEventUnit;
        let source = CGEventSource::new(CGEventSourceStateID::Private).unwrap();
        for axis in [0, 1] {
            for native_value in [-3, 3] {
                for continuous in [false, true] {
                    let units = if continuous {
                        ScrollEventUnit::PIXEL
                    } else {
                        ScrollEventUnit::LINE
                    };
                    let (vertical, horizontal) = if axis == 0 {
                        (native_value, 0)
                    } else {
                        (0, native_value)
                    };
                    let event = CGEvent::new_scroll_event(
                        source.clone(),
                        units,
                        2,
                        vertical,
                        horizontal,
                        0,
                    )
                    .unwrap();
                    let mut events = Vec::new();
                    get_events(
                        &CGEventType::ScrollWheel,
                        &event,
                        &mut events,
                        &mut XMods::empty(),
                    )
                    .unwrap();
                    let expected = if continuous {
                        PointerEvent::Axis {
                            time: 0,
                            axis,
                            value: -(native_value as f64),
                        }
                    } else {
                        PointerEvent::AxisDiscrete120 {
                            axis,
                            value: -native_value * 40,
                        }
                    };
                    assert_eq!(events, vec![CaptureEvent::Input(Event::Pointer(expected))]);
                }
            }
        }
    }

    #[test]
    fn topology_bounds_are_recomputed_instead_of_accumulated() {
        let old =
            covering_bounds([(0.0, 0.0, 3840.0, 2160.0), (-1280.0, 0.0, 1280.0, 800.0)]).unwrap();
        let current = covering_bounds([
            (0.0, 0.0, 1280.0, 800.0),
            (-2209.0, -2160.0, 3840.0, 2160.0),
        ])
        .unwrap();

        assert_ne!(old, current);
        assert_eq!(current.xmin, -2209.0);
        assert_eq!(current.ymin, -2160.0);
        assert_eq!(current.xmax, 1631.0);
        assert_eq!(current.ymax, 800.0);
    }

    #[test]
    fn edge_rearm_requires_inward_motion_beyond_the_rearm_zone() {
        let bounds = Bounds {
            xmin: 0.0,
            xmax: 100.0,
            ymin: 0.0,
            ymax: 100.0,
        };

        assert!(!edge_retreat_observed(
            &bounds,
            Position::Right,
            CGPoint::new(98.0, 50.0),
            -1.0,
            0.0,
        ));
        assert!(edge_retreat_observed(
            &bounds,
            Position::Right,
            CGPoint::new(97.0, 50.0),
            -1.0,
            0.0,
        ));
        assert!(!edge_retreat_observed(
            &bounds,
            Position::Right,
            CGPoint::new(97.0, 50.0),
            1.0,
            0.0,
        ));
    }

    #[test]
    fn only_idle_lan_mouse_motion_drives_return_barrier() {
        assert!(lan_mouse_event_drives_return_barrier(
            CGEventType::MouseMoved,
            LAN_MOUSE_EVENT_SOURCE_USER_DATA,
            false,
        ));
        assert!(!lan_mouse_event_drives_return_barrier(
            CGEventType::MouseMoved,
            LAN_MOUSE_EVENT_SOURCE_USER_DATA,
            true,
        ));
        assert!(!lan_mouse_event_drives_return_barrier(
            CGEventType::LeftMouseDown,
            LAN_MOUSE_EVENT_SOURCE_USER_DATA,
            false,
        ));
        assert!(!lan_mouse_event_drives_return_barrier(
            CGEventType::MouseMoved,
            0,
            false,
        ));
        assert!(!lan_mouse_event_drives_return_barrier(
            CGEventType::MouseMoved,
            LAN_MOUSE_POSITION_EVENT_SOURCE_USER_DATA,
            false,
        ));
    }

    #[test]
    fn lan_mouse_crossing_delivers_begin_without_suppressing_remote_motion() {
        let mut delivered = Vec::new();
        let drop_event = dispatch_capture_events(
            true,
            Some(Position::Left),
            &[CaptureEvent::Begin],
            |position, event| delivered.push((position, event)),
        );

        assert_eq!(delivered, vec![(Position::Left, CaptureEvent::Begin)]);
        assert!(!drop_event);
    }

    #[test]
    fn remote_return_crossing_does_not_grab_native_cursor() {
        assert!(!crossing_requires_native_grab(true));
        assert!(crossing_requires_native_grab(false));
    }

    fn test_capture_state() -> InputCaptureState {
        let context = CaptureContext::default();
        let cursor_hidden = context.cursor_hidden();
        InputCaptureState {
            active_clients: Lazy::new(HashMap::new),
            observed_context_epoch: context.epoch(),
            context,
            display_changing: Arc::new(AtomicBool::new(false)),
            display_generation: Arc::new(AtomicU64::new(0)),
            cached_display_generation: 0,
            current_pos: None,
            rearm_pos: None,
            bounds: Bounds::default(),
            display_geometry: Vec::new(),
            bounds_ready: false,
            cursor_hidden,
            cursor_disassociated: false,
            cursor_disassociated_flag: Arc::new(AtomicBool::new(false)),
            modifier_state: Default::default(),
        }
    }

    #[test]
    fn refresh_for_motion_caches_bounds_across_ten_thousand_steady_state_moves() {
        let mut state = test_capture_state();
        let initial_epoch = state.context.epoch();
        let mut enum_calls = 0usize;
        let sample = vec![
            (1u32, (0.0, 0.0, 1920.0, 1080.0)),
            (2u32, (1920.0, 0.0, 2560.0, 1440.0)),
        ];

        assert!(!state.refresh_for_motion_with(|| {
            enum_calls += 1;
            Ok(sample.clone())
        }));
        assert_eq!(enum_calls, 1);
        assert!(state.bounds_ready);
        assert_eq!(state.context.epoch(), initial_epoch + 1);
        assert_eq!(
            state.bounds,
            Bounds {
                xmin: 0.0,
                xmax: 4480.0,
                ymin: 0.0,
                ymax: 1440.0,
            }
        );

        for _ in 0..10_000 {
            assert!(state.refresh_for_motion_with(|| {
                enum_calls += 1;
                Ok(sample.clone())
            }));
        }

        assert_eq!(enum_calls, 1);
        assert_eq!(state.context.epoch(), initial_epoch + 1);
    }

    #[test]
    fn refresh_for_motion_reenumerates_once_after_generation_increment() {
        let mut state = test_capture_state();
        let mut enum_calls = 0usize;
        let mut displays = vec![(1u32, (0.0, 0.0, 1920.0, 1080.0))];

        assert!(!state.refresh_for_motion_with(|| {
            enum_calls += 1;
            Ok(displays.clone())
        }));
        assert_eq!(enum_calls, 1);
        assert!(state.refresh_for_motion_with(|| {
            enum_calls += 1;
            Ok(displays.clone())
        }));
        assert_eq!(enum_calls, 1);

        state.rearm_pos = Some(Position::Right);
        let epoch_before_change = state.context.epoch();
        displays = vec![(1u32, (0.0, 0.0, 2560.0, 1440.0))];
        state.display_generation.fetch_add(1, Ordering::Release);

        assert!(!state.refresh_for_motion_with(|| {
            enum_calls += 1;
            Ok(displays.clone())
        }));
        assert_eq!(enum_calls, 2);
        assert_eq!(state.context.epoch(), epoch_before_change + 1);
        assert_eq!(state.rearm_pos, None);
        assert_eq!(
            state.bounds,
            Bounds {
                xmin: 0.0,
                xmax: 2560.0,
                ymin: 0.0,
                ymax: 1440.0,
            }
        );
        assert_eq!(state.display_geometry, displays);

        for _ in 0..10 {
            assert!(state.refresh_for_motion_with(|| {
                enum_calls += 1;
                Ok(displays.clone())
            }));
        }
        assert_eq!(enum_calls, 2);
    }

    #[test]
    fn display_reconfiguration_callback_invalidates_and_avoids_duplicate_refresh() {
        const K_CG_DISPLAY_BEGIN_CONFIGURATION_FLAG: u32 = 1 << 0;
        let mut state = test_capture_state();
        let (notify_tx, mut notify_rx) = mpsc::unbounded_channel();
        let notifications = DisplayNotifications {
            notify: notify_tx,
            context: state.context.clone(),
            changing: state.display_changing.clone(),
            generation: state.display_generation.clone(),
        };
        let user_info = (&notifications as *const DisplayNotifications) as *mut c_void;

        let mut enum_calls = 0usize;
        let initial = vec![(1u32, (0.0, 0.0, 1920.0, 1080.0))];
        assert!(!state.refresh_for_motion_with(|| {
            enum_calls += 1;
            Ok(initial.clone())
        }));
        assert_eq!(enum_calls, 1);

        // Begin reconfiguration: sets changing, increments generation, invalidates context,
        // does not emit ProducerEvent::DisplayReconfigured.
        display_reconfiguration_callback(1, K_CG_DISPLAY_BEGIN_CONFIGURATION_FLAG, user_info);
        assert!(state.display_changing.load(Ordering::Acquire));
        assert_eq!(state.display_generation.load(Ordering::Acquire), 1);
        assert!(notify_rx.try_recv().is_err());
        assert!(!state.refresh_for_motion_with(|| {
            enum_calls += 1;
            Ok(initial.clone())
        }));
        assert_eq!(enum_calls, 1);

        // Complete reconfiguration: clears changing, increments generation, invalidates context,
        // and emits ProducerEvent::DisplayReconfigured.
        let updated = vec![(1u32, (0.0, 0.0, 3840.0, 2160.0))];
        display_reconfiguration_callback(1, 0, user_info);
        assert!(!state.display_changing.load(Ordering::Acquire));
        assert_eq!(state.display_generation.load(Ordering::Acquire), 2);
        assert!(matches!(
            notify_rx.try_recv(),
            Ok(ProducerEvent::DisplayReconfigured)
        ));

        // Idle DisplayReconfigured refreshes once; subsequent motion hits cache.
        assert!(
            state
                .refresh_bounds_if_stale_with(|| {
                    enum_calls += 1;
                    Ok(updated.clone())
                })
                .unwrap()
        );
        assert_eq!(enum_calls, 2);
        assert!(state.refresh_for_motion_with(|| {
            enum_calls += 1;
            Ok(updated.clone())
        }));
        assert_eq!(enum_calls, 2);

        // If motion refreshes first after a reconfiguration, DisplayReconfigured skips duplicate IPC.
        let updated_again = vec![(1u32, (0.0, 0.0, 2560.0, 1440.0))];
        display_reconfiguration_callback(1, 0, user_info);
        assert!(matches!(
            notify_rx.try_recv(),
            Ok(ProducerEvent::DisplayReconfigured)
        ));
        assert!(!state.refresh_for_motion_with(|| {
            enum_calls += 1;
            Ok(updated_again.clone())
        }));
        assert_eq!(enum_calls, 3);
        assert!(
            !state
                .refresh_bounds_if_stale_with(|| {
                    enum_calls += 1;
                    Ok(updated_again.clone())
                })
                .unwrap()
        );
        assert_eq!(enum_calls, 3);
    }

    #[test]
    fn refresh_for_motion_retries_when_reconfiguration_races_enumeration() {
        let mut state = test_capture_state();
        let generation = state.display_generation.clone();
        let initial = vec![(1u32, (0.0, 0.0, 1920.0, 1080.0))];
        let updated = vec![(1u32, (0.0, 0.0, 2560.0, 1440.0))];
        let mut enum_calls = 0usize;

        assert!(!state.refresh_for_motion_with(|| {
            enum_calls += 1;
            Ok(initial.clone())
        }));
        assert_eq!(enum_calls, 1);

        // Trigger a reconfiguration, then simulate another reconfiguration racing mid-enumeration.
        generation.fetch_add(1, Ordering::Release);
        assert!(!state.refresh_for_motion_with(|| {
            enum_calls += 1;
            generation.fetch_add(1, Ordering::Release);
            Ok(initial.clone())
        }));
        assert_eq!(enum_calls, 2);
        assert_ne!(
            state.cached_display_generation,
            generation.load(Ordering::Acquire)
        );

        // Next motion re-enumerates because the raced snapshot did not advance the cached generation.
        assert!(!state.refresh_for_motion_with(|| {
            enum_calls += 1;
            Ok(updated.clone())
        }));
        assert_eq!(enum_calls, 3);
        assert_eq!(
            state.cached_display_generation,
            generation.load(Ordering::Acquire)
        );

        // Subsequent motion hits cache.
        assert!(state.refresh_for_motion_with(|| {
            enum_calls += 1;
            Ok(updated.clone())
        }));
        assert_eq!(enum_calls, 3);
    }

    #[test]
    fn refresh_for_motion_retries_after_transient_empty_enumeration() {
        let mut state = test_capture_state();
        let initial_epoch = state.context.epoch();
        let enum_calls = std::cell::Cell::new(0usize);
        let expected = vec![(1u32, (0.0, 0.0, 1920.0, 1080.0))];

        let enumerate = || {
            let call = enum_calls.get() + 1;
            enum_calls.set(call);
            if call >= 3 {
                Ok(expected.clone())
            } else {
                Ok(Vec::new())
            }
        };

        assert!(!state.refresh_for_motion_with(enumerate));
        assert_eq!(enum_calls.get(), 1);
        assert!(!state.bounds_ready);
        assert_eq!(state.context.epoch(), initial_epoch);

        assert!(!state.refresh_for_motion_with(enumerate));
        assert_eq!(enum_calls.get(), 2);
        assert!(!state.bounds_ready);
        assert_eq!(state.context.epoch(), initial_epoch);

        assert!(!state.refresh_for_motion_with(enumerate));
        assert_eq!(enum_calls.get(), 3);
        assert!(state.bounds_ready);
        assert_eq!(state.context.epoch(), initial_epoch + 1);
        assert_eq!(state.display_geometry, expected);

        assert!(state.refresh_for_motion_with(enumerate));
        assert_eq!(enum_calls.get(), 3);
    }

    #[test]
    fn covering_bounds_single_pass_rejects_invalid_and_empty_inputs() {
        assert_eq!(covering_bounds([]), None);
        assert_eq!(covering_bounds([(0.0, 0.0, 0.0, 100.0)]), None);
        assert_eq!(covering_bounds([(0.0, 0.0, 100.0, -1.0)]), None);
        assert_eq!(covering_bounds([(f64::INFINITY, 0.0, 100.0, 100.0)]), None);
        assert_eq!(covering_bounds([(f64::MAX, 0.0, f64::MAX, 100.0)]), None);
        assert_eq!(
            covering_bounds([(0.0, 0.0, 100.0, 100.0), (0.0, 0.0, f64::NAN, 100.0)]),
            None
        );
        assert_eq!(
            covering_bounds([(0.0, 0.0, 1280.0, 800.0), (-1920.0, -200.0, 1920.0, 1080.0),]),
            Some(Bounds {
                xmin: -1920.0,
                xmax: 1280.0,
                ymin: -200.0,
                ymax: 880.0,
            })
        );
    }

    #[derive(Debug, Default)]
    struct MockCursorOps {
        warps: Vec<CGPoint>,
        disassociates: usize,
        reassociates: usize,
        hides: usize,
        shows: usize,
        fail_hide: bool,
        fail_disassociate: bool,
    }

    impl CursorOps for MockCursorOps {
        fn warp(&mut self, pos: CGPoint) -> Result<(), CaptureError> {
            self.warps.push(pos);
            Ok(())
        }

        fn disassociate(&mut self) -> Result<(), CaptureError> {
            if self.fail_disassociate {
                return Err(CaptureError::CoreGraphics(1));
            }
            self.disassociates += 1;
            Ok(())
        }

        fn reassociate(&mut self) -> Result<(), CaptureError> {
            self.reassociates += 1;
            Ok(())
        }

        fn hide(&mut self) -> Result<(), CaptureError> {
            if self.fail_hide {
                return Err(CaptureError::CoreGraphics(2));
            }
            self.hides += 1;
            Ok(())
        }

        fn show(&mut self) -> Result<(), CaptureError> {
            self.shows += 1;
            Ok(())
        }
    }

    #[derive(Default)]
    struct LifecycleHarness {
        current_pos: Option<Position>,
        rearm_pos: Option<Position>,
        cursor_hidden: bool,
        cursor_disassociated: bool,
        ops: MockCursorOps,
    }

    impl LifecycleHarness {
        fn state(&mut self) -> (CursorLifecycleState<'_>, &mut MockCursorOps) {
            (
                CursorLifecycleState {
                    current_pos: &mut self.current_pos,
                    rearm_pos: &mut self.rearm_pos,
                    cursor_hidden: &mut self.cursor_hidden,
                    cursor_disassociated: &mut self.cursor_disassociated,
                },
                &mut self.ops,
            )
        }
    }

    #[test]
    fn start_motion_and_release_warp_once_and_restore_cursor() {
        let mut harness = LifecycleHarness::default();
        let enter = CGPoint::new(1.0, 500.0);

        {
            let (mut state, ops) = harness.state();
            state.start(Position::Left, enter, ops).unwrap();
        }
        assert_eq!(harness.current_pos, Some(Position::Left));
        assert_eq!(harness.rearm_pos, None);
        assert!(harness.cursor_hidden);
        assert!(harness.cursor_disassociated);
        assert_eq!(harness.ops.warps.len(), 1);
        assert_eq!(harness.ops.disassociates, 1);
        assert_eq!(harness.ops.hides, 1);

        // Captured motion events must not issue additional cursor warps.
        for _ in 0..10 {
            let (mut state, ops) = harness.state();
            assert_eq!(state.on_motion(true, ops).unwrap(), Some(Position::Left));
        }
        assert_eq!(harness.ops.warps.len(), 1);
        assert!(harness.cursor_disassociated);
        assert!(harness.cursor_hidden);

        // Release reassociates and shows the cursor and arms the released edge.
        {
            let (mut state, ops) = harness.state();
            state.release(ops).unwrap();
        }
        assert_eq!(harness.current_pos, None);
        assert_eq!(harness.rearm_pos, Some(Position::Left));
        assert!(!harness.cursor_hidden);
        assert!(!harness.cursor_disassociated);
        assert_eq!(harness.ops.reassociates, 1);
        assert_eq!(harness.ops.shows, 1);
    }

    #[test]
    fn start_rolls_back_disassociation_when_hide_fails() {
        let mut harness = LifecycleHarness::default();
        harness.ops.fail_hide = true;

        {
            let (mut state, ops) = harness.state();
            assert!(
                state
                    .start(Position::Right, CGPoint::new(1919.0, 200.0), ops)
                    .is_err()
            );
        }
        assert_eq!(harness.current_pos, None);
        assert!(!harness.cursor_hidden);
        assert!(!harness.cursor_disassociated);
        assert_eq!(harness.ops.disassociates, 1);
        assert_eq!(harness.ops.reassociates, 1);
    }

    #[test]
    fn destroy_restores_cursor_only_for_active_position() {
        let mut harness = LifecycleHarness::default();
        {
            let (mut state, ops) = harness.state();
            state
                .start(Position::Right, CGPoint::new(1919.0, 400.0), ops)
                .unwrap();
        }

        // Destroying an inactive edge leaves active capture intact.
        {
            let (mut state, ops) = harness.state();
            state.destroy(Position::Left, ops).unwrap();
        }
        assert_eq!(harness.current_pos, Some(Position::Right));
        assert!(harness.cursor_disassociated);
        assert!(harness.cursor_hidden);

        // Destroying the active edge restores cursor association and visibility.
        {
            let (mut state, ops) = harness.state();
            state.destroy(Position::Right, ops).unwrap();
        }
        assert_eq!(harness.current_pos, None);
        assert_eq!(harness.rearm_pos, None);
        assert!(!harness.cursor_disassociated);
        assert!(!harness.cursor_hidden);
        assert_eq!(harness.ops.reassociates, 1);
        assert_eq!(harness.ops.shows, 1);
    }

    #[test]
    fn resume_rolls_back_on_hide_or_queue_failure() {
        let mut harness = LifecycleHarness {
            rearm_pos: Some(Position::Top),
            ops: MockCursorOps {
                fail_hide: true,
                ..Default::default()
            },
            ..Default::default()
        };

        {
            let (mut state, ops) = harness.state();
            assert!(state.resume(Position::Top, ops, || Ok(())).is_err());
        }
        assert_eq!(harness.current_pos, None);
        assert_eq!(harness.rearm_pos, Some(Position::Top));
        assert!(!harness.cursor_disassociated);
        assert!(!harness.cursor_hidden);
        assert_eq!(harness.ops.disassociates, 1);
        assert_eq!(harness.ops.reassociates, 1);

        harness.ops.fail_hide = false;
        {
            let (mut state, ops) = harness.state();
            assert!(matches!(
                state.resume(Position::Top, ops, || Err(
                    CaptureError::CriticalQueueOverflow
                )),
                Err(CaptureError::CriticalQueueOverflow)
            ));
        }
        assert_eq!(harness.current_pos, None);
        assert_eq!(harness.rearm_pos, Some(Position::Top));
        assert!(!harness.cursor_disassociated);
        assert!(!harness.cursor_hidden);
        assert_eq!(harness.ops.disassociates, 2);
        assert_eq!(harness.ops.reassociates, 2);
        assert_eq!(harness.ops.hides, 1);
        assert_eq!(harness.ops.shows, 1);

        // Successful resume re-decouples and hides the cursor without warping.
        {
            let (mut state, ops) = harness.state();
            state.resume(Position::Top, ops, || Ok(())).unwrap();
        }
        assert_eq!(harness.current_pos, Some(Position::Top));
        assert_eq!(harness.rearm_pos, None);
        assert!(harness.cursor_disassociated);
        assert!(harness.cursor_hidden);
        assert!(harness.ops.warps.is_empty());
        assert_eq!(harness.ops.disassociates, 3);
        assert_eq!(harness.ops.hides, 2);
    }

    #[test]
    fn tap_disable_and_geometry_invalidation_restore_cursor() {
        let mut harness = LifecycleHarness::default();
        {
            let (mut state, ops) = harness.state();
            state
                .start(Position::Bottom, CGPoint::new(500.0, 1079.0), ops)
                .unwrap();
            state.disable_tap(ops).unwrap();
        }
        assert_eq!(harness.current_pos, None);
        assert_eq!(harness.rearm_pos, None);
        assert!(!harness.cursor_disassociated);
        assert!(!harness.cursor_hidden);
        assert_eq!(harness.ops.reassociates, 1);
        assert_eq!(harness.ops.shows, 1);

        {
            let (mut state, ops) = harness.state();
            state
                .start(Position::Left, CGPoint::new(1.0, 300.0), ops)
                .unwrap();
            assert_eq!(state.on_motion(false, ops).unwrap(), None);
        }
        assert_eq!(harness.current_pos, None);
        assert!(!harness.cursor_disassociated);
        assert!(!harness.cursor_hidden);
        assert_eq!(harness.ops.reassociates, 2);
        assert_eq!(harness.ops.shows, 2);
    }
}

unsafe fn configure_cf_settings() -> Result<(), MacosCaptureCreationError> {
    // When we warp the cursor using CGWarpMouseCursorPosition local events are suppressed for a short time
    // this leeds to the cursor not flowing when crossing back from a clinet, set this to to 0 stops the warp
    // from working, set a low value by trial and error, 0.05s seems good. 0.25s is the default
    let event_source = CGEventSource::new(CGEventSourceStateID::CombinedSessionState)
        .map_err(|_| MacosCaptureCreationError::EventSourceCreation)?;
    CGEventSourceSetLocalEventsSuppressionInterval(event_source, 0.05);
    // FIXME Memory Leak

    // This is a private settings that allows the cursor to be hidden while in the background.
    // It is used by Barrier and other apps.
    let key = CString::new("SetsCursorInBackground").unwrap();
    let cf_key = CFStringCreateWithCString(
        kCFAllocatorDefault,
        key.as_ptr() as *const c_char,
        kCFStringEncodingUTF8,
    );
    if CGSSetConnectionProperty(
        _CGSDefaultConnection(),
        _CGSDefaultConnection(),
        cf_key,
        kCFBooleanTrue,
    ) != kCGErrorSuccess
    {
        return Err(MacosCaptureCreationError::CGCursorProperty);
    }
    CFRelease(cf_key as *const c_void);
    Ok(())
}

// From X11/X.h
bitflags! {
    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
    struct XMods: u32 {
        const ShiftMask = (1<<0);
        const LockMask = (1<<1);
        const ControlMask = (1<<2);
        const Mod1Mask = (1<<3);
        const Mod2Mask = (1<<4);
        const Mod3Mask = (1<<5);
        const Mod4Mask = (1<<6);
        const Mod5Mask = (1<<7);
    }
}
