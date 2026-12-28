use std::{
    collections::{HashMap, HashSet, VecDeque},
    fmt::Display,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    task::{Poll, ready},
};

use futures::StreamExt;
use futures_core::Stream;

use input_event::{Event, KeyboardEvent, scancode};

pub use error::{CaptureCreationError, CaptureError, InputCaptureError};

pub mod error;

#[cfg(any(windows, target_os = "macos", test))]
mod event_queue;

#[cfg(libei)]
mod libei;

#[cfg(target_os = "macos")]
mod macos;

#[cfg(layer_shell)]
mod layer_shell;

#[cfg(windows)]
mod windows;

#[cfg(x11)]
mod x11;

/// fallback input capture (does not produce events)
mod dummy;

pub type CaptureHandle = u64;

/// Invalidates observations when their native geometry or ownership context changes.
#[derive(Clone, Debug)]
pub struct CaptureContext(Arc<ContextState>);

#[derive(Debug)]
struct ContextState {
    epoch: AtomicU64,
    delivery_epoch: AtomicU64,
    #[cfg(target_os = "macos")]
    cursor_hidden: std::sync::atomic::AtomicBool,
    changed: tokio::sync::Notify,
}

impl Default for CaptureContext {
    fn default() -> Self {
        Self(Arc::new(ContextState {
            epoch: AtomicU64::new(1),
            delivery_epoch: AtomicU64::new(1),
            #[cfg(target_os = "macos")]
            cursor_hidden: std::sync::atomic::AtomicBool::new(false),
            changed: tokio::sync::Notify::new(),
        }))
    }
}

impl CaptureContext {
    #[cfg(target_os = "macos")]
    pub(crate) fn cursor_hidden(&self) -> bool {
        self.0.cursor_hidden.load(Ordering::Acquire)
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn set_cursor_hidden(&self, hidden: bool) {
        self.0.cursor_hidden.store(hidden, Ordering::Release);
    }

    pub fn epoch(&self) -> u64 {
        self.0.epoch.load(Ordering::Acquire)
    }

    pub fn is_current(&self, epoch: u64) -> bool {
        self.epoch() == epoch
    }

    pub fn invalidate(&self) {
        self.0
            .epoch
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |epoch| {
                epoch.checked_add(1)
            })
            .expect("capture context exhausted");
        self.0.changed.notify_one();
    }

    pub async fn changed(&self) {
        self.0.changed.notified().await;
    }

    pub(crate) fn release_delivery(&self) {
        self.0
            .delivery_epoch
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |epoch| {
                epoch.checked_add(1)
            })
            .expect("capture delivery epoch exhausted");
    }

    pub(crate) fn delivery_epoch(&self) -> u64 {
        self.0.delivery_epoch.load(Ordering::Acquire)
    }

    fn source_is_current(&self, source: CaptureSource) -> bool {
        self.is_current(source.context_epoch) && self.delivery_epoch() == source.delivery_epoch
    }

    pub(crate) fn source(&self, position: Position, registration: u64) -> CaptureSource {
        CaptureSource {
            position,
            registration,
            context_epoch: self.epoch(),
            delivery_epoch: self.delivery_epoch(),
        }
    }
}

/// Producer identity retained through native and mapped event queues.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CaptureSource {
    position: Position,
    registration: u64,
    context_epoch: u64,
    delivery_epoch: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CaptureObservation {
    pub event: CaptureEvent,
    pub context_epoch: u64,
}

#[derive(Copy, Clone, Debug, PartialEq)]
pub enum CaptureEvent {
    /// capture on this capture handle is now active
    Begin,
    /// the local pointer moved back inside after a released edge entry
    EdgeRetreated,
    /// input event coming from capture handle
    Input(Event),
}

impl Display for CaptureEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CaptureEvent::Begin => write!(f, "begin capture"),
            CaptureEvent::EdgeRetreated => write!(f, "edge retreated"),
            CaptureEvent::Input(e) => write!(f, "{e}"),
        }
    }
}

#[derive(Debug, Clone, Copy, Eq, Hash, PartialEq)]
pub enum Position {
    Left,
    Right,
    Top,
    Bottom,
}

impl Position {
    pub fn opposite(&self) -> Self {
        match self {
            Position::Left => Self::Right,
            Position::Right => Self::Left,
            Position::Top => Self::Bottom,
            Position::Bottom => Self::Top,
        }
    }
}

impl Display for Position {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let pos = match self {
            Position::Left => "left",
            Position::Right => "right",
            Position::Top => "top",
            Position::Bottom => "bottom",
        };
        write!(f, "{pos}")
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Backend {
    #[cfg(libei)]
    InputCapturePortal,
    #[cfg(layer_shell)]
    LayerShell,
    #[cfg(x11)]
    X11,
    #[cfg(windows)]
    Windows,
    #[cfg(target_os = "macos")]
    MacOs,
    Dummy,
}

impl Display for Backend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            #[cfg(libei)]
            Backend::InputCapturePortal => write!(f, "input-capture-portal"),
            #[cfg(layer_shell)]
            Backend::LayerShell => write!(f, "layer-shell"),
            #[cfg(x11)]
            Backend::X11 => write!(f, "X11"),
            #[cfg(windows)]
            Backend::Windows => write!(f, "windows"),
            #[cfg(target_os = "macos")]
            Backend::MacOs => write!(f, "MacOS"),
            Backend::Dummy => write!(f, "dummy"),
        }
    }
}

pub struct InputCapture {
    /// capture backend
    capture: CaptureBackend,
    context: CaptureContext,
    next_registration: u64,
    registrations: HashMap<Position, u64>,
    /// keys pressed by active capture
    pressed_keys: HashSet<scancode::Linux>,
    /// map from position to ids
    position_map: HashMap<Position, Vec<CaptureHandle>>,
    /// map from id to position
    id_map: HashMap<CaptureHandle, Position>,
    /// pending events
    pending: VecDeque<(CaptureHandle, CaptureSource, CaptureEvent)>,
}

impl InputCapture {
    /// create a new client with the given id
    pub async fn create(&mut self, id: CaptureHandle, pos: Position) -> Result<(), CaptureError> {
        assert!(!self.id_map.contains_key(&id));

        self.next_registration = self
            .next_registration
            .checked_add(1)
            .expect("capture registration exhausted");
        self.context.invalidate();
        self.capture.create(pos, self.next_registration).await?;
        self.id_map.insert(id, pos);
        self.position_map.entry(pos).or_default().push(id);
        self.registrations.insert(pos, self.next_registration);
        Ok(())
    }

    /// destroy the client with the given id, if it exists
    pub async fn destroy(&mut self, id: CaptureHandle) -> Result<(), CaptureError> {
        self.context.invalidate();
        let pos = self
            .id_map
            .remove(&id)
            .expect("no position for this handle");

        log::debug!("destroying capture {id} @ {pos}");
        let remaining = self.position_map.get_mut(&pos).expect("id vector");
        remaining.retain(|&i| i != id);
        self.pending.retain(|(handle, _, _)| *handle != id);

        log::debug!("remaining ids @ {pos}: {remaining:?}");
        if remaining.is_empty() {
            log::debug!("destroying capture @ {pos} - no remaining ids");
            self.position_map.remove(&pos);
            self.registrations.remove(&pos);
            self.capture.destroy(pos).await?;
        } else {
            self.next_registration = self
                .next_registration
                .checked_add(1)
                .expect("capture registration exhausted");
            self.capture.create(pos, self.next_registration).await?;
            self.registrations.insert(pos, self.next_registration);
        }
        Ok(())
    }

    /// release mouse
    pub async fn release(&mut self) -> Result<(), CaptureError> {
        self.release_and_take_pressed_keys().await.map(|_| ())
    }

    /// Retain the forwarded-key ledger until native release succeeds.
    pub async fn release_and_take_pressed_keys(
        &mut self,
    ) -> Result<HashSet<scancode::Linux>, CaptureError> {
        self.capture.release().await?;
        Ok(std::mem::take(&mut self.pressed_keys))
    }

    /// Resume capture immediately when the backend can prove the pointer is
    /// still focused on the same edge. Backends without that proof keep the
    /// grant armed for the next physical crossing.
    pub async fn resume_if_focused(
        &mut self,
        id: CaptureHandle,
        context_epoch: u64,
    ) -> Result<bool, CaptureError> {
        let pos = *self.id_map.get(&id).expect("no position for this handle");
        self.capture.resume_if_focused(pos, context_epoch).await
    }

    /// Drain and return every key the capture has forwarded as
    /// down-but-not-up. The caller is expected to synthesize key-up
    /// events to the remote peer for each — otherwise the peer
    /// retains phantom-held keys after capture is released. The
    /// canonical case is the release-bind chord
    /// (Ctrl+Shift+Alt+Meta): the down events were sent while
    /// capture was active, but the matching up events arrive after
    /// the local tap has flipped to passthrough and never reach
    /// the peer.
    pub fn take_pressed_keys(&mut self) -> HashSet<scancode::Linux> {
        std::mem::take(&mut self.pressed_keys)
    }

    /// destroy the input capture
    pub async fn terminate(&mut self) -> Result<(), CaptureError> {
        self.capture.terminate().await
    }

    /// creates a new [`InputCapture`]
    pub async fn new(backend: Option<Backend>) -> Result<Self, CaptureCreationError> {
        Self::with_context(backend, CaptureContext::default()).await
    }

    pub async fn with_context(
        backend: Option<Backend>,
        context: CaptureContext,
    ) -> Result<Self, CaptureCreationError> {
        context.invalidate();
        let capture = create(backend, context.clone()).await?;
        Ok(Self {
            capture,
            context,
            next_registration: 0,
            registrations: HashMap::new(),
            id_map: Default::default(),
            pending: Default::default(),
            position_map: Default::default(),
            pressed_keys: HashSet::new(),
        })
    }

    /// check whether the given keys are pressed
    pub fn keys_pressed(&self, keys: &[scancode::Linux]) -> bool {
        keys.iter().all(|k| self.pressed_keys.contains(k))
    }

    fn update_pressed_keys(&mut self, key: u32, state: u8) {
        if let Ok(scancode) = scancode::Linux::try_from(key) {
            log::debug!("key: {key}, state: {state}, scancode: {scancode:?}");
            match state {
                1 => self.pressed_keys.insert(scancode),
                _ => self.pressed_keys.remove(&scancode),
            };
        }
    }
}

impl Stream for InputCapture {
    type Item = Result<(CaptureHandle, CaptureObservation), CaptureError>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Option<Self::Item>> {
        let this = self.as_mut().get_mut();
        loop {
            while let Some((handle, source, event)) = this.pending.pop_front() {
                if this.context.is_current(source.context_epoch)
                    // One accepted contact belongs to every handle on that edge.
                    // Releasing its grab while routing the first handle must not
                    // erase the same contact for the remaining handles.
                    && (!matches!(event, CaptureEvent::Input(_)) || this.context.source_is_current(source))
                    && this.registrations.get(&source.position) == Some(&source.registration)
                    && this.id_map.get(&handle) == Some(&source.position)
                {
                    return Poll::Ready(Some(Ok((
                        handle,
                        CaptureObservation {
                            event,
                            context_epoch: source.context_epoch,
                        },
                    ))));
                }
            }
            let Some(event) = ready!(this.capture.poll_next_unpin(cx)) else {
                return Poll::Ready(None);
            };
            let (source, event) = match event {
                Ok(event) => event,
                Err(error) => return Poll::Ready(Some(Err(error))),
            };
            if !this.context.source_is_current(source)
                || this.registrations.get(&source.position) != Some(&source.registration)
            {
                continue;
            }
            if let CaptureEvent::Input(Event::Keyboard(KeyboardEvent::Key { key, state, .. })) =
                event
            {
                this.update_pressed_keys(key, state);
            }
            if let Some(handles) = this.position_map.get(&source.position) {
                for &handle in handles {
                    this.pending.push_back((handle, source, event));
                }
            }
        }
    }
}

trait Capture: Stream<Item = Result<(CaptureSource, CaptureEvent), CaptureError>> + Unpin {
    /// create a new client with the given id
    async fn create(&mut self, pos: Position, registration: u64) -> Result<(), CaptureError>;

    /// destroy the client with the given id, if it exists
    async fn destroy(&mut self, pos: Position) -> Result<(), CaptureError>;

    /// release mouse
    async fn release(&mut self) -> Result<(), CaptureError>;

    /// Resume a released capture only when the backend still has authoritative
    /// focus on the requested edge.
    async fn resume_if_focused(
        &mut self,
        pos: Position,
        context_epoch: u64,
    ) -> Result<bool, CaptureError>;

    /// destroy the input capture
    async fn terminate(&mut self) -> Result<(), CaptureError>;
}

enum CaptureBackend {
    #[cfg(libei)]
    InputCapturePortal(Box<libei::LibeiInputCapture>),
    #[cfg(layer_shell)]
    LayerShell(Box<layer_shell::LayerShellInputCapture>),
    #[cfg(x11)]
    X11(Box<x11::X11InputCapture>),
    #[cfg(windows)]
    Windows(Box<windows::WindowsInputCapture>),
    #[cfg(target_os = "macos")]
    MacOs(Box<macos::MacOSInputCapture>),
    Dummy(Box<dummy::DummyInputCapture>),
}

macro_rules! dispatch_capture {
    ($capture:expr, $method:ident $(, $arg:expr)*) => {
        match $capture {
            #[cfg(libei)]
            CaptureBackend::InputCapturePortal(backend) => backend.$method($($arg),*),
            #[cfg(layer_shell)]
            CaptureBackend::LayerShell(backend) => backend.$method($($arg),*),
            #[cfg(x11)]
            CaptureBackend::X11(backend) => backend.$method($($arg),*),
            #[cfg(windows)]
            CaptureBackend::Windows(backend) => backend.$method($($arg),*),
            #[cfg(target_os = "macos")]
            CaptureBackend::MacOs(backend) => backend.$method($($arg),*),
            CaptureBackend::Dummy(backend) => backend.$method($($arg),*),
        }
    };
}

macro_rules! dispatch_capture_async {
    ($capture:expr, $method:ident $(, $arg:expr)*) => {
        match $capture {
            #[cfg(libei)]
            CaptureBackend::InputCapturePortal(backend) => backend.$method($($arg),*).await,
            #[cfg(layer_shell)]
            CaptureBackend::LayerShell(backend) => backend.$method($($arg),*).await,
            #[cfg(x11)]
            CaptureBackend::X11(backend) => backend.$method($($arg),*).await,
            #[cfg(windows)]
            CaptureBackend::Windows(backend) => backend.$method($($arg),*).await,
            #[cfg(target_os = "macos")]
            CaptureBackend::MacOs(backend) => backend.$method($($arg),*).await,
            CaptureBackend::Dummy(backend) => backend.$method($($arg),*).await,
        }
    };
}

impl Capture for CaptureBackend {
    async fn create(&mut self, pos: Position, registration: u64) -> Result<(), CaptureError> {
        dispatch_capture_async!(self, create, pos, registration)
    }

    async fn destroy(&mut self, pos: Position) -> Result<(), CaptureError> {
        dispatch_capture_async!(self, destroy, pos)
    }

    async fn release(&mut self) -> Result<(), CaptureError> {
        dispatch_capture_async!(self, release)
    }

    async fn resume_if_focused(
        &mut self,
        pos: Position,
        context_epoch: u64,
    ) -> Result<bool, CaptureError> {
        dispatch_capture_async!(self, resume_if_focused, pos, context_epoch)
    }

    async fn terminate(&mut self) -> Result<(), CaptureError> {
        dispatch_capture_async!(self, terminate)
    }
}

impl Stream for CaptureBackend {
    type Item = Result<(CaptureSource, CaptureEvent), CaptureError>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Option<Self::Item>> {
        dispatch_capture!(&mut *self, poll_next_unpin, cx)
    }
}

async fn create_backend(
    backend: Backend,
    context: CaptureContext,
) -> Result<CaptureBackend, CaptureCreationError> {
    match backend {
        #[cfg(libei)]
        Backend::InputCapturePortal => Ok(CaptureBackend::InputCapturePortal(Box::new(
            libei::LibeiInputCapture::new(context).await?,
        ))),
        #[cfg(layer_shell)]
        Backend::LayerShell => Ok(CaptureBackend::LayerShell(Box::new(
            layer_shell::LayerShellInputCapture::new(context)?,
        ))),
        #[cfg(x11)]
        Backend::X11 => Ok(CaptureBackend::X11(Box::new(x11::X11InputCapture::new()?))),
        #[cfg(windows)]
        Backend::Windows => Ok(CaptureBackend::Windows(Box::new(
            windows::WindowsInputCapture::new(context),
        ))),
        #[cfg(target_os = "macos")]
        Backend::MacOs => Ok(CaptureBackend::MacOs(Box::new(
            macos::MacOSInputCapture::new(context).await?,
        ))),
        Backend::Dummy => Ok(CaptureBackend::Dummy(Box::new(
            dummy::DummyInputCapture::new(context),
        ))),
    }
}

async fn create(
    backend: Option<Backend>,
    context: CaptureContext,
) -> Result<CaptureBackend, CaptureCreationError> {
    if let Some(backend) = backend {
        let b = create_backend(backend, context).await;
        if b.is_ok() {
            log::info!("using capture backend: {backend}");
        }
        return b;
    }

    for backend in [
        #[cfg(libei)]
        Backend::InputCapturePortal,
        #[cfg(layer_shell)]
        Backend::LayerShell,
        #[cfg(x11)]
        Backend::X11,
        #[cfg(windows)]
        Backend::Windows,
        #[cfg(target_os = "macos")]
        Backend::MacOs,
    ] {
        match create_backend(backend, context.clone()).await {
            Ok(b) => {
                log::info!("using capture backend: {backend}");
                return Ok(b);
            }
            Err(e) if e.cancelled_by_user() => return Err(e),
            Err(e) => log::warn!("{backend} input capture backend unavailable: {e}"),
        }
    }
    Err(CaptureCreationError::NoAvailableBackend)
}

#[cfg(test)]
mod observation_tests {
    use super::*;

    #[tokio::test]
    async fn one_contact_reaches_both_handles_even_when_the_first_releases_capture() {
        let context = CaptureContext::default();
        let mut capture = InputCapture::with_context(Some(Backend::Dummy), context.clone())
            .await
            .unwrap();
        capture.create(1, Position::Left).await.unwrap();
        capture.create(2, Position::Left).await.unwrap();
        let source = context.source(Position::Left, capture.registrations[&Position::Left]);
        capture.pending.push_back((1, source, CaptureEvent::Begin));
        capture.pending.push_back((2, source, CaptureEvent::Begin));
        assert_eq!(capture.next().await.unwrap().unwrap().0, 1);
        capture.release().await.unwrap();
        assert!(!context.source_is_current(source));
        let (handle, observation) = capture.next().await.unwrap().unwrap();
        assert_eq!(handle, 2);
        assert_eq!(observation.event, CaptureEvent::Begin);
        assert_eq!(observation.context_epoch, source.context_epoch);
    }

    #[tokio::test]
    async fn queued_contact_cannot_be_remapped_to_a_later_registration() {
        let context = CaptureContext::default();
        let mut capture = InputCapture::with_context(Some(Backend::Dummy), context.clone())
            .await
            .unwrap();
        capture.create(1, Position::Left).await.unwrap();
        let old = context.source(Position::Left, capture.registrations[&Position::Left]);
        capture.destroy(1).await.unwrap();
        capture.create(2, Position::Left).await.unwrap();
        capture
            .pending
            .push_back((2, old, CaptureEvent::EdgeRetreated));
        let (handle, observation) = capture.next().await.unwrap().unwrap();
        assert_eq!(handle, 2);
        assert_eq!(observation.event, CaptureEvent::Begin);
        assert!(context.is_current(observation.context_epoch));
        assert_ne!(observation.context_epoch, old.context_epoch);
    }

    #[test]
    fn event_queue_coalesces_1000_motion_burst_without_blocking_or_overflow() {
        use crate::event_queue::{CRITICAL_EVENT_CAPACITY, EventQueue, PushOutcome, QueuePoll};
        use input_event::{BTN_LEFT, PointerEvent};
        use std::task::{Context, Wake, Waker};

        struct NoopWake;
        impl Wake for NoopWake {
            fn wake(self: Arc<Self>) {}
        }

        let waker = Waker::from(Arc::new(NoopWake));
        let mut cx = Context::from_waker(&waker);
        let context = CaptureContext::default();
        let source = context.source(Position::Left, 1);
        let queue = EventQueue::new();

        for sample in 1..=1000 {
            assert_eq!(
                queue.push(
                    source,
                    CaptureEvent::Input(Event::Pointer(PointerEvent::Motion {
                        time: 0,
                        dx: sample as f64,
                        dy: 0.0,
                    })),
                ),
                PushOutcome::Queued
            );
        }

        assert_eq!(
            queue.push(
                source,
                CaptureEvent::Input(Event::Pointer(PointerEvent::Button {
                    time: 0,
                    button: BTN_LEFT,
                    state: 1,
                })),
            ),
            PushOutcome::Queued
        );

        let Poll::Ready(QueuePoll::Event((
            _,
            CaptureEvent::Input(Event::Pointer(PointerEvent::Motion { dx, .. })),
        ))) = queue.poll(&mut cx)
        else {
            panic!("expected coalesced motion event");
        };
        assert_eq!(dx, 1000.0);

        assert!(matches!(
            queue.poll(&mut cx),
            Poll::Ready(QueuePoll::Event((
                _,
                CaptureEvent::Input(Event::Pointer(PointerEvent::Button { state: 1, .. })),
            )))
        ));
        assert!(queue.poll(&mut cx).is_pending());

        for idx in 0..CRITICAL_EVENT_CAPACITY {
            assert_eq!(
                queue.push(
                    source,
                    CaptureEvent::Input(Event::Pointer(PointerEvent::Button {
                        time: 0,
                        button: BTN_LEFT,
                        state: (idx & 1) as u32,
                    })),
                ),
                PushOutcome::Queued
            );
        }
        assert_eq!(
            queue.push(
                source,
                CaptureEvent::Input(Event::Pointer(PointerEvent::Button {
                    time: 0,
                    button: BTN_LEFT,
                    state: 1,
                })),
            ),
            PushOutcome::Overflow
        );
        assert!(matches!(
            queue.poll(&mut cx),
            Poll::Ready(QueuePoll::Overflow)
        ));
    }
}
