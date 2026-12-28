use super::{Emulation, EmulationHandle, error::EmulationError};
use bitflags::bitflags;
use core_graphics::base::{CGError, CGFloat, kCGErrorSuccess};
use core_graphics::display::{CGDirectDisplayID, CGDisplay, CGDisplayBounds, CGPoint};
use core_graphics::event::{
    CGEvent, CGEventFlags, CGEventTapLocation, CGEventType, CGKeyCode, CGMouseButton, EventField,
    ScrollEventUnit,
};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use input_event::{
    BTN_BACK, BTN_FORWARD, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, Event, KeyboardEvent,
    LAN_MOUSE_EVENT_SOURCE_USER_DATA, PointerEvent, scancode,
};
use keycode::{KeyMap, KeyMapping};
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::io;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::{
    sync::{Notify, mpsc},
    task::JoinHandle,
};

use super::error::MacOSEmulationCreationError;

const DEFAULT_REPEAT_DELAY: Duration = Duration::from_millis(500);
const DEFAULT_REPEAT_INTERVAL: Duration = Duration::from_millis(32);
const DOUBLE_CLICK_INTERVAL: Duration = Duration::from_millis(500);
const PERMISSION_CHECK_INTERVAL: Duration = Duration::from_secs(1);
const POINTER_LOCATION_BURST_WINDOW: Duration = Duration::from_millis(50);

type DisplayBounds = (CGFloat, CGFloat, CGFloat, CGFloat);

fn request_repeat_stop(notify: &Notify) {
    notify.notify_one();
}

struct DisplayBoundsCache {
    displays: Vec<(CGDirectDisplayID, DisplayBounds)>,
    dirty: Arc<AtomicBool>,
}

impl DisplayBoundsCache {
    fn new(displays: Vec<(CGDirectDisplayID, DisplayBounds)>, dirty: Arc<AtomicBool>) -> Self {
        Self { displays, dirty }
    }

    fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::Release);
    }

    fn displays(&self) -> &[(CGDirectDisplayID, DisplayBounds)] {
        &self.displays
    }

    /// Refreshes cached display bounds when marked dirty (or still empty).
    /// Returns `true` if a refresh was triggered due to display reconfiguration.
    fn refresh_if_dirty<F>(&mut self, fetch_displays: F) -> bool
    where
        F: FnOnce() -> Option<Vec<(CGDirectDisplayID, DisplayBounds)>>,
    {
        let was_dirty = self.dirty.swap(false, Ordering::AcqRel);
        if !was_dirty && !self.displays.is_empty() {
            return false;
        }
        match fetch_displays() {
            Some(displays) if !displays.is_empty() => {
                self.displays = displays;
            }
            _ => {
                // Retry on the next motion event while retaining any prior bounds.
                self.dirty.store(true, Ordering::Release);
            }
        }
        was_dirty
    }
}

#[derive(Clone, Debug)]
struct PermissionCheckCache {
    last_verified: Rc<Cell<Option<Instant>>>,
}

impl PermissionCheckCache {
    fn new(verified_at: Option<Instant>) -> Self {
        Self {
            last_verified: Rc::new(Cell::new(verified_at)),
        }
    }

    fn ensure_permitted_at<F>(&self, now: Instant, check: F) -> Result<(), EmulationError>
    where
        F: FnOnce() -> bool,
    {
        if self
            .last_verified
            .get()
            .is_some_and(|last| now.saturating_duration_since(last) < PERMISSION_CHECK_INTERVAL)
        {
            return Ok(());
        }

        if check() {
            self.last_verified.set(Some(now));
            Ok(())
        } else {
            self.last_verified.set(None);
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "macOS input control permission was revoked",
            )
            .into())
        }
    }

    fn ensure_permitted(&self) -> Result<(), EmulationError> {
        self.ensure_permitted_at(Instant::now(), request_input_control_permission)
    }
}

fn resolve_pointer_location<F>(
    last_pointer_location: &mut Option<(CGPoint, Instant)>,
    now: Instant,
    force_resync: bool,
    query_location: F,
) -> Option<CGPoint>
where
    F: FnOnce() -> Option<CGPoint>,
{
    if !force_resync {
        if let Some((location, updated_at)) = *last_pointer_location {
            if now.saturating_duration_since(updated_at) <= POINTER_LOCATION_BURST_WINDOW {
                return Some(location);
            }
        }
    }
    let location = query_location()?;
    *last_pointer_location = Some((location, now));
    Some(location)
}

extern "C" fn display_reconfiguration_callback(_display: u32, _flags: u32, user_info: *mut c_void) {
    if user_info.is_null() {
        return;
    }
    // SAFETY: MacOSEmulation retains this Arc refcount until
    // CGDisplayRemoveReconfigurationCallback succeeds in Drop.
    let dirty = unsafe { &*(user_info as *const AtomicBool) };
    dirty.store(true, Ordering::Release);
}

pub(crate) struct MacOSEmulation {
    /// global event source for all events
    event_source: CGEventSource,
    /// task handle for key repeats
    repeat_task: Option<(EmulationHandle, u16, JoinHandle<()>)>,
    /// current state of the mouse buttons (tracked by evdev button code)
    pressed_buttons: HashMap<EmulationHandle, HashSet<u32>>,
    /// button previously pressed (evdev button code)
    previous_button: Option<u32>,
    /// timestamp of previous click (button down)
    previous_button_click: Option<Instant>,
    /// click state, i.e. number of clicks in quick succession
    button_click_state: i64,
    /// current modifier state
    modifier_state: Rc<Cell<XMods>>,
    modifiers_by_handle: HashMap<EmulationHandle, XMods>,
    error_tx: mpsc::UnboundedSender<EmulationError>,
    error_rx: mpsc::UnboundedReceiver<EmulationError>,
    /// notify to cancel key repeats
    notify_repeat_task: Arc<Notify>,
    /// Stable vendor:model:serial identity for the shared display.
    display_selector: Option<MacDisplaySelector>,
    /// Cached active display rectangles invalidated by Quartz reconfiguration callbacks.
    display_bounds_cache: DisplayBoundsCache,
    /// Context pointer passed to `CGDisplayRegisterReconfigurationCallback`.
    display_reconfig_user_info: Option<*mut c_void>,
    /// Throttled TCC post-event permission check shared with key-repeat tasks.
    permission_cache: PermissionCheckCache,
    /// Last known cursor location and timestamp for contiguous motion bursts.
    last_pointer_location: Option<(CGPoint, Instant)>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct MacDisplaySelector {
    vendor: u32,
    model: u32,
    serial: u32,
}

impl MacDisplaySelector {
    fn parse(value: &str) -> Result<Self, MacOSEmulationCreationError> {
        let parts = value.split(':').collect::<Vec<_>>();
        if parts.len() != 3 {
            return Err(MacOSEmulationCreationError::InvalidDisplaySelector(
                format!("{value:?}; expected decimal vendor:model:serial"),
            ));
        }
        let parse_part = |part: &str, name: &str| {
            part.parse::<u32>().map_err(|_| {
                MacOSEmulationCreationError::InvalidDisplaySelector(format!(
                    "{value:?}; {name} must be a decimal u32"
                ))
            })
        };
        Ok(Self {
            vendor: parse_part(parts[0], "vendor")?,
            model: parse_part(parts[1], "model")?,
            serial: parse_part(parts[2], "serial")?,
        })
    }

    fn for_display(display: CGDirectDisplayID) -> Self {
        let display = CGDisplay::new(display);
        Self {
            vendor: display.vendor_number(),
            model: display.model_number(),
            serial: display.serial_number(),
        }
    }
}

/// Maps an evdev button code to the CGEventType used for drag events.
fn drag_event_type(button: u32) -> CGEventType {
    match button {
        BTN_LEFT => CGEventType::LeftMouseDragged,
        BTN_RIGHT => CGEventType::RightMouseDragged,
        // middle, back, forward, and any other button all use OtherMouseDragged
        _ => CGEventType::OtherMouseDragged,
    }
}

unsafe impl Send for MacOSEmulation {}

impl MacOSEmulation {
    pub(crate) fn new(display_selector: Option<&str>) -> Result<Self, MacOSEmulationCreationError> {
        request_macos_emulation_permissions()?;
        let permission_verified_at = Instant::now();

        let display_selector = display_selector
            .map(MacDisplaySelector::parse)
            .transpose()?;

        let event_source = CGEventSource::new(CGEventSourceStateID::CombinedSessionState)
            .map_err(|_| MacOSEmulationCreationError::EventSourceCreation)?;
        let (error_tx, error_rx) = mpsc::unbounded_channel();

        let display_bounds_dirty = Arc::new(AtomicBool::new(false));
        let user_info = Arc::into_raw(Arc::clone(&display_bounds_dirty)) as *mut c_void;
        let registered = unsafe {
            CGDisplayRegisterReconfigurationCallback(display_reconfiguration_callback, user_info)
        };
        let display_reconfig_user_info = if registered == kCGErrorSuccess {
            Some(user_info)
        } else {
            // No registration owns this pointer when registration fails.
            unsafe {
                drop(Arc::from_raw(user_info as *const AtomicBool));
            }
            tracing::warn!(
                error = registered,
                "Could not register display reconfiguration callback; display bounds cache will refresh on demand"
            );
            display_bounds_dirty.store(true, Ordering::Release);
            None
        };

        // Populate the initial snapshot after registering the callback so no
        // reconfiguration between snapshot and subscription can be missed.
        let initial_displays = match fetch_active_display_bounds() {
            Some(displays) if !displays.is_empty() => displays,
            _ => {
                display_bounds_dirty.store(true, Ordering::Release);
                Vec::new()
            }
        };

        Ok(Self {
            event_source,
            pressed_buttons: HashMap::new(),
            previous_button: None,
            previous_button_click: None,
            button_click_state: 0,
            repeat_task: None,
            notify_repeat_task: Arc::new(Notify::new()),
            modifier_state: Rc::new(Cell::new(XMods::empty())),
            modifiers_by_handle: HashMap::new(),
            error_tx,
            error_rx,
            display_selector,
            display_bounds_cache: DisplayBoundsCache::new(initial_displays, display_bounds_dirty),
            display_reconfig_user_info,
            permission_cache: PermissionCheckCache::new(Some(permission_verified_at)),
            last_pointer_location: None,
        })
    }

    fn get_mouse_location(&self) -> Option<CGPoint> {
        let event: CGEvent = CGEvent::new(self.event_source.clone()).ok()?;
        Some(event.location())
    }

    fn refresh_display_bounds_if_dirty(&mut self) -> bool {
        if self.display_reconfig_user_info.is_none() {
            self.display_bounds_cache.mark_dirty();
        }
        self.display_bounds_cache
            .refresh_if_dirty(fetch_active_display_bounds)
    }

    async fn spawn_repeat_task(
        &mut self,
        handle: EmulationHandle,
        key: u16,
    ) -> Result<(), EmulationError> {
        // there can only be one repeating key and it's
        // always the last to be pressed
        self.cancel_repeat_task().await?;
        // initial key event
        key_event(
            self.event_source.clone(),
            key,
            1,
            self.modifier_state.get(),
            &self.permission_cache,
        )?;
        // repeat task
        let event_source = self.event_source.clone();
        // A finished task may leave a cancellation permit behind. Each repeat
        // owns its notification, so that permit cannot cancel the next key.
        let notify = Arc::new(Notify::new());
        self.notify_repeat_task = notify.clone();
        let modifiers = self.modifier_state.clone();
        let permission_cache = self.permission_cache.clone();
        let error_tx = self.error_tx.clone();
        let repeat_task = tokio::task::spawn_local(async move {
            let stop = tokio::select! {
                _ = tokio::time::sleep(DEFAULT_REPEAT_DELAY) => false,
                _ = notify.notified() => true,
            };
            if !stop {
                loop {
                    if let Err(error) = key_event(
                        event_source.clone(),
                        key,
                        1,
                        modifiers.get(),
                        &permission_cache,
                    ) {
                        let _ = error_tx.send(error);
                        break;
                    }
                    tokio::select! {
                        _ = tokio::time::sleep(DEFAULT_REPEAT_INTERVAL) => {},
                        _ = notify.notified() => break,
                    }
                }
            }
            // Stopping repetition is separate from releasing a held key.
            // The normal key-up or cleanup path submits the exact key-up.
        });
        self.repeat_task = Some((handle, key, repeat_task));
        Ok(())
    }

    async fn cancel_repeat_task(&mut self) -> Result<(), EmulationError> {
        if let Some((_, _, task)) = self.repeat_task.take() {
            // There is exactly one repeat task. `notify_one` stores a permit
            // when key-up wins the race before that task first polls, whereas
            // `notify_waiters` would lose the cancellation and wait forever.
            request_repeat_stop(&self.notify_repeat_task);
            task.await
                .map_err(|error| io::Error::other(format!("repeat task failed: {error}")))?;
        }
        Ok(())
    }

    fn refresh_modifiers(&self) {
        self.modifier_state.set(
            self.modifiers_by_handle
                .values()
                .copied()
                .fold(XMods::empty(), |combined, modifiers| combined | modifiers),
        );
    }
}

impl Drop for MacOSEmulation {
    fn drop(&mut self) {
        if let Some((_, _, task)) = self.repeat_task.take() {
            task.abort();
        }
        if let Some(user_info) = self.display_reconfig_user_info.take() {
            let removed = unsafe {
                CGDisplayRemoveReconfigurationCallback(display_reconfiguration_callback, user_info)
            };
            if removed == kCGErrorSuccess {
                // SAFETY: Quartz no longer holds this pointer; reclaim the Arc refcount.
                unsafe {
                    drop(Arc::from_raw(user_info as *const AtomicBool));
                }
            } else {
                // Quartz may still invoke the callback; retain the Arc to avoid UAF.
                tracing::error!(
                    error = removed,
                    "Could not unregister display reconfiguration callback; retaining its context"
                );
            }
        }
    }
}

fn post_event(
    event: &CGEvent,
    permission_cache: &PermissionCheckCache,
) -> Result<(), EmulationError> {
    permission_cache.ensure_permitted()?;
    event.set_integer_value_field(
        EventField::EVENT_SOURCE_USER_DATA,
        LAN_MOUSE_EVENT_SOURCE_USER_DATA,
    );
    event.post(CGEventTapLocation::HID);
    Ok(())
}

fn scroll_event(source: CGEventSource, units: u32, axis: u8, value: i32) -> Result<CGEvent, ()> {
    // The wire follows Wayland: positive means down/right. Quartz uses up/left.
    let value = value.saturating_neg();
    let (count, vertical, horizontal) = match axis {
        0 => (1, value, 0),
        1 => (2, 0, value),
        _ => return Err(()),
    };
    CGEvent::new_scroll_event(source, units, count, vertical, horizontal, 0)
}

fn resolve_display(selector: Option<MacDisplaySelector>) -> Result<CGDirectDisplayID, io::Error> {
    let active = CGDisplay::active_displays()
        .map_err(|error| io::Error::other(format!("could not list active displays: {error}")))?;
    let matching = active
        .into_iter()
        .filter(|display| {
            selector.is_none_or(|selector| MacDisplaySelector::for_display(*display) == selector)
        })
        .collect::<Vec<_>>();
    match matching.as_slice() {
        [display] => Ok(*display),
        [] => Err(io::Error::other(match selector {
            Some(selector) => format!("configured macOS display {selector:?} is not active"),
            None => "no active macOS display is available".to_owned(),
        })),
        _ => Err(io::Error::other(match selector {
            Some(selector) => format!("configured macOS display {selector:?} is ambiguous"),
            None => "multiple macOS displays are active; emulation_display is required".to_owned(),
        })),
    }
}

fn request_macos_emulation_permissions() -> Result<(), MacOSEmulationCreationError> {
    // Request both permissions up front so the user sees both TCC prompts
    // on the first launch. See the matching comment in input-capture/src/
    // macos.rs::request_macos_capture_permissions for the rationale.
    let accessibility = request_accessibility_permission();
    let input_control = request_input_control_permission();

    if !accessibility {
        return Err(MacOSEmulationCreationError::AccessibilityPermission);
    }
    if !input_control {
        return Err(MacOSEmulationCreationError::InputControlPermission);
    }
    Ok(())
}

fn request_accessibility_permission() -> bool {
    // Silent check. The GUI owns the one-time user-visible prompt at
    // startup (see lan_mouse_gtk::macos_privacy).
    unsafe { AXIsProcessTrusted() }
}

fn request_input_control_permission() -> bool {
    unsafe { CGPreflightPostEventAccess() }
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGPreflightPostEventAccess() -> bool;
    fn CGDisplayRegisterReconfigurationCallback(
        callback: extern "C" fn(u32, u32, *mut c_void),
        user_info: *mut c_void,
    ) -> CGError;
    fn CGDisplayRemoveReconfigurationCallback(
        callback: extern "C" fn(u32, u32, *mut c_void),
        user_info: *mut c_void,
    ) -> CGError;
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> bool;
}

/// Mac virtual key codes for the four arrow keys.
const MAC_KEY_LEFT: u16 = 0x7B;
const MAC_KEY_RIGHT: u16 = 0x7C;
const MAC_KEY_DOWN: u16 = 0x7D;
const MAC_KEY_UP: u16 = 0x7E;

fn is_arrow_key(key: u16) -> bool {
    matches!(
        key,
        MAC_KEY_LEFT | MAC_KEY_RIGHT | MAC_KEY_DOWN | MAC_KEY_UP
    )
}

fn key_event(
    event_source: CGEventSource,
    key: u16,
    state: u8,
    modifiers: XMods,
    permission_cache: &PermissionCheckCache,
) -> Result<(), EmulationError> {
    let event = CGEvent::new_keyboard_event(event_source, key, state != 0)
        .map_err(|_| io::Error::other("unable to create key event"))?;
    let mut flags = to_cgevent_flags(modifiers);
    // Hardware-generated arrow keys on macOS carry NumericPad + SecondaryFn.
    // CGEventTap-based hotkey matchers (e.g. tiling window managers) check
    // these flags to recognize navigation keys; without them synthesized
    // arrow chords fall through to the focused app.
    if is_arrow_key(key) {
        flags |= CGEventFlags::CGEventFlagNumericPad | CGEventFlags::CGEventFlagSecondaryFn;
    }
    event.set_flags(flags);
    post_event(&event, permission_cache)?;
    log::trace!("key event: {key} {state}");
    Ok(())
}

fn modifier_event(
    event_source: CGEventSource,
    depressed: XMods,
    permission_cache: &PermissionCheckCache,
) -> Result<(), EmulationError> {
    let event = CGEvent::new(event_source)
        .map_err(|_| io::Error::other("could not create modifier event"))?;
    let flags = to_cgevent_flags(depressed);
    event.set_type(CGEventType::FlagsChanged);
    event.set_flags(flags);
    post_event(&event, permission_cache)?;
    log::trace!("modifiers updated: {depressed:?}");
    Ok(())
}

fn fetch_active_display_bounds() -> Option<Vec<(CGDirectDisplayID, DisplayBounds)>> {
    let active = match CGDisplay::active_displays() {
        Ok(displays) => displays,
        Err(error) => {
            log::warn!("could not list active displays: {error}");
            return None;
        }
    };
    Some(
        active
            .into_iter()
            .map(|display| (display, get_display_bounds(display)))
            .collect(),
    )
}

fn find_display_at_point(
    displays: &[(CGDirectDisplayID, DisplayBounds)],
    x: CGFloat,
    y: CGFloat,
) -> Option<(CGDirectDisplayID, DisplayBounds)> {
    displays
        .iter()
        .copied()
        .find(|&(_, (min_x, min_y, max_x, max_y))| {
            x >= min_x && x < max_x && y >= min_y && y < max_y
        })
}

fn get_display_bounds(display: CGDirectDisplayID) -> DisplayBounds {
    unsafe {
        let bounds = CGDisplayBounds(display);
        let min_x = bounds.origin.x;
        let max_x = bounds.origin.x + bounds.size.width;
        let min_y = bounds.origin.y;
        let max_y = bounds.origin.y + bounds.size.height;
        (min_x as f64, min_y as f64, max_x as f64, max_y as f64)
    }
}

fn display_center(bounds: DisplayBounds) -> CGPoint {
    let (min_x, min_y, max_x, max_y) = bounds;
    CGPoint::new(min_x + (max_x - min_x) / 2.0, min_y + (max_y - min_y) / 2.0)
}

fn clamp_to_screen_space(
    displays: &[(CGDirectDisplayID, DisplayBounds)],
    current_x: CGFloat,
    current_y: CGFloat,
    dx: CGFloat,
    dy: CGFloat,
) -> (CGFloat, CGFloat) {
    // Check which display the mouse is currently on
    // Determine what the location of the mouse would be after applying the move
    // Get the display at the new location
    // If the point is not on a display
    //   Clamp the mouse to the current display
    // Else If the point is on a display
    //   Clamp the mouse to the new display
    let (_, current_bounds) = match find_display_at_point(displays, current_x, current_y) {
        Some(display) => display,
        None => {
            log::warn!("could not get current display!");
            return (current_x, current_y);
        }
    };

    let new_x = current_x + dx;
    let new_y = current_y + dy;

    let (min_x, min_y, max_x, max_y) = find_display_at_point(displays, new_x, new_y)
        .map(|(_, bounds)| bounds)
        .unwrap_or(current_bounds);

    (
        new_x.clamp(min_x, (max_x - 1.).max(min_x)),
        new_y.clamp(min_y, (max_y - 1.).max(min_y)),
    )
}

impl Emulation for MacOSEmulation {
    async fn consume(
        &mut self,
        event: Event,
        handle: EmulationHandle,
    ) -> Result<(), EmulationError> {
        log::trace!("{event:?}");
        match event {
            Event::Pointer(pointer_event) => {
                match pointer_event {
                    PointerEvent::Motion { time: _, dx, dy } => {
                        let reconfigured = self.refresh_display_bounds_if_dirty();
                        let now = Instant::now();
                        let event_source = self.event_source.clone();
                        let mut mouse_location = match resolve_pointer_location(
                            &mut self.last_pointer_location,
                            now,
                            reconfigured,
                            || {
                                let event: CGEvent = CGEvent::new(event_source).ok()?;
                                Some(event.location())
                            },
                        ) {
                            Some(l) => l,
                            None => {
                                return Err(io::Error::other("could not get mouse location").into());
                            }
                        };

                        let (new_mouse_x, new_mouse_y) = clamp_to_screen_space(
                            self.display_bounds_cache.displays(),
                            mouse_location.x,
                            mouse_location.y,
                            dx,
                            dy,
                        );

                        mouse_location.x = new_mouse_x;
                        mouse_location.y = new_mouse_y;

                        // If any button is held, emit a drag event for it;
                        // otherwise emit a normal mouse-moved event.
                        let event_type = self
                            .pressed_buttons
                            .values()
                            .flatten()
                            .next()
                            .map(|&btn| drag_event_type(btn))
                            .unwrap_or(CGEventType::MouseMoved);
                        let event = match CGEvent::new_mouse_event(
                            self.event_source.clone(),
                            event_type,
                            mouse_location,
                            CGMouseButton::Left,
                        ) {
                            Ok(e) => e,
                            Err(_) => {
                                return Err(io::Error::other("mouse event creation failed").into());
                            }
                        };
                        event.set_integer_value_field(EventField::MOUSE_EVENT_DELTA_X, dx as i64);
                        event.set_integer_value_field(EventField::MOUSE_EVENT_DELTA_Y, dy as i64);
                        post_event(&event, &self.permission_cache)?;
                        self.last_pointer_location = Some((mouse_location, now));
                    }
                    PointerEvent::Button {
                        time: _,
                        button,
                        state,
                    } => {
                        // button number for OtherMouse events (3 = back, 4 = forward, etc.)
                        let cg_button_number: Option<i64> = match button {
                            BTN_BACK => Some(3),
                            BTN_FORWARD => Some(4),
                            _ => None,
                        };
                        let (event_type, mouse_button) = match (button, state) {
                            (BTN_LEFT, 1) => (CGEventType::LeftMouseDown, CGMouseButton::Left),
                            (BTN_LEFT, 0) => (CGEventType::LeftMouseUp, CGMouseButton::Left),
                            (BTN_RIGHT, 1) => (CGEventType::RightMouseDown, CGMouseButton::Right),
                            (BTN_RIGHT, 0) => (CGEventType::RightMouseUp, CGMouseButton::Right),
                            (BTN_MIDDLE, 1) => (CGEventType::OtherMouseDown, CGMouseButton::Center),
                            (BTN_MIDDLE, 0) => (CGEventType::OtherMouseUp, CGMouseButton::Center),
                            (BTN_BACK, 1) | (BTN_FORWARD, 1) => {
                                (CGEventType::OtherMouseDown, CGMouseButton::Center)
                            }
                            (BTN_BACK, 0) | (BTN_FORWARD, 0) => {
                                (CGEventType::OtherMouseUp, CGMouseButton::Center)
                            }
                            _ => {
                                return Err(io::Error::new(
                                    io::ErrorKind::InvalidInput,
                                    format!("invalid button event: {button},{state}"),
                                )
                                .into());
                            }
                        };
                        // store button state using the evdev button code so
                        // back, forward, and middle are tracked independently
                        // update double-click tracking using the evdev button
                        // code so that back/forward don't alias with middle
                        if state == 1 {
                            if self.previous_button == Some(button)
                                && self
                                    .previous_button_click
                                    .is_some_and(|i| i.elapsed() < DOUBLE_CLICK_INTERVAL)
                            {
                                self.button_click_state += 1;
                            } else {
                                self.button_click_state = 1;
                            }
                            self.previous_button = Some(button);
                            self.previous_button_click = Some(Instant::now());
                        }

                        log::debug!("click_state: {}", self.button_click_state);
                        let location = self.get_mouse_location().ok_or_else(|| {
                            io::Error::other("could not get mouse location for button event")
                        })?;
                        self.last_pointer_location = Some((location, Instant::now()));
                        let event = match CGEvent::new_mouse_event(
                            self.event_source.clone(),
                            event_type,
                            location,
                            mouse_button,
                        ) {
                            Ok(e) => e,
                            Err(()) => {
                                return Err(io::Error::other("mouse event creation failed").into());
                            }
                        };
                        event.set_integer_value_field(
                            EventField::MOUSE_EVENT_CLICK_STATE,
                            self.button_click_state,
                        );
                        // Set the button number for extra buttons (back=3, forward=4)
                        if let Some(btn_num) = cg_button_number {
                            event.set_integer_value_field(
                                EventField::MOUSE_EVENT_BUTTON_NUMBER,
                                btn_num,
                            );
                        }
                        post_event(&event, &self.permission_cache)?;
                        let buttons = self.pressed_buttons.entry(handle).or_default();
                        if state == 1 {
                            buttons.insert(button);
                        } else {
                            buttons.remove(&button);
                        }
                    }
                    PointerEvent::Axis {
                        time: _,
                        axis,
                        value,
                    } => {
                        let value = value as i32;
                        let event = match scroll_event(
                            self.event_source.clone(),
                            ScrollEventUnit::PIXEL,
                            axis,
                            value,
                        ) {
                            Ok(e) => e,
                            Err(()) => {
                                return Err(io::Error::other("scroll event creation failed").into());
                            }
                        };
                        post_event(&event, &self.permission_cache)?;
                    }
                    PointerEvent::AxisDiscrete120 { axis, value } => {
                        const LINES_PER_STEP: i32 = 3;
                        let event = match scroll_event(
                            self.event_source.clone(),
                            ScrollEventUnit::LINE,
                            axis,
                            value / (120 / LINES_PER_STEP),
                        ) {
                            Ok(e) => e,
                            Err(()) => {
                                return Err(io::Error::other("scroll event creation failed").into());
                            }
                        };
                        post_event(&event, &self.permission_cache)?;
                    }
                }

                // reset button click state in case it's not a button event
                if !matches!(pointer_event, PointerEvent::Button { .. }) {
                    self.button_click_state = 0;
                }
            }
            Event::Keyboard(keyboard_event) => match keyboard_event {
                KeyboardEvent::Key {
                    time: _,
                    key,
                    state,
                } => {
                    let code = match KeyMap::from_key_mapping(KeyMapping::Evdev(key as u16)) {
                        Ok(k) => k.mac as CGKeyCode,
                        Err(_) => {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidInput,
                                format!("unable to map key event: {key}"),
                            )
                            .into());
                        }
                    };
                    let modifiers = Cell::new(*self.modifiers_by_handle.entry(handle).or_default());
                    let is_modifier = update_modifiers(&modifiers, key, state);
                    self.modifiers_by_handle.insert(handle, modifiers.get());
                    self.refresh_modifiers();
                    if is_modifier {
                        modifier_event(
                            self.event_source.clone(),
                            self.modifier_state.get(),
                            &self.permission_cache,
                        )?;
                    }
                    match state {
                        // pressed
                        1 => self.spawn_repeat_task(handle, code).await?,
                        _ => {
                            if self
                                .repeat_task
                                .as_ref()
                                .is_some_and(|(owner, key, _)| *owner == handle && *key == code)
                            {
                                self.cancel_repeat_task().await?;
                            }
                            key_event(
                                self.event_source.clone(),
                                code,
                                0,
                                self.modifier_state.get(),
                                &self.permission_cache,
                            )?;
                        }
                    }
                }
                KeyboardEvent::Modifiers {
                    depressed,
                    latched,
                    locked,
                    group,
                } => {
                    let modifiers = Cell::new(XMods::empty());
                    set_modifiers(&modifiers, depressed, latched, locked, group);
                    self.modifiers_by_handle.insert(handle, modifiers.get());
                    self.refresh_modifiers();
                    modifier_event(
                        self.event_source.clone(),
                        self.modifier_state.get(),
                        &self.permission_cache,
                    )?;
                }
            },
        }
        // FIXME
        Ok(())
    }

    fn center_pointer(&mut self, _handle: EmulationHandle) -> Result<(), EmulationError> {
        let display = resolve_display(self.display_selector)?;
        let center = display_center(get_display_bounds(display));
        let center = CGPoint::new(center.x.floor(), center.y.floor());
        if !center.x.is_finite() || !center.y.is_finite() {
            return Err(io::Error::other("invalid display geometry for pointer centering").into());
        }
        self.last_pointer_location = None;
        // Quartz moves the cursor synchronously without posting a motion event.
        // There is no queued centering effect left behind when Enter is cancelled.
        CGDisplay::warp_mouse_cursor_position(center)
            .map_err(|error| io::Error::other(format!("could not center pointer: {error}")))?;
        let observed = self
            .get_mouse_location()
            .ok_or_else(|| io::Error::other("could not verify pointer centering"))?;
        if observed.x != center.x
            || observed.y != center.y
            || resolve_display(self.display_selector)? != display
        {
            return Err(io::Error::other("pointer or display changed while centering").into());
        }
        self.last_pointer_location = Some((observed, Instant::now()));
        Ok(())
    }

    async fn create(&mut self, _handle: EmulationHandle) {}

    async fn destroy(&mut self, handle: EmulationHandle) {
        if self
            .repeat_task
            .as_ref()
            .is_some_and(|(owner, _, _)| *owner == handle)
        {
            if let Err(error) = self.cancel_repeat_task().await {
                tracing::warn!(%error, "Could not join key repeat task");
            }
        }
        self.modifiers_by_handle.remove(&handle);
        self.pressed_buttons.remove(&handle);
        self.refresh_modifiers();
    }

    async fn terminate(&mut self) {
        if let Err(error) = self.cancel_repeat_task().await {
            tracing::warn!(%error, "Could not join key repeat task");
        }
    }

    fn poll_error(&mut self, cx: &mut Context<'_>) -> Poll<EmulationError> {
        match self.error_rx.poll_recv(cx) {
            Poll::Ready(Some(error)) => Poll::Ready(error),
            Poll::Ready(None) | Poll::Pending => Poll::Pending,
        }
    }
}

fn update_modifiers(modifiers: &Cell<XMods>, key: u32, state: u8) -> bool {
    if let Ok(key) = scancode::Linux::try_from(key) {
        let mask = match key {
            scancode::Linux::KeyLeftShift | scancode::Linux::KeyRightShift => XMods::ShiftMask,
            scancode::Linux::KeyCapsLock => XMods::LockMask,
            scancode::Linux::KeyLeftCtrl | scancode::Linux::KeyRightCtrl => XMods::ControlMask,
            scancode::Linux::KeyLeftAlt | scancode::Linux::KeyRightalt => XMods::Mod1Mask,
            scancode::Linux::KeyLeftMeta | scancode::Linux::KeyRightmeta => XMods::Mod4Mask,
            _ => XMods::empty(),
        };
        // unchanged
        if mask.is_empty() {
            return false;
        }
        let mut mods = modifiers.get();
        match state {
            1 => mods.insert(mask),
            _ => mods.remove(mask),
        }
        modifiers.set(mods);
        true
    } else {
        false
    }
}

fn set_modifiers(
    active_modifiers: &Cell<XMods>,
    depressed: u32,
    latched: u32,
    locked: u32,
    group: u32,
) {
    let depressed = XMods::from_bits(depressed).unwrap_or_default();
    let _latched = XMods::from_bits(latched).unwrap_or_default();
    let _locked = XMods::from_bits(locked).unwrap_or_default();
    let _group = XMods::from_bits(group).unwrap_or_default();

    // we only care about the depressed modifiers for now
    active_modifiers.replace(depressed);
}

fn to_cgevent_flags(depressed: XMods) -> CGEventFlags {
    let mut flags = CGEventFlags::empty();
    if depressed.contains(XMods::ShiftMask) {
        flags |= CGEventFlags::CGEventFlagShift;
    }
    if depressed.contains(XMods::LockMask) {
        flags |= CGEventFlags::CGEventFlagAlphaShift;
    }
    if depressed.contains(XMods::ControlMask) {
        flags |= CGEventFlags::CGEventFlagControl;
    }
    if depressed.contains(XMods::Mod1Mask) {
        flags |= CGEventFlags::CGEventFlagAlternate;
    }
    if depressed.contains(XMods::Mod4Mask) {
        flags |= CGEventFlags::CGEventFlagCommand;
    }
    flags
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_scroll_events_preserve_wire_direction_on_both_axes() {
        let source = CGEventSource::new(CGEventSourceStateID::Private).unwrap();
        for axis in [0, 1] {
            for value in [-120, -15, 0, 15, 120] {
                for (units, fields) in [
                    (
                        ScrollEventUnit::LINE,
                        [
                            EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_1,
                            EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_2,
                        ],
                    ),
                    (
                        ScrollEventUnit::PIXEL,
                        [
                            EventField::SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS_1,
                            EventField::SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS_2,
                        ],
                    ),
                ] {
                    let event = scroll_event(source.clone(), units, axis, value).unwrap();
                    assert_eq!(
                        event
                            .get_integer_value_field(fields[axis as usize])
                            .signum(),
                        -(value as i64).signum(),
                        "axis={axis}, units={units}, value={value}"
                    );
                    assert_eq!(event.get_integer_value_field(fields[1 - axis as usize]), 0);
                }
            }
        }
        assert!(scroll_event(source, ScrollEventUnit::LINE, 2, 1).is_err());
    }

    #[test]
    fn display_center_handles_negative_desktop_coordinates() {
        let center = display_center((-1920.0, 0.0, 0.0, 1080.0));

        assert_eq!(center.x, -960.0);
        assert_eq!(center.y, 540.0);
    }

    #[test]
    fn parses_stable_display_selector() {
        assert_eq!(
            MacDisplaySelector::parse("7789:33485:0").unwrap(),
            MacDisplaySelector {
                vendor: 7789,
                model: 33485,
                serial: 0,
            }
        );
    }

    #[test]
    fn rejects_incomplete_display_selector() {
        assert!(MacDisplaySelector::parse("7789:33485").is_err());
    }

    #[test]
    fn display_center_preserves_the_shifted_shared_display() {
        let center = display_center((-2208.0, -2160.0, 1630.0, 0.0));
        assert_eq!((center.x, center.y), (-289.0, -1080.0));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn repeat_cancellation_is_durable_before_waiter_first_polls() {
        let notify = Arc::new(Notify::new());
        let waiter = notify.clone();
        let task = tokio::spawn(async move {
            waiter.notified().await;
        });

        request_repeat_stop(&notify);

        tokio::time::timeout(Duration::from_millis(100), task)
            .await
            .expect("repeat cancellation was lost")
            .expect("repeat waiter panicked");
    }

    #[test]
    fn cached_multi_display_clamping_crosses_and_clamps_edges() {
        let displays = vec![
            (1, (0.0, 0.0, 1920.0, 1080.0)),
            (2, (1920.0, 0.0, 3840.0, 1080.0)),
        ];

        // Normal move within primary display.
        assert_eq!(
            clamp_to_screen_space(&displays, 100.0, 200.0, 25.0, -50.0),
            (125.0, 150.0)
        );
        // Crossing from display 1 into display 2.
        assert_eq!(
            clamp_to_screen_space(&displays, 1915.0, 500.0, 20.0, 0.0),
            (1935.0, 500.0)
        );
        // Crossing back from display 2 into display 1.
        assert_eq!(
            clamp_to_screen_space(&displays, 1925.0, 500.0, -30.0, 0.0),
            (1895.0, 500.0)
        );
        // Clamping past outer right/bottom edge of display 2.
        assert_eq!(
            clamp_to_screen_space(&displays, 3830.0, 1070.0, 50.0, 50.0),
            (3839.0, 1079.0)
        );
        // Clamping past outer left/top edge of display 1.
        assert_eq!(
            clamp_to_screen_space(&displays, 10.0, 10.0, -50.0, -50.0),
            (0.0, 0.0)
        );
        // Point not on any display returns unchanged.
        assert_eq!(
            clamp_to_screen_space(&displays, 5000.0, 5000.0, 10.0, 10.0),
            (5000.0, 5000.0)
        );
    }

    #[test]
    fn cached_clamping_handles_negative_desktop_coordinates() {
        let displays = vec![
            (1, (-1920.0, -1080.0, 0.0, 0.0)),
            (2, (0.0, -1080.0, 1920.0, 0.0)),
        ];

        // Stay within negative display and clamp at its outer edges.
        assert_eq!(
            clamp_to_screen_space(&displays, -1910.0, -1070.0, -50.0, -50.0),
            (-1920.0, -1080.0)
        );
        assert_eq!(
            clamp_to_screen_space(&displays, -100.0, -10.0, 0.0, 50.0),
            (-100.0, -1.0)
        );
        // Cross from negative-x display onto positive-x display.
        assert_eq!(
            clamp_to_screen_space(&displays, -5.0, -500.0, 20.0, 0.0),
            (15.0, -500.0)
        );
        // Cross from positive-x display back onto negative-x display.
        assert_eq!(
            clamp_to_screen_space(&displays, 5.0, -500.0, -10.0, 0.0),
            (-5.0, -500.0)
        );
    }

    #[test]
    fn dirty_display_cache_refreshes_only_when_invalidated() {
        let dirty = Arc::new(AtomicBool::new(false));
        let mut cache =
            DisplayBoundsCache::new(vec![(1, (0.0, 0.0, 1920.0, 1080.0))], Arc::clone(&dirty));

        let mut fetch_calls = 0usize;
        assert!(!cache.refresh_if_dirty(|| {
            fetch_calls += 1;
            Some(vec![(1, (0.0, 0.0, 2560.0, 1440.0))])
        }));
        assert_eq!(fetch_calls, 0);
        assert_eq!(cache.displays(), &[(1, (0.0, 0.0, 1920.0, 1080.0))]);

        // Simulate Quartz invoking the reconfiguration callback.
        let user_info = Arc::into_raw(Arc::clone(&dirty)) as *mut c_void;
        display_reconfiguration_callback(1, 0, user_info);
        unsafe {
            drop(Arc::from_raw(user_info as *const AtomicBool));
        }

        // Failed refresh retains prior bounds and leaves cache dirty for retry.
        assert!(cache.refresh_if_dirty(|| {
            fetch_calls += 1;
            None
        }));
        assert_eq!(fetch_calls, 1);
        assert_eq!(cache.displays(), &[(1, (0.0, 0.0, 1920.0, 1080.0))]);

        // Subsequent retry refreshes bounds and clears dirty flag.
        assert!(cache.refresh_if_dirty(|| {
            fetch_calls += 1;
            Some(vec![(1, (0.0, 0.0, 2560.0, 1440.0))])
        }));
        assert_eq!(fetch_calls, 2);
        assert_eq!(cache.displays(), &[(1, (0.0, 0.0, 2560.0, 1440.0))]);

        // Steady-state call does not re-fetch.
        assert!(!cache.refresh_if_dirty(|| {
            fetch_calls += 1;
            Some(vec![])
        }));
        assert_eq!(fetch_calls, 2);
    }

    #[test]
    fn permission_check_cache_throttles_and_detects_revocation() {
        let start = Instant::now();
        let cache = PermissionCheckCache::new(Some(start));
        let shared = cache.clone();
        let mut checks = 0usize;

        // Within 1 second window: skips TCC query.
        cache
            .ensure_permitted_at(start + Duration::from_millis(500), || {
                checks += 1;
                true
            })
            .unwrap();
        assert_eq!(checks, 0);

        // At 1 second: re-queries TCC and updates shared timestamp.
        let t1 = start + PERMISSION_CHECK_INTERVAL;
        shared
            .ensure_permitted_at(t1, || {
                checks += 1;
                true
            })
            .unwrap();
        assert_eq!(checks, 1);

        // Original handle sees updated timestamp from shared clone.
        cache
            .ensure_permitted_at(t1 + Duration::from_millis(250), || {
                checks += 1;
                true
            })
            .unwrap();
        assert_eq!(checks, 1);

        // Revocation detected once the window expires.
        let t2 = t1 + PERMISSION_CHECK_INTERVAL;
        let err = cache
            .ensure_permitted_at(t2, || {
                checks += 1;
                false
            })
            .unwrap_err();
        assert_eq!(checks, 2);
        assert!(matches!(
            err,
            EmulationError::Io(ref io_err) if io_err.kind() == io::ErrorKind::PermissionDenied
        ));

        // After revocation, cache is cleared so the next call checks immediately.
        let err = shared
            .ensure_permitted_at(t2 + Duration::from_millis(10), || {
                checks += 1;
                false
            })
            .unwrap_err();
        assert_eq!(checks, 3);
        assert!(matches!(
            err,
            EmulationError::Io(ref io_err) if io_err.kind() == io::ErrorKind::PermissionDenied
        ));
    }

    #[test]
    fn cursor_location_reuses_burst_and_resyncs_on_idle_or_reconfiguration() {
        let t0 = Instant::now();
        let mut last_location = None;
        let mut queries = 0usize;

        // Initial motion queries Quartz.
        let loc = resolve_pointer_location(&mut last_location, t0, false, || {
            queries += 1;
            Some(CGPoint::new(100.0, 200.0))
        })
        .unwrap();
        assert_eq!((loc.x, loc.y), (100.0, 200.0));
        assert_eq!(queries, 1);

        // Simulate posting a clamped motion update.
        last_location = Some((CGPoint::new(110.0, 205.0), t0));

        // Within 50ms window: reuses cached location without querying Quartz.
        let t1 = t0 + Duration::from_millis(20);
        let loc = resolve_pointer_location(&mut last_location, t1, false, || {
            queries += 1;
            Some(CGPoint::new(999.0, 999.0))
        })
        .unwrap();
        assert_eq!((loc.x, loc.y), (110.0, 205.0));
        assert_eq!(queries, 1);

        // After >50ms idle gap: resyncs from Quartz.
        let t2 = t0 + POINTER_LOCATION_BURST_WINDOW + Duration::from_millis(1);
        let loc = resolve_pointer_location(&mut last_location, t2, false, || {
            queries += 1;
            Some(CGPoint::new(300.0, 400.0))
        })
        .unwrap();
        assert_eq!((loc.x, loc.y), (300.0, 400.0));
        assert_eq!(queries, 2);

        // Display reconfiguration forces immediate resync even within 50ms.
        let t3 = t2 + Duration::from_millis(5);
        let loc = resolve_pointer_location(&mut last_location, t3, true, || {
            queries += 1;
            Some(CGPoint::new(50.0, 60.0))
        })
        .unwrap();
        assert_eq!((loc.x, loc.y), (50.0, 60.0));
        assert_eq!(queries, 3);
    }

    #[test]
    fn steady_state_motion_burst_performs_zero_synchronous_queries() {
        let start = Instant::now();
        let dirty = Arc::new(AtomicBool::new(false));
        let mut display_cache = DisplayBoundsCache::new(
            vec![
                (1, (0.0, 0.0, 1920.0, 1080.0)),
                (2, (1920.0, 0.0, 3840.0, 1080.0)),
            ],
            dirty,
        );
        let permission_cache = PermissionCheckCache::new(Some(start));
        let mut last_location = Some((CGPoint::new(500.0, 500.0), start));

        let mut display_queries = 0usize;
        let mut cursor_queries = 0usize;
        let mut permission_queries = 0usize;

        // 10,000 contiguous motion events spaced 50us apart (500ms total < 1s permission TTL).
        for i in 0..10_000u64 {
            let now = start + Duration::from_micros(i * 50);
            let reconfigured = display_cache.refresh_if_dirty(|| {
                display_queries += 1;
                None
            });
            let loc = resolve_pointer_location(&mut last_location, now, reconfigured, || {
                cursor_queries += 1;
                Some(CGPoint::new(500.0, 500.0))
            })
            .unwrap();
            let (nx, ny) = clamp_to_screen_space(display_cache.displays(), loc.x, loc.y, 1.0, 0.0);
            permission_cache
                .ensure_permitted_at(now, || {
                    permission_queries += 1;
                    true
                })
                .unwrap();
            last_location = Some((CGPoint::new(nx, ny), now));
        }

        assert_eq!(display_queries, 0);
        assert_eq!(cursor_queries, 0);
        assert_eq!(permission_queries, 0);
        assert_eq!(last_location.unwrap().0.x, 3839.0);
        assert_eq!(last_location.unwrap().0.y, 500.0);
    }
}
