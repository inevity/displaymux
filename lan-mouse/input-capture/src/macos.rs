use super::{
    Capture, CaptureContext, CaptureError, CaptureEvent, CaptureSource, Position,
    error::MacosCaptureCreationError,
    event_queue::{EventQueue, PushOutcome, QueuePoll},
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
        Arc, Mutex, MutexGuard, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::{Context, Poll},
    thread::{self},
    time::Duration,
};
use tokio::sync::{
    mpsc::{self, UnboundedSender},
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

fn covering_bounds(rectangles: impl IntoIterator<Item = (f64, f64, f64, f64)>) -> Option<Bounds> {
    let rectangles = rectangles.into_iter().collect::<Vec<_>>();
    if rectangles.iter().any(|&(x, y, width, height)| {
        !x.is_finite()
            || !y.is_finite()
            || !width.is_finite()
            || !height.is_finite()
            || width <= 0.0
            || height <= 0.0
            || !(x + width).is_finite()
            || !(y + height).is_finite()
    }) {
        return None;
    }
    let mut rectangles = rectangles.into_iter();
    let (xmin, ymin, width, height) = rectangles.next()?;
    let mut bounds = Bounds {
        xmin,
        xmax: xmin + width,
        ymin,
        ymax: ymin + height,
    };
    for (xmin, ymin, width, height) in rectangles {
        bounds.xmin = bounds.xmin.min(xmin);
        bounds.xmax = bounds.xmax.max(xmin + width);
        bounds.ymin = bounds.ymin.min(ymin);
        bounds.ymax = bounds.ymax.max(ymin + height);
    }
    Some(bounds)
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

type DisplayGeometry = Vec<(u32, (f64, f64, f64, f64))>;

fn lock_state(state: &Mutex<InputCaptureState>) -> MutexGuard<'_, InputCaptureState> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn fetch_display_bounds() -> Result<(Bounds, DisplayGeometry), MacosCaptureCreationError> {
    CGDisplay::active_displays()
        .map_err(MacosCaptureCreationError::ActiveDisplays)
        .and_then(|ids| {
            let mut geometry = ids
                .into_iter()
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
                .collect::<Vec<_>>();
            geometry.sort_by_key(|(display, _)| *display);
            covering_bounds(geometry.iter().map(|(_, rectangle)| *rectangle))
                .map(|bounds| (bounds, geometry))
                .ok_or(MacosCaptureCreationError::NoActiveDisplay)
        })
}

trait CursorOps {
    fn warp(&mut self, pos: CGPoint) -> Result<(), CaptureError>;
    fn disassociate(&mut self) -> Result<(), CaptureError>;
    fn reassociate(&mut self) -> Result<(), CaptureError>;
    fn hide(&mut self) -> Result<(), CaptureError>;
    fn show(&mut self) -> Result<(), CaptureError>;
}

struct NativeCursorOps;

impl CursorOps for NativeCursorOps {
    fn warp(&mut self, pos: CGPoint) -> Result<(), CaptureError> {
        log::trace!("Resetting cursor position to: {}, {}", pos.x, pos.y);
        CGDisplay::warp_mouse_cursor_position(pos).map_err(CaptureError::WarpCursor)
    }

    fn disassociate(&mut self) -> Result<(), CaptureError> {
        let err = unsafe { CGAssociateMouseAndMouseCursorPosition(0) };
        if err != kCGErrorSuccess {
            return Err(CaptureError::CoreGraphics(err));
        }
        Ok(())
    }

    fn reassociate(&mut self) -> Result<(), CaptureError> {
        let err = unsafe { CGAssociateMouseAndMouseCursorPosition(1) };
        if err != kCGErrorSuccess {
            return Err(CaptureError::CoreGraphics(err));
        }
        Ok(())
    }

    fn hide(&mut self) -> Result<(), CaptureError> {
        CGDisplay::hide_cursor(&CGDisplay::main()).map_err(CaptureError::CoreGraphics)
    }

    fn show(&mut self) -> Result<(), CaptureError> {
        CGDisplay::show_cursor(&CGDisplay::main()).map_err(CaptureError::CoreGraphics)
    }
}

struct CursorHardwareState {
    hidden: bool,
    disassociated: bool,
}

struct CursorController {
    desired_captured: AtomicBool,
    hardware: Mutex<CursorHardwareState>,
    context: CaptureContext,
    cursor_disassociated_flag: Arc<AtomicBool>,
}

impl CursorController {
    fn new(context: CaptureContext) -> Self {
        let initially_hidden = context.cursor_hidden();
        Self {
            desired_captured: AtomicBool::new(initially_hidden),
            hardware: Mutex::new(CursorHardwareState {
                hidden: initially_hidden,
                disassociated: false,
            }),
            context,
            cursor_disassociated_flag: Arc::new(AtomicBool::new(false)),
        }
    }

    fn disassociated_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cursor_disassociated_flag)
    }

    fn set_desired_captured(&self, captured: bool) {
        self.desired_captured.store(captured, Ordering::Release);
    }

    fn sync(&self) -> Result<(), CaptureError> {
        self.sync_with(None, &mut NativeCursorOps)
    }

    fn sync_enter(&self, enter_position: CGPoint) -> Result<(), CaptureError> {
        self.sync_with(Some(enter_position), &mut NativeCursorOps)
    }

    fn reassociate_if_needed(&self) -> Result<(), CaptureError> {
        let mut hw = self
            .hardware
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if hw.disassociated {
            NativeCursorOps.reassociate()?;
            hw.disassociated = false;
            self.cursor_disassociated_flag
                .store(false, Ordering::Release);
        }
        Ok(())
    }

    fn sync_with(
        &self,
        mut warp_pos: Option<CGPoint>,
        ops: &mut impl CursorOps,
    ) -> Result<(), CaptureError> {
        let mut hw = self
            .hardware
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            let want_captured = self.desired_captured.load(Ordering::Acquire);
            if want_captured {
                if let Some(pos) = warp_pos.take() {
                    ops.warp(pos)?;
                }
                if hw.disassociated && hw.hidden {
                    return Ok(());
                }
                if !hw.disassociated {
                    ops.disassociate()?;
                    hw.disassociated = true;
                    self.cursor_disassociated_flag
                        .store(true, Ordering::Release);
                }
                if !hw.hidden {
                    if let Err(err) = ops.hide() {
                        if hw.disassociated {
                            match ops.reassociate() {
                                Ok(()) => {
                                    hw.disassociated = false;
                                    self.cursor_disassociated_flag
                                        .store(false, Ordering::Release);
                                }
                                Err(reassoc_err) => {
                                    log::warn!(
                                        "failed to reassociate cursor after hide_cursor error: {reassoc_err}"
                                    );
                                }
                            }
                        }
                        return Err(err);
                    }
                    hw.hidden = true;
                    self.context.set_cursor_hidden(true);
                }
            } else {
                if !hw.disassociated && !hw.hidden {
                    return Ok(());
                }
                let reassociate_result = if hw.disassociated {
                    let res = ops.reassociate();
                    if res.is_ok() {
                        hw.disassociated = false;
                        self.cursor_disassociated_flag
                            .store(false, Ordering::Release);
                    }
                    res
                } else {
                    Ok(())
                };
                let show_result = if hw.hidden {
                    let res = ops.show();
                    if res.is_ok() {
                        hw.hidden = false;
                        self.context.set_cursor_hidden(false);
                    }
                    res
                } else {
                    Ok(())
                };
                reassociate_result.and(show_result)?;
            }
        }
    }
}

#[derive(Debug)]
struct InputCaptureState {
    /// active capture positions
    active_clients: Lazy<HashMap<Position, u64>>,
    context: CaptureContext,
    observed_context_epoch: u64,
    capture_epoch: u64,
    display_changing: Arc<AtomicBool>,
    display_generation: Arc<AtomicU64>,
    /// the currently entered capture position, if any
    current_pos: Option<Position>,
    /// released edge waiting for authoritative inward pointer motion
    rearm_pos: Option<Position>,
    /// bounds of the input capture area
    bounds: Bounds,
    display_geometry: DisplayGeometry,
    bounds_ready: bool,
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
        let mut res = Self {
            active_clients: Lazy::new(HashMap::new),
            observed_context_epoch: context.epoch(),
            capture_epoch: 0,
            context,
            display_changing: Arc::new(AtomicBool::new(false)),
            display_generation: Arc::new(AtomicU64::new(0)),
            current_pos: None,
            rearm_pos: None,
            bounds: Bounds::default(),
            display_geometry: Vec::new(),
            bounds_ready: false,
            modifier_state: Default::default(),
        };
        res.apply_bounds_update(fetch_display_bounds())?;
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

    // Apply a display bounds snapshot fetched outside the state mutex.
    fn apply_bounds_update(
        &mut self,
        result: Result<(Bounds, DisplayGeometry), MacosCaptureCreationError>,
    ) -> Result<(), MacosCaptureCreationError> {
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

    fn synchronize_context(&mut self) {
        let epoch = self.context.epoch();
        if self.observed_context_epoch != epoch {
            self.rearm_pos = None;
            self.observed_context_epoch = epoch;
        }
    }

    fn complete_motion_refresh(
        &mut self,
        motion_epoch: u64,
        bounds_result: Result<(Bounds, DisplayGeometry), MacosCaptureCreationError>,
    ) -> bool {
        if let Err(error) = self.apply_bounds_update(bounds_result) {
            tracing::debug!(%error, "No current display geometry for capture");
            return false;
        }
        // A motion sampled across a configuration change cannot prove either
        // contact or retreat. The next sample starts a fresh gesture context.
        self.context.is_current(motion_epoch) && !self.display_changing.load(Ordering::Acquire)
    }

    fn bump_capture_epoch(&mut self) -> u64 {
        self.capture_epoch = self
            .capture_epoch
            .checked_add(1)
            .expect("capture epoch exhausted");
        self.capture_epoch
    }

    /// start the input capture state transition and return the edge warp position
    /// and capture epoch; caller warps once, decouples cursor motion, and hides
    /// the cursor outside the state mutex
    fn start_capture(&mut self, event: &CGEvent, position: Position) -> (CGPoint, u64) {
        let mut location = event.location();
        let edge_offset = 1.0;
        // move cursor location to display bounds
        match position {
            Position::Left => location.x = self.bounds.xmin + edge_offset,
            Position::Right => location.x = self.bounds.xmax - edge_offset,
            Position::Top => location.y = self.bounds.ymin + edge_offset,
            Position::Bottom => location.y = self.bounds.ymax - edge_offset,
        };
        // Complete the native grab in the callback before publishing Begin.
        // A queued Grab could otherwise execute after a completed Release.
        self.current_pos = Some(position);
        self.rearm_pos = None;
        let epoch = self.bump_capture_epoch();
        (location, epoch)
    }
}

fn handle_producer_event(
    state: &Mutex<InputCaptureState>,
    cursor: &CursorController,
    producer_event: ProducerEvent,
    event_queue: &EventQueue,
) -> Result<(), CaptureError> {
    handle_producer_event_with(
        state,
        cursor,
        producer_event,
        event_queue,
        fetch_display_bounds,
        || cursor.sync(),
    )
}

fn handle_producer_event_with(
    state: &Mutex<InputCaptureState>,
    cursor: &CursorController,
    producer_event: ProducerEvent,
    event_queue: &EventQueue,
    mut fetch_bounds: impl FnMut() -> Result<(Bounds, DisplayGeometry), MacosCaptureCreationError>,
    mut sync_cursor: impl FnMut() -> Result<(), CaptureError>,
) -> Result<(), CaptureError> {
    log::debug!("handling event: {producer_event:?}");
    match producer_event {
        ProducerEvent::Release(completion) => {
            let released_pos = {
                let mut state = lock_state(state);
                let released_pos = state.current_pos.take();
                state.bump_capture_epoch();
                state.context.release_delivery();
                if released_pos.is_some() {
                    state.rearm_pos = released_pos;
                }
                cursor.set_desired_captured(false);
                released_pos
            };
            let result = sync_cursor();
            if result.is_err() && released_pos.is_some() {
                let mut state = lock_state(state);
                if state.rearm_pos == released_pos {
                    state.rearm_pos = None;
                }
            }
            let _ = completion.send(result.is_ok());
            result?;
        }
        ProducerEvent::ResumeIfFocused(pos, context_epoch, completion) => {
            let display_changing = {
                let mut state = lock_state(state);
                state.synchronize_context();
                state.display_changing.load(Ordering::Acquire)
            };
            if display_changing {
                let _ = completion.send(false);
                return Ok(());
            }
            let bounds_result = fetch_bounds();
            let resume_attempt = {
                let mut state = lock_state(state);
                state.synchronize_context();
                if state.display_changing.load(Ordering::Acquire)
                    || state.apply_bounds_update(bounds_result).is_err()
                {
                    None
                } else if state.context.is_current(context_epoch)
                    && state.current_pos.is_none()
                    && state.rearm_pos == Some(pos)
                    && state.active_clients.contains_key(&pos)
                {
                    state.current_pos = Some(pos);
                    state.rearm_pos = None;
                    let resume_epoch = state.bump_capture_epoch();
                    let delivery_epoch = state.context.delivery_epoch();
                    cursor.set_desired_captured(true);
                    Some((resume_epoch, delivery_epoch))
                } else {
                    None
                }
            };
            let Some((resume_epoch, delivery_epoch)) = resume_attempt else {
                let _ = completion.send(false);
                return Ok(());
            };
            if let Err(error) = sync_cursor() {
                let need_restore = {
                    let mut state = lock_state(state);
                    if state.current_pos == Some(pos) && state.capture_epoch == resume_epoch {
                        state.current_pos = None;
                        state.rearm_pos = Some(pos);
                        state.bump_capture_epoch();
                        cursor.set_desired_captured(false);
                        true
                    } else {
                        cursor.set_desired_captured(state.current_pos.is_some());
                        state.current_pos.is_none()
                    }
                };
                if need_restore {
                    let _ = sync_cursor();
                }
                let _ = completion.send(false);
                return Err(error);
            }
            let outcome = {
                let mut state = lock_state(state);
                if state.context.is_current(context_epoch)
                    && state.context.delivery_epoch() == delivery_epoch
                    && state.current_pos == Some(pos)
                    && state.capture_epoch == resume_epoch
                    && state.active_clients.contains_key(&pos)
                {
                    let source = state
                        .source(pos, context_epoch)
                        .expect("registered position");
                    match event_queue.push(source, CaptureEvent::Begin) {
                        PushOutcome::Queued => Ok(true),
                        PushOutcome::Overflow => {
                            log::error!(
                                "failed to queue resumed capture for {pos}: critical event queue overflowed; staying local"
                            );
                            state.current_pos = None;
                            state.rearm_pos = Some(pos);
                            state.bump_capture_epoch();
                            cursor.set_desired_captured(false);
                            Err(CaptureError::CriticalQueueOverflow)
                        }
                        PushOutcome::Closed => {
                            state.current_pos = None;
                            state.rearm_pos = Some(pos);
                            state.bump_capture_epoch();
                            cursor.set_desired_captured(false);
                            Ok(false)
                        }
                    }
                } else {
                    cursor.set_desired_captured(state.current_pos.is_some());
                    Ok(false)
                }
            };
            match outcome {
                Ok(true) => {
                    let _ = completion.send(true);
                }
                Ok(false) => {
                    let _ = sync_cursor();
                    let _ = completion.send(false);
                }
                Err(error) => {
                    let restore_result = sync_cursor();
                    let _ = completion.send(false);
                    restore_result?;
                    return Err(error);
                }
            }
        }
        ProducerEvent::Create(p, registration, completion) => {
            {
                let mut state = lock_state(state);
                state.active_clients.insert(p, registration);
                if state.rearm_pos == Some(p) {
                    state.rearm_pos = None;
                }
            }
            let _ = completion.send(true);
        }
        ProducerEvent::Destroy(p, completion) => {
            let need_restore = {
                let mut state = lock_state(state);
                let mut need_restore = false;
                if state.current_pos == Some(p) {
                    state.current_pos = None;
                    state.bump_capture_epoch();
                    cursor.set_desired_captured(false);
                    need_restore = true;
                }
                state.active_clients.remove(&p);
                if state.rearm_pos == Some(p) {
                    state.rearm_pos = None;
                }
                need_restore
            };
            let result = if need_restore { sync_cursor() } else { Ok(()) };
            let _ = completion.send(result.is_ok());
            result?;
        }
        ProducerEvent::EventTapDisabled => {
            // Tap death can happen mid-capture (TCC Accessibility
            // revoked, tap-timeout, etc). Release state so we
            // don't leave the cursor hidden or disassociated even if
            // the outer task only logs this error rather than propagating.
            {
                let mut state = lock_state(state);
                state.current_pos = None;
                state.rearm_pos = None;
                state.bump_capture_epoch();
                cursor.set_desired_captured(false);
            }
            sync_cursor()?;
            return Err(CaptureError::EventTapDisabled);
        }
        ProducerEvent::DisplayReconfigured => {
            // The macOS display configuration changed — a monitor
            // was plugged in/out, the resolution changed, the
            // arrangement was rearranged, etc. Re-fetch the
            // active-display bounds outside the state mutex so
            // barrier crossings and the cursor-warp on capture-start
            // use the current geometry without blocking the tap callback.
            let generation_before = {
                let state = lock_state(state);
                let generation = state.display_generation.load(Ordering::Acquire);
                if state.display_changing.load(Ordering::Acquire) {
                    log::debug!(
                        "skipping display bounds refresh while reconfiguration is in progress"
                    );
                    return Ok(());
                }
                generation
            };
            let bounds_result = fetch_bounds();
            let mut state = lock_state(state);
            if state.display_changing.load(Ordering::Acquire)
                || state.display_generation.load(Ordering::Acquire) != generation_before
            {
                log::debug!(
                    "discarding stale display bounds snapshot after newer display reconfiguration"
                );
                return Ok(());
            }
            state.rearm_pos = None;
            if let Err(e) = state.apply_bounds_update(bounds_result) {
                log::warn!("failed to refresh display bounds: {e}");
            } else {
                log::info!("display reconfigured: {:?}", state.bounds);
            }
        }
    };
    Ok(())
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

fn handle_tap_disabled_by_timeout(
    tap_mach_port: &OnceLock<usize>,
    enable_tap: impl FnOnce(usize),
) -> CallbackResult {
    // The kernel disables the tap when our callback runs
    // longer than ~1s on a single event — typical causes
    // are heavy load, scheduler contention, or this
    // process being briefly suspended (e.g. App Nap on a
    // long idle). It is NOT a fatal condition: Apple's
    // documented recovery is to call CGEventTapEnable
    // and resume processing. Re-enable in place and KEEP
    // existing capture state so the user doesn't see the
    // cursor pop back to the local screen mid-session.
    if let Some(&port) = tap_mach_port.get() {
        log::warn!("CGEventTap disabled by timeout — re-enabling");
        enable_tap(port);
    } else {
        log::error!(
            "CGEventTap disabled by timeout, but mach port not yet stored — cannot re-enable"
        );
    }
    CallbackResult::Keep
}

fn push_callback_events(
    event_queue: &EventQueue,
    lan_mouse_event: bool,
    capture_position: Option<Position>,
    source: Option<CaptureSource>,
    retreat_source: Option<CaptureSource>,
    res_events: &[CaptureEvent],
) -> (bool, bool) {
    let mut overflowed = false;
    let mut closed = false;
    if let Some(source) = retreat_source {
        match event_queue.push(source, CaptureEvent::EdgeRetreated) {
            PushOutcome::Queued => {}
            PushOutcome::Overflow => overflowed = true,
            PushOutcome::Closed => closed = true,
        }
    }
    let drop_event = dispatch_capture_events(
        lan_mouse_event,
        capture_position,
        res_events,
        |_position, event| {
            if !overflowed && !closed {
                if let Some(source) = source {
                    match event_queue.push(source, event) {
                        PushOutcome::Queued => {}
                        PushOutcome::Overflow => overflowed = true,
                        PushOutcome::Closed => closed = true,
                    }
                }
            }
        },
    );
    (drop_event && !closed, overflowed)
}

fn fail_closed_on_overflow(
    client_state: &Mutex<InputCaptureState>,
    cursor: &CursorController,
    sync_cursor: impl FnOnce() -> Result<(), CaptureError>,
) -> CallbackResult {
    log::error!("critical input queue overflowed; releasing capture state");
    {
        let mut state = lock_state(client_state);
        state.current_pos = None;
        state.bump_capture_epoch();
        cursor.set_desired_captured(false);
    }
    if let Err(error) = sync_cursor() {
        tracing::warn!(%error, "Could not restore cursor after queue overflow");
    }
    CallbackResult::Keep
}

#[allow(clippy::too_many_arguments)]
fn complete_native_capture_start(
    client_state: &Mutex<InputCaptureState>,
    cursor: &CursorController,
    new_pos: Position,
    start_epoch: u64,
    observation_epoch: u64,
    start_delivery_epoch: u64,
    sync_enter: impl FnOnce() -> Result<(), CaptureError>,
    sync_rollback: impl FnOnce() -> Result<(), CaptureError>,
) -> bool {
    match sync_enter() {
        Ok(()) => {
            let need_rollback = {
                let state = lock_state(client_state);
                let still_active = state.current_pos == Some(new_pos)
                    && state.capture_epoch == start_epoch
                    && state.context.is_current(observation_epoch)
                    && state.context.delivery_epoch() == start_delivery_epoch;
                if still_active {
                    return true;
                }
                let want_captured = state.current_pos.is_some();
                cursor.set_desired_captured(want_captured);
                !want_captured
            };
            if need_rollback {
                if let Err(error) = sync_rollback() {
                    tracing::warn!(
                        %error,
                        "Could not restore cursor after concurrent capture release"
                    );
                }
            }
            false
        }
        Err(error) => {
            tracing::warn!(%error, "Native capture did not start");
            let need_rollback = {
                let mut state = lock_state(client_state);
                if state.current_pos == Some(new_pos) && state.capture_epoch == start_epoch {
                    state.current_pos = None;
                    state.bump_capture_epoch();
                    cursor.set_desired_captured(false);
                } else if state.current_pos.is_none() && state.rearm_pos == Some(new_pos) {
                    state.rearm_pos = None;
                    cursor.set_desired_captured(false);
                } else {
                    cursor.set_desired_captured(state.current_pos.is_some());
                }
                state.current_pos.is_none()
            };
            if need_rollback {
                if let Err(rollback_error) = sync_rollback() {
                    tracing::warn!(
                        %rollback_error,
                        "Could not restore cursor after failed capture start"
                    );
                }
            }
            false
        }
    }
}

fn create_event_tap<'a>(
    client_state: Arc<Mutex<InputCaptureState>>,
    cursor: Arc<CursorController>,
    notify_tx: UnboundedSender<ProducerEvent>,
    event_queue: Arc<EventQueue>,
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
        if matches!(event_type, CGEventType::TapDisabledByTimeout) {
            return handle_tap_disabled_by_timeout(&tap_mach_port_cb, |port| unsafe {
                CGEventTapEnable(port as *mut c_void, true);
            });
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
            {
                let mut state = lock_state(&client_state);
                state.current_pos = None;
                state.rearm_pos = None;
                state.bump_capture_epoch();
                cursor.set_desired_captured(false);
                state.context.invalidate();
            }
            let _ = cursor.sync();
            notify_tx
                .send(ProducerEvent::EventTapDisabled)
                .unwrap_or_else(|e| {
                    log::error!("Failed to send notification: {e}");
                });
            return CallbackResult::Keep;
        }

        let source_user_data = cg_ev.get_integer_value_field(EventField::EVENT_SOURCE_USER_DATA);
        if source_user_data == LAN_MOUSE_POSITION_EVENT_SOURCE_USER_DATA {
            let mut state = lock_state(&client_state);
            state.rearm_pos = None;
            state.context.invalidate();
            return CallbackResult::Keep;
        }
        let lan_mouse_event = source_user_data == LAN_MOUSE_EVENT_SOURCE_USER_DATA;

        let mut state = lock_state(&client_state);
        let observation_epoch = state.context.epoch();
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
            state.synchronize_context();
            if state.display_changing.load(Ordering::Acquire) {
                state.current_pos = None;
                state.bump_capture_epoch();
                cursor.set_desired_captured(false);
                drop(state);
                if let Err(error) = cursor.sync() {
                    tracing::warn!(%error, "Could not restore cursor after geometry invalidation");
                }
                return CallbackResult::Keep;
            }
            let motion_epoch = state.context.epoch();
            drop(state);
            let bounds_result = fetch_display_bounds();
            state = lock_state(&client_state);
            if !state.complete_motion_refresh(motion_epoch, bounds_result) {
                state.current_pos = None;
                state.bump_capture_epoch();
                cursor.set_desired_captured(false);
                drop(state);
                if let Err(error) = cursor.sync() {
                    tracing::warn!(%error, "Could not restore cursor after geometry invalidation");
                }
                return CallbackResult::Keep;
            }
        }

        let mut capture_position = None;
        let mut retreat_position = None;
        let mut res_events = vec![];
        let mut started_native_capture = None;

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
                    let (enter_position, start_epoch) = state.start_capture(cg_ev, new_pos);
                    let start_delivery_epoch = state.context.delivery_epoch();
                    cursor.set_desired_captured(true);
                    started_native_capture =
                        Some((new_pos, enter_position, start_epoch, start_delivery_epoch));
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

        let source =
            capture_position.and_then(|position| state.source(position, observation_epoch));
        let retreat_source =
            retreat_position.and_then(|position| state.source(position, observation_epoch));
        drop(state);

        if let Some((new_pos, enter_position, start_epoch, start_delivery_epoch)) =
            started_native_capture
        {
            if !complete_native_capture_start(
                &client_state,
                &cursor,
                new_pos,
                start_epoch,
                observation_epoch,
                start_delivery_epoch,
                || cursor.sync_enter(enter_position),
                || cursor.sync(),
            ) {
                return CallbackResult::Keep;
            }
        }

        let (drop_event, overflowed) = push_callback_events(
            &event_queue,
            lan_mouse_event,
            capture_position,
            source,
            retreat_source,
            &res_events,
        );
        if overflowed {
            return fail_closed_on_overflow(&client_state, &cursor, || cursor.sync());
        }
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
    cursor: Arc<CursorController>,
    event_queue: Arc<EventQueue>,
    notify_tx: UnboundedSender<ProducerEvent>,
    ready: std::sync::mpsc::Sender<Result<CFRunLoop, MacosCaptureCreationError>>,
    exit: oneshot::Sender<()>,
) {
    struct ExitGuard(Arc<EventQueue>);
    impl Drop for ExitGuard {
        fn drop(&mut self) {
            self.0.close();
        }
    }
    let _exit_guard = ExitGuard(Arc::clone(&event_queue));

    let display_notifications = {
        let state = lock_state(&client_state);
        DisplayNotifications {
            notify: notify_tx.clone(),
            context: state.context.clone(),
            changing: state.display_changing.clone(),
            generation: state.display_generation.clone(),
        }
    };

    let _tap = match create_event_tap(
        client_state.clone(),
        Arc::clone(&cursor),
        notify_tx,
        event_queue,
    ) {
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
    let bounds_result = fetch_display_bounds();
    if let Err(error) = lock_state(&client_state).apply_bounds_update(bounds_result) {
        tracing::warn!(%error, "Capture is waiting for current display geometry");
    }
    ready
        .send(Ok(CFRunLoop::get_current()))
        .expect("channel closed");

    log::debug!("running CFRunLoop...");
    CFRunLoop::run_current();
    log::debug!("event tap thread exiting!...");

    if let Err(error) = cursor.reassociate_if_needed() {
        log::error!("failed to reassociate mouse cursor on event tap exit: {error}");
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
    if beginning {
        notifications.changing.store(true, Ordering::Release);
        notifications.generation.fetch_add(1, Ordering::AcqRel);
    } else {
        notifications.generation.fetch_add(1, Ordering::AcqRel);
        notifications.changing.store(false, Ordering::Release);
    }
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
    event_queue: Arc<EventQueue>,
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
        let state = Arc::new(Mutex::new(state));
        let cursor = Arc::new(CursorController::new(context));
        let cursor_disassociated = cursor.disassociated_flag();
        let event_queue = Arc::new(EventQueue::new());
        let producer_event_queue = Arc::clone(&event_queue);
        let tap_event_queue = Arc::clone(&event_queue);
        let (notify_tx, mut notify_rx) = mpsc::unbounded_channel();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (tap_exit_tx, mut tap_exit_rx) = oneshot::channel();

        unsafe {
            configure_cf_settings()?;
        }

        log::info!("Enabling CGEvent tap");
        let event_tap_thread_state = state.clone();
        let event_tap_thread_cursor = Arc::clone(&cursor);
        let event_tap_notify = notify_tx.clone();
        thread::spawn(move || {
            event_tap_thread(
                event_tap_thread_state,
                event_tap_thread_cursor,
                tap_event_queue,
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
                        handle_producer_event(
                            &state,
                            &cursor,
                            producer_event,
                            &producer_event_queue,
                        )
                        .unwrap_or_else(|e| {
                            log::error!("Failed to handle producer event: {e}");
                        });
                    }
                    _ = &mut tap_exit_rx => break,
                }
            }
            // restore cursor association and visibility outside the state mutex
            {
                let mut state = lock_state(&state);
                state.current_pos = None;
                state.bump_capture_epoch();
                cursor.set_desired_captured(false);
            }
            let _ = cursor.sync();
        });

        Ok(Self {
            event_queue,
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
        let release_result = self.release().await;
        terminate_with(
            &self.event_queue,
            release_result,
            || self.run_loop.stop(),
            async {
                let _ = (&mut self.task).await;
            },
        )
        .await
    }
}

async fn terminate_with(
    event_queue: &EventQueue,
    release_result: Result<(), CaptureError>,
    stop_run_loop: impl FnOnce(),
    wait_task: impl std::future::Future<Output = ()>,
) -> Result<(), CaptureError> {
    stop_run_loop();
    event_queue.close();
    wait_task.await;
    release_result
}

fn poll_event_queue(
    event_queue: &EventQueue,
    cx: &mut Context<'_>,
) -> Poll<Option<Result<(CaptureSource, CaptureEvent), CaptureError>>> {
    match event_queue.poll(cx) {
        Poll::Ready(QueuePoll::Event(event)) => Poll::Ready(Some(Ok(event))),
        Poll::Ready(QueuePoll::Overflow) => {
            Poll::Ready(Some(Err(CaptureError::CriticalQueueOverflow)))
        }
        Poll::Ready(QueuePoll::Closed) => Poll::Ready(None),
        Poll::Pending => Poll::Pending,
    }
}

impl Stream for MacOSInputCapture {
    type Item = Result<(CaptureSource, CaptureEvent), CaptureError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        poll_event_queue(&self.event_queue, cx)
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

    fn test_state(context: CaptureContext) -> InputCaptureState {
        let mut active_clients = HashMap::new();
        active_clients.insert(Position::Left, 1);
        let mut state = InputCaptureState {
            active_clients: Lazy::new(HashMap::new),
            observed_context_epoch: context.epoch(),
            capture_epoch: 0,
            context,
            display_changing: Arc::new(AtomicBool::new(false)),
            display_generation: Arc::new(AtomicU64::new(0)),
            current_pos: None,
            rearm_pos: None,
            bounds: Bounds {
                xmin: 0.0,
                xmax: 1920.0,
                ymin: 0.0,
                ymax: 1080.0,
            },
            display_geometry: vec![(1, (0.0, 0.0, 1920.0, 1080.0))],
            bounds_ready: true,
            modifier_state: Default::default(),
        };
        *state.active_clients = active_clients;
        state
    }

    fn noop_context() -> Context<'static> {
        use std::task::{Wake, Waker};
        struct NoopWake;
        impl Wake for NoopWake {
            fn wake(self: Arc<Self>) {}
        }
        let waker = Waker::from(Arc::new(NoopWake));
        Context::from_waker(Box::leak(Box::new(waker)))
    }

    fn motion_event(dx: f64) -> CaptureEvent {
        CaptureEvent::Input(Event::Pointer(PointerEvent::Motion {
            time: 0,
            dx,
            dy: 0.0,
        }))
    }

    fn button_event(state: u32) -> CaptureEvent {
        CaptureEvent::Input(Event::Pointer(PointerEvent::Button {
            time: 0,
            button: BTN_LEFT,
            state,
        }))
    }

    #[test]
    fn start_motion_and_release_warp_once_and_restore_cursor() {
        let context = CaptureContext::default();
        let state = Mutex::new(test_state(context.clone()));
        let cursor = CursorController::new(context.clone());
        let disassociated = cursor.disassociated_flag();
        let queue = EventQueue::new();
        let mut ops = MockCursorOps::default();
        let enter = CGPoint::new(1.0, 500.0);

        {
            let mut inner = lock_state(&state);
            inner.current_pos = Some(Position::Left);
            inner.rearm_pos = None;
            cursor.set_desired_captured(true);
        }
        cursor.sync_with(Some(enter), &mut ops).unwrap();
        assert_eq!(lock_state(&state).current_pos, Some(Position::Left));
        assert_eq!(lock_state(&state).rearm_pos, None);
        assert!(context.cursor_hidden());
        assert!(disassociated.load(Ordering::Acquire));
        assert_eq!(ops.warps.len(), 1);
        assert_eq!(ops.disassociates, 1);
        assert_eq!(ops.hides, 1);

        // Captured motion events must not issue additional cursor warps.
        for _ in 0..10 {
            cursor.sync_with(None, &mut ops).unwrap();
        }
        assert_eq!(ops.warps.len(), 1);
        assert!(disassociated.load(Ordering::Acquire));
        assert!(context.cursor_hidden());

        // Release reassociates and shows the cursor and arms the released edge.
        let (tx, rx) = oneshot::channel();
        handle_producer_event_with(
            &state,
            &cursor,
            ProducerEvent::Release(tx),
            &queue,
            || unreachable!(),
            || cursor.sync_with(None, &mut ops),
        )
        .unwrap();
        assert!(rx.blocking_recv().unwrap());
        assert_eq!(lock_state(&state).current_pos, None);
        assert_eq!(lock_state(&state).rearm_pos, Some(Position::Left));
        assert!(!context.cursor_hidden());
        assert!(!disassociated.load(Ordering::Acquire));
        assert_eq!(ops.reassociates, 1);
        assert_eq!(ops.shows, 1);
    }

    #[test]
    fn start_rolls_back_disassociation_when_hide_fails() {
        let context = CaptureContext::default();
        let cursor = CursorController::new(context.clone());
        let disassociated = cursor.disassociated_flag();
        let mut ops = MockCursorOps {
            fail_hide: true,
            ..Default::default()
        };

        cursor.set_desired_captured(true);
        assert!(
            cursor
                .sync_with(Some(CGPoint::new(1919.0, 200.0)), &mut ops)
                .is_err()
        );
        assert!(!context.cursor_hidden());
        assert!(!disassociated.load(Ordering::Acquire));
        assert_eq!(ops.disassociates, 1);
        assert_eq!(ops.reassociates, 1);
    }

    #[test]
    fn destroy_restores_cursor_only_for_active_position() {
        let context = CaptureContext::default();
        let mut inner = test_state(context.clone());
        inner.active_clients.insert(Position::Right, 2);
        inner.current_pos = Some(Position::Right);
        let state = Mutex::new(inner);
        let cursor = CursorController::new(context.clone());
        let disassociated = cursor.disassociated_flag();
        let queue = EventQueue::new();
        let mut ops = MockCursorOps::default();

        cursor.set_desired_captured(true);
        cursor
            .sync_with(Some(CGPoint::new(1919.0, 400.0)), &mut ops)
            .unwrap();

        // Destroying an inactive edge leaves active capture intact.
        let (tx, rx) = oneshot::channel();
        handle_producer_event_with(
            &state,
            &cursor,
            ProducerEvent::Destroy(Position::Left, tx),
            &queue,
            || unreachable!(),
            || cursor.sync_with(None, &mut ops),
        )
        .unwrap();
        assert!(rx.blocking_recv().unwrap());
        assert_eq!(lock_state(&state).current_pos, Some(Position::Right));
        assert!(disassociated.load(Ordering::Acquire));
        assert!(context.cursor_hidden());

        // Destroying the active edge restores cursor association and visibility.
        let (tx, rx) = oneshot::channel();
        handle_producer_event_with(
            &state,
            &cursor,
            ProducerEvent::Destroy(Position::Right, tx),
            &queue,
            || unreachable!(),
            || cursor.sync_with(None, &mut ops),
        )
        .unwrap();
        assert!(rx.blocking_recv().unwrap());
        assert_eq!(lock_state(&state).current_pos, None);
        assert_eq!(lock_state(&state).rearm_pos, None);
        assert!(!disassociated.load(Ordering::Acquire));
        assert!(!context.cursor_hidden());
        assert_eq!(ops.reassociates, 1);
        assert_eq!(ops.shows, 1);
    }

    #[test]
    fn resume_rolls_back_on_hide_or_queue_failure() {
        use crate::event_queue::CRITICAL_EVENT_CAPACITY;

        let context = CaptureContext::default();
        let mut inner = test_state(context.clone());
        inner.active_clients.insert(Position::Top, 3);
        inner.rearm_pos = Some(Position::Top);
        let state = Mutex::new(inner);
        let cursor = CursorController::new(context.clone());
        let disassociated = cursor.disassociated_flag();
        let queue = EventQueue::new();
        let epoch = context.epoch();
        let bounds = || {
            Ok((
                Bounds {
                    xmin: 0.0,
                    xmax: 1920.0,
                    ymin: 0.0,
                    ymax: 1080.0,
                },
                vec![(1, (0.0, 0.0, 1920.0, 1080.0))],
            ))
        };

        let mut ops = MockCursorOps {
            fail_hide: true,
            ..Default::default()
        };
        let (tx, rx) = oneshot::channel();
        assert!(
            handle_producer_event_with(
                &state,
                &cursor,
                ProducerEvent::ResumeIfFocused(Position::Top, epoch, tx),
                &queue,
                bounds,
                || cursor.sync_with(None, &mut ops),
            )
            .is_err()
        );
        assert!(!rx.blocking_recv().unwrap());
        assert_eq!(lock_state(&state).current_pos, None);
        assert_eq!(lock_state(&state).rearm_pos, Some(Position::Top));
        assert!(!disassociated.load(Ordering::Acquire));
        assert!(!context.cursor_hidden());
        assert_eq!(ops.disassociates, 1);
        assert_eq!(ops.reassociates, 1);

        ops.fail_hide = false;
        let full_queue = EventQueue::new();
        let source = context.source(Position::Top, 3);
        for idx in 0..CRITICAL_EVENT_CAPACITY {
            assert_eq!(
                full_queue.push(source, button_event((idx & 1) as u32)),
                PushOutcome::Queued
            );
        }
        let (tx, rx) = oneshot::channel();
        assert!(matches!(
            handle_producer_event_with(
                &state,
                &cursor,
                ProducerEvent::ResumeIfFocused(Position::Top, epoch, tx),
                &full_queue,
                bounds,
                || cursor.sync_with(None, &mut ops),
            ),
            Err(CaptureError::CriticalQueueOverflow)
        ));
        assert!(!rx.blocking_recv().unwrap());
        assert_eq!(lock_state(&state).current_pos, None);
        assert_eq!(lock_state(&state).rearm_pos, Some(Position::Top));
        assert!(!disassociated.load(Ordering::Acquire));
        assert!(!context.cursor_hidden());
        assert_eq!(ops.disassociates, 2);
        assert_eq!(ops.reassociates, 2);
        assert_eq!(ops.hides, 1);
        assert_eq!(ops.shows, 1);

        // Successful resume re-decouples and hides the cursor without warping.
        let (tx, rx) = oneshot::channel();
        handle_producer_event_with(
            &state,
            &cursor,
            ProducerEvent::ResumeIfFocused(Position::Top, epoch, tx),
            &queue,
            bounds,
            || cursor.sync_with(None, &mut ops),
        )
        .unwrap();
        assert!(rx.blocking_recv().unwrap());
        assert_eq!(lock_state(&state).current_pos, Some(Position::Top));
        assert_eq!(lock_state(&state).rearm_pos, None);
        assert!(disassociated.load(Ordering::Acquire));
        assert!(context.cursor_hidden());
        assert!(ops.warps.is_empty());
        assert_eq!(ops.disassociates, 3);
        assert_eq!(ops.hides, 2);
    }

    #[test]
    fn tap_disable_and_geometry_invalidation_restore_cursor() {
        let context = CaptureContext::default();
        let mut inner = test_state(context.clone());
        inner.current_pos = Some(Position::Bottom);
        let state = Mutex::new(inner);
        let cursor = CursorController::new(context.clone());
        let disassociated = cursor.disassociated_flag();
        let queue = EventQueue::new();
        let mut ops = MockCursorOps::default();

        cursor.set_desired_captured(true);
        cursor
            .sync_with(Some(CGPoint::new(500.0, 1079.0)), &mut ops)
            .unwrap();
        assert!(matches!(
            handle_producer_event_with(
                &state,
                &cursor,
                ProducerEvent::EventTapDisabled,
                &queue,
                || unreachable!(),
                || cursor.sync_with(None, &mut ops),
            ),
            Err(CaptureError::EventTapDisabled)
        ));
        assert_eq!(lock_state(&state).current_pos, None);
        assert_eq!(lock_state(&state).rearm_pos, None);
        assert!(!disassociated.load(Ordering::Acquire));
        assert!(!context.cursor_hidden());
        assert_eq!(ops.reassociates, 1);
        assert_eq!(ops.shows, 1);

        // Geometry invalidation also restores both cursor association and visibility.
        {
            let mut inner = lock_state(&state);
            inner.current_pos = Some(Position::Left);
            cursor.set_desired_captured(true);
        }
        cursor
            .sync_with(Some(CGPoint::new(1.0, 300.0)), &mut ops)
            .unwrap();
        {
            let mut inner = lock_state(&state);
            let motion_epoch = inner.context.epoch();
            assert!(!inner.complete_motion_refresh(
                motion_epoch,
                Err(MacosCaptureCreationError::NoActiveDisplay),
            ));
            inner.current_pos = None;
            cursor.set_desired_captured(false);
        }
        cursor.sync_with(None, &mut ops).unwrap();
        assert_eq!(lock_state(&state).current_pos, None);
        assert!(!disassociated.load(Ordering::Acquire));
        assert!(!context.cursor_hidden());
        assert_eq!(ops.reassociates, 2);
        assert_eq!(ops.shows, 2);
    }

    #[test]
    fn motion_burst_of_1000_samples_coalesces_without_blocking_or_crossing_critical_events() {
        let context = CaptureContext::default();
        let source = context.source(Position::Left, 1);
        let queue = EventQueue::new();

        for sample in 1..=1000 {
            let (drop_event, overflowed) = push_callback_events(
                &queue,
                false,
                Some(Position::Left),
                Some(source),
                None,
                &[motion_event(sample as f64)],
            );
            assert!(drop_event);
            assert!(!overflowed);
        }

        let (drop_event, overflowed) = push_callback_events(
            &queue,
            false,
            Some(Position::Left),
            Some(source),
            None,
            &[button_event(1)],
        );
        assert!(drop_event);
        assert!(!overflowed);

        for sample in 1..=500 {
            let (_, overflowed) = push_callback_events(
                &queue,
                false,
                Some(Position::Left),
                Some(source),
                None,
                &[motion_event(sample as f64)],
            );
            assert!(!overflowed);
        }

        let (_, overflowed) = push_callback_events(
            &queue,
            false,
            Some(Position::Left),
            Some(source),
            None,
            &[button_event(0)],
        );
        assert!(!overflowed);

        let mut cx = noop_context();
        let mut observed = Vec::new();
        while let Poll::Ready(Some(Ok((_, event)))) = poll_event_queue(&queue, &mut cx) {
            observed.push(event);
        }

        assert_eq!(
            observed,
            vec![
                motion_event(1000.0),
                button_event(1),
                motion_event(500.0),
                button_event(0),
            ]
        );
        assert!(poll_event_queue(&queue, &mut cx).is_pending());
    }

    #[test]
    fn critical_overflow_fails_closed_releases_capture_and_surfaces_error() {
        use crate::event_queue::CRITICAL_EVENT_CAPACITY;

        let context = CaptureContext::default();
        let source = context.source(Position::Left, 1);
        let mut inner_state = test_state(context.clone());
        inner_state.current_pos = Some(Position::Left);
        let state = Mutex::new(inner_state);
        let cursor = CursorController::new(context.clone());
        let disassociated = cursor.disassociated_flag();
        let mut ops = MockCursorOps::default();
        cursor.set_desired_captured(true);
        cursor.sync_with(None, &mut ops).unwrap();
        assert!(context.cursor_hidden());
        assert!(disassociated.load(Ordering::Acquire));

        let queue = EventQueue::new();
        for idx in 0..CRITICAL_EVENT_CAPACITY {
            let (_, overflowed) = push_callback_events(
                &queue,
                false,
                Some(Position::Left),
                Some(source),
                None,
                &[button_event((idx & 1) as u32)],
            );
            assert!(!overflowed);
        }

        let (_, overflowed) = push_callback_events(
            &queue,
            false,
            Some(Position::Left),
            Some(source),
            None,
            &[button_event(1)],
        );
        assert!(overflowed);

        let callback_result =
            fail_closed_on_overflow(&state, &cursor, || cursor.sync_with(None, &mut ops));
        assert!(matches!(callback_result, CallbackResult::Keep));
        assert_eq!(lock_state(&state).current_pos, None);
        assert_eq!(ops.reassociates, 1);
        assert_eq!(ops.shows, 1);
        assert!(!context.cursor_hidden());
        assert!(!disassociated.load(Ordering::Acquire));

        let mut cx = noop_context();
        assert!(matches!(
            poll_event_queue(&queue, &mut cx),
            Poll::Ready(Some(Err(CaptureError::CriticalQueueOverflow)))
        ));
        queue.close();
        assert!(matches!(
            poll_event_queue(&queue, &mut cx),
            Poll::Ready(None)
        ));
    }

    #[test]
    fn tap_disabled_by_timeout_recovers_without_locking_state() {
        let context = CaptureContext::default();
        let state = Mutex::new(test_state(context));
        let _held_guard = lock_state(&state);

        let tap_mach_port = OnceLock::new();
        let _ = tap_mach_port.set(0x1234usize);
        let mut enabled_port = None;

        let result = handle_tap_disabled_by_timeout(&tap_mach_port, |port| {
            enabled_port = Some(port);
        });

        assert_eq!(enabled_port, Some(0x1234usize));
        assert!(matches!(result, CallbackResult::Keep));
    }

    #[test]
    fn cursor_controller_reconciles_concurrent_capture_and_release_balanced() {
        struct ConcurrentReleaseOps<'a> {
            cursor: &'a CursorController,
            disassociates: usize,
            reassociates: usize,
            hides: usize,
            shows: usize,
        }

        impl CursorOps for ConcurrentReleaseOps<'_> {
            fn warp(&mut self, _pos: CGPoint) -> Result<(), CaptureError> {
                Ok(())
            }

            fn disassociate(&mut self) -> Result<(), CaptureError> {
                self.disassociates += 1;
                Ok(())
            }

            fn reassociate(&mut self) -> Result<(), CaptureError> {
                self.reassociates += 1;
                Ok(())
            }

            fn hide(&mut self) -> Result<(), CaptureError> {
                self.hides += 1;
                // Simulate a concurrent Release changing desired state while hide_cursor is in flight.
                self.cursor.set_desired_captured(false);
                Ok(())
            }

            fn show(&mut self) -> Result<(), CaptureError> {
                self.shows += 1;
                Ok(())
            }
        }

        let context = CaptureContext::default();
        let cursor = CursorController::new(context.clone());
        let disassociated = cursor.disassociated_flag();
        cursor.set_desired_captured(true);

        let mut ops = ConcurrentReleaseOps {
            cursor: &cursor,
            disassociates: 0,
            reassociates: 0,
            hides: 0,
            shows: 0,
        };
        cursor.sync_with(None, &mut ops).unwrap();

        assert_eq!(ops.disassociates, 1);
        assert_eq!(ops.reassociates, 1);
        assert_eq!(ops.hides, 1);
        assert_eq!(ops.shows, 1);
        assert!(!context.cursor_hidden());
        assert!(!disassociated.load(Ordering::Acquire));
    }

    #[test]
    fn handle_producer_event_runs_coregraphics_ipcs_outside_state_mutex() {
        use crate::event_queue::CRITICAL_EVENT_CAPACITY;

        let context = CaptureContext::default();
        let mut inner_state = test_state(context.clone());
        inner_state.current_pos = Some(Position::Left);
        let state = Mutex::new(inner_state);
        let cursor = CursorController::new(context.clone());
        let disassociated = cursor.disassociated_flag();
        let mut ops = MockCursorOps::default();
        cursor.set_desired_captured(true);
        cursor.sync_with(None, &mut ops).unwrap();
        let queue = EventQueue::new();

        // 1. DisplayReconfigured must fetch bounds with state mutex unlocked.
        let new_bounds = Bounds {
            xmin: -1280.0,
            xmax: 1920.0,
            ymin: 0.0,
            ymax: 1080.0,
        };
        let new_geometry = vec![
            (1, (0.0, 0.0, 1920.0, 1080.0)),
            (2, (-1280.0, 0.0, 1280.0, 800.0)),
        ];
        handle_producer_event_with(
            &state,
            &cursor,
            ProducerEvent::DisplayReconfigured,
            &queue,
            || {
                assert!(
                    state.try_lock().is_ok(),
                    "state mutex must not be held during CGDisplay bounds query"
                );
                Ok((
                    Bounds {
                        xmin: new_bounds.xmin,
                        xmax: new_bounds.xmax,
                        ymin: new_bounds.ymin,
                        ymax: new_bounds.ymax,
                    },
                    new_geometry.clone(),
                ))
            },
            || unreachable!("DisplayReconfigured should not touch cursor state"),
        )
        .unwrap();
        assert_eq!(lock_state(&state).bounds, new_bounds);

        // 2. Release must sync cursor outside state mutex and set rearm_pos.
        let (tx, rx) = oneshot::channel();
        handle_producer_event_with(
            &state,
            &cursor,
            ProducerEvent::Release(tx),
            &queue,
            || unreachable!("Release should not query display bounds"),
            || {
                assert!(
                    state.try_lock().is_ok(),
                    "state mutex must not be held during cursor restore"
                );
                cursor.sync_with(None, &mut ops)
            },
        )
        .unwrap();
        assert!(rx.blocking_recv().unwrap());
        assert_eq!(lock_state(&state).current_pos, None);
        assert_eq!(lock_state(&state).rearm_pos, Some(Position::Left));
        assert!(!context.cursor_hidden());
        assert!(!disassociated.load(Ordering::Acquire));

        // 3. ResumeIfFocused on a full critical queue rolls back state & cursor outside mutex.
        let epoch = context.epoch();
        let source = context.source(Position::Left, 1);
        for idx in 0..CRITICAL_EVENT_CAPACITY {
            assert_eq!(
                queue.push(source, button_event((idx & 1) as u32)),
                PushOutcome::Queued
            );
        }

        let mut resume_ops = MockCursorOps::default();
        let (tx, rx) = oneshot::channel();
        let err = handle_producer_event_with(
            &state,
            &cursor,
            ProducerEvent::ResumeIfFocused(Position::Left, epoch, tx),
            &queue,
            || {
                assert!(
                    state.try_lock().is_ok(),
                    "state mutex must not be held during ResumeIfFocused bounds query"
                );
                Ok((
                    Bounds {
                        xmin: new_bounds.xmin,
                        xmax: new_bounds.xmax,
                        ymin: new_bounds.ymin,
                        ymax: new_bounds.ymax,
                    },
                    new_geometry.clone(),
                ))
            },
            || {
                assert!(
                    state.try_lock().is_ok(),
                    "state mutex must not be held during ResumeIfFocused cursor sync"
                );
                cursor.sync_with(None, &mut resume_ops)
            },
        )
        .unwrap_err();

        assert!(matches!(err, CaptureError::CriticalQueueOverflow));
        assert!(!rx.blocking_recv().unwrap());
        assert_eq!(lock_state(&state).current_pos, None);
        assert_eq!(lock_state(&state).rearm_pos, Some(Position::Left));
        assert_eq!(resume_ops.disassociates, 1);
        assert_eq!(resume_ops.reassociates, 1);
        assert_eq!(resume_ops.hides, 1);
        assert_eq!(resume_ops.shows, 1);
        assert!(!context.cursor_hidden());
        assert!(!disassociated.load(Ordering::Acquire));
    }

    #[test]
    fn callback_latency_stays_bounded_under_backpressure_and_concurrent_producer_events() {
        use std::time::Instant;

        let context = CaptureContext::default();
        let mut inner_state = test_state(context.clone());
        inner_state.current_pos = Some(Position::Left);
        let state = Arc::new(Mutex::new(inner_state));
        let cursor = Arc::new(CursorController::new(context));
        let queue = Arc::new(EventQueue::new());
        let done = Arc::new(AtomicBool::new(false));

        let producer_state = Arc::clone(&state);
        let producer_cursor = Arc::clone(&cursor);
        let producer_queue = Arc::clone(&queue);
        let producer_done = Arc::clone(&done);
        let producer = thread::spawn(move || {
            let mut iteration = 0usize;
            let mut ops = MockCursorOps::default();
            while !producer_done.load(Ordering::Acquire) {
                if iteration.is_multiple_of(2) {
                    let _ = handle_producer_event_with(
                        &producer_state,
                        &producer_cursor,
                        ProducerEvent::DisplayReconfigured,
                        &producer_queue,
                        || {
                            thread::sleep(Duration::from_millis(15));
                            Ok((
                                Bounds {
                                    xmin: 0.0,
                                    xmax: 1920.0,
                                    ymin: 0.0,
                                    ymax: 1080.0,
                                },
                                vec![(1, (0.0, 0.0, 1920.0, 1080.0))],
                            ))
                        },
                        || Ok(()),
                    );
                } else {
                    let (tx, _rx) = oneshot::channel();
                    let _ = handle_producer_event_with(
                        &producer_state,
                        &producer_cursor,
                        ProducerEvent::Release(tx),
                        &producer_queue,
                        || unreachable!(),
                        || {
                            thread::sleep(Duration::from_millis(15));
                            producer_cursor.sync_with(None, &mut ops)
                        },
                    );
                }
                iteration += 1;
            }
        });

        let mut max_latency = Duration::ZERO;
        for sample in 1..=1000 {
            let start = Instant::now();
            let source = {
                let state = lock_state(&state);
                let epoch = state.context.epoch();
                state.source(Position::Left, epoch)
            };
            let (_, overflowed) = push_callback_events(
                &queue,
                false,
                Some(Position::Left),
                source,
                None,
                &[motion_event(sample as f64)],
            );
            let elapsed = start.elapsed();
            assert!(!overflowed);
            if elapsed > max_latency {
                max_latency = elapsed;
            }
            if sample % 100 == 0 {
                thread::sleep(Duration::from_millis(2));
            }
        }

        done.store(true, Ordering::Release);
        producer.join().unwrap();

        // Each simulated CoreGraphics IPC sleeps 15ms; callback latency must stay well below that.
        assert!(
            max_latency < Duration::from_millis(10),
            "callback latency exceeded bound: {max_latency:?}"
        );
    }

    #[test]
    fn capture_start_does_not_override_concurrent_release_and_returns_passthrough() {
        let context = CaptureContext::default();
        let state = Mutex::new(test_state(context.clone()));
        let cursor = CursorController::new(context.clone());
        let disassociated = cursor.disassociated_flag();
        let queue = EventQueue::new();
        let ops = std::cell::RefCell::new(MockCursorOps::default());
        let enter = CGPoint::new(1.0, 500.0);

        let (observation_epoch, start_epoch, start_delivery_epoch) = {
            let mut inner = lock_state(&state);
            let obs = inner.context.epoch();
            let delivery = inner.context.delivery_epoch();
            inner.current_pos = Some(Position::Left);
            inner.rearm_pos = None;
            let epoch = inner.bump_capture_epoch();
            cursor.set_desired_captured(true);
            (obs, epoch, delivery)
        };

        let should_publish = complete_native_capture_start(
            &state,
            &cursor,
            Position::Left,
            start_epoch,
            observation_epoch,
            start_delivery_epoch,
            || {
                // Capture enter finishes hardware sync, then a concurrent Release
                // intervenes before the callback re-checks state.
                cursor.sync_with(Some(enter), &mut *ops.borrow_mut())?;
                let (tx, rx) = oneshot::channel();
                handle_producer_event_with(
                    &state,
                    &cursor,
                    ProducerEvent::Release(tx),
                    &queue,
                    || unreachable!(),
                    || cursor.sync_with(None, &mut *ops.borrow_mut()),
                )?;
                assert!(rx.blocking_recv().unwrap());
                Ok(())
            },
            || cursor.sync_with(None, &mut *ops.borrow_mut()),
        );

        let ops = ops.into_inner();
        assert!(!should_publish);
        assert_eq!(lock_state(&state).current_pos, None);
        assert_eq!(lock_state(&state).rearm_pos, Some(Position::Left));
        assert!(!context.cursor_hidden());
        assert!(!disassociated.load(Ordering::Acquire));
        assert_eq!(ops.warps.len(), 1);
        assert_eq!((ops.warps[0].x, ops.warps[0].y), (enter.x, enter.y));
        assert_eq!(ops.disassociates, 1);
        assert_eq!(ops.reassociates, 1);
        assert_eq!(ops.hides, 1);
        assert_eq!(ops.shows, 1);
    }

    #[test]
    fn capture_start_failure_rolls_back_rearm_pos_and_cursor_after_concurrent_release() {
        let context = CaptureContext::default();
        let state = Mutex::new(test_state(context.clone()));
        let cursor = CursorController::new(context.clone());
        let disassociated = cursor.disassociated_flag();
        let queue = EventQueue::new();
        let ops = std::cell::RefCell::new(MockCursorOps {
            fail_hide: true,
            ..Default::default()
        });
        let enter = CGPoint::new(1.0, 500.0);

        let (observation_epoch, start_epoch, start_delivery_epoch) = {
            let mut inner = lock_state(&state);
            let obs = inner.context.epoch();
            let delivery = inner.context.delivery_epoch();
            inner.current_pos = Some(Position::Left);
            inner.rearm_pos = None;
            let epoch = inner.bump_capture_epoch();
            cursor.set_desired_captured(true);
            (obs, epoch, delivery)
        };

        let should_publish = complete_native_capture_start(
            &state,
            &cursor,
            Position::Left,
            start_epoch,
            observation_epoch,
            start_delivery_epoch,
            || {
                let err = cursor
                    .sync_with(Some(enter), &mut *ops.borrow_mut())
                    .unwrap_err();
                // Simulate a concurrent Release seeing the transient current_pos
                // and arming rearm_pos before the failed start rolls back.
                let (tx, rx) = oneshot::channel();
                handle_producer_event_with(
                    &state,
                    &cursor,
                    ProducerEvent::Release(tx),
                    &queue,
                    || unreachable!(),
                    || cursor.sync_with(None, &mut *ops.borrow_mut()),
                )
                .unwrap();
                assert!(rx.blocking_recv().unwrap());
                assert_eq!(lock_state(&state).rearm_pos, Some(Position::Left));
                Err(err)
            },
            || cursor.sync_with(None, &mut *ops.borrow_mut()),
        );

        let ops = ops.into_inner();
        assert!(!should_publish);
        assert_eq!(lock_state(&state).current_pos, None);
        assert_eq!(lock_state(&state).rearm_pos, None);
        assert!(!context.cursor_hidden());
        assert!(!disassociated.load(Ordering::Acquire));
        assert_eq!(ops.disassociates, 1);
        assert_eq!(ops.reassociates, 1);
    }

    #[test]
    fn resume_if_focused_sets_current_pos_before_cursor_sync_and_barrier_still_warps() {
        let context = CaptureContext::default();
        let mut inner = test_state(context.clone());
        inner.rearm_pos = Some(Position::Left);
        let state = Mutex::new(inner);
        let cursor = CursorController::new(context.clone());
        let queue = EventQueue::new();
        let epoch = context.epoch();
        let mut ops = MockCursorOps::default();
        let mut observed_pos_during_sync = None;
        let mut observed_rearm_during_sync = Some(Position::Left);

        let (tx, rx) = oneshot::channel();
        handle_producer_event_with(
            &state,
            &cursor,
            ProducerEvent::ResumeIfFocused(Position::Left, epoch, tx),
            &queue,
            || {
                Ok((
                    Bounds {
                        xmin: 0.0,
                        xmax: 1920.0,
                        ymin: 0.0,
                        ymax: 1080.0,
                    },
                    vec![(1, (0.0, 0.0, 1920.0, 1080.0))],
                ))
            },
            || {
                let guard = lock_state(&state);
                observed_pos_during_sync = guard.current_pos;
                observed_rearm_during_sync = guard.rearm_pos;
                drop(guard);
                cursor.sync_with(None, &mut ops)
            },
        )
        .unwrap();

        assert!(rx.blocking_recv().unwrap());
        assert_eq!(observed_pos_during_sync, Some(Position::Left));
        assert_eq!(observed_rearm_during_sync, None);
        assert!(context.cursor_hidden());
        assert!(ops.warps.is_empty());

        // Even when cursor is already hidden and disassociated, entering via a
        // barrier crossing must still warp the cursor to the enter position.
        let enter_pos = CGPoint::new(1.0, 420.0);
        cursor.sync_with(Some(enter_pos), &mut ops).unwrap();
        assert_eq!(ops.warps.len(), 1);
        assert_eq!((ops.warps[0].x, ops.warps[0].y), (enter_pos.x, enter_pos.y));
    }

    #[test]
    fn display_reconfigured_discards_stale_bounds_on_concurrent_reconfiguration() {
        let context = CaptureContext::default();
        let state = Mutex::new(test_state(context.clone()));
        let cursor = CursorController::new(context);
        let queue = EventQueue::new();
        let initial_bounds = Bounds {
            xmin: 0.0,
            xmax: 1920.0,
            ymin: 0.0,
            ymax: 1080.0,
        };
        let stale_bounds = || {
            Ok((
                Bounds {
                    xmin: -800.0,
                    xmax: 800.0,
                    ymin: 0.0,
                    ymax: 600.0,
                },
                vec![(2, (-800.0, 0.0, 1600.0, 600.0))],
            ))
        };

        // 1. Reconfiguration already in progress skips fetch_bounds altogether.
        lock_state(&state)
            .display_changing
            .store(true, Ordering::Release);
        handle_producer_event_with(
            &state,
            &cursor,
            ProducerEvent::DisplayReconfigured,
            &queue,
            || unreachable!("fetch_bounds must be skipped while display_changing is true"),
            || unreachable!(),
        )
        .unwrap();
        assert_eq!(lock_state(&state).bounds, initial_bounds);
        lock_state(&state)
            .display_changing
            .store(false, Ordering::Release);

        // 2. Reconfiguration starts while fetch_bounds is in flight -> discard stale snapshot.
        let changing = lock_state(&state).display_changing.clone();
        let generation = lock_state(&state).display_generation.clone();
        handle_producer_event_with(
            &state,
            &cursor,
            ProducerEvent::DisplayReconfigured,
            &queue,
            || {
                changing.store(true, Ordering::Release);
                generation.fetch_add(1, Ordering::AcqRel);
                stale_bounds()
            },
            || unreachable!(),
        )
        .unwrap();
        assert_eq!(lock_state(&state).bounds, initial_bounds);
        changing.store(false, Ordering::Release);

        // 3. A newer reconfiguration begins and finishes while fetch_bounds is in flight
        //    (changing returns to false, generation advances) -> discard stale snapshot.
        handle_producer_event_with(
            &state,
            &cursor,
            ProducerEvent::DisplayReconfigured,
            &queue,
            || {
                generation.fetch_add(2, Ordering::AcqRel);
                stale_bounds()
            },
            || unreachable!(),
        )
        .unwrap();
        assert_eq!(lock_state(&state).bounds, initial_bounds);
    }

    #[test]
    fn terminate_stops_run_loop_before_closing_queue_and_avoids_overflow_errors() {
        let context = CaptureContext::default();
        let source = context.source(Position::Left, 1);
        let queue = EventQueue::new();
        assert_eq!(queue.push(source, button_event(1)), PushOutcome::Queued);

        let order = std::cell::RefCell::new(Vec::new());
        let result = futures::executor::block_on(terminate_with(
            &queue,
            Ok(()),
            || {
                order.borrow_mut().push("stop_run_loop");
                // Queue must still be open when run_loop.stop() is invoked.
                assert_eq!(queue.push(source, button_event(0)), PushOutcome::Queued);
            },
            async {
                // Queue is already closed before awaiting the producer task,
                // so in-flight pushes see Closed (not Overflow) and consumers unblock.
                order.borrow_mut().push("wait_task");
                let (drop_event, overflowed) = push_callback_events(
                    &queue,
                    false,
                    Some(Position::Left),
                    Some(source),
                    None,
                    &[motion_event(5.0)],
                );
                assert!(!drop_event);
                assert!(!overflowed);
            },
        ));
        assert!(result.is_ok());
        assert_eq!(order.into_inner(), vec!["stop_run_loop", "wait_task"]);

        // Consumer drains queued events cleanly and then observes None (no overflow error).
        let mut cx = noop_context();
        assert!(matches!(
            poll_event_queue(&queue, &mut cx),
            Poll::Ready(Some(Ok((
                _,
                CaptureEvent::Input(Event::Pointer(PointerEvent::Button { state: 1, .. }))
            ))))
        ));
        assert!(matches!(
            poll_event_queue(&queue, &mut cx),
            Poll::Ready(Some(Ok((
                _,
                CaptureEvent::Input(Event::Pointer(PointerEvent::Button { state: 0, .. }))
            ))))
        ));
        assert!(matches!(
            poll_event_queue(&queue, &mut cx),
            Poll::Ready(None)
        ));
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
