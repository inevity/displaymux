use std::{
    collections::{HashMap, HashSet},
    fmt::Display,
    task::{Context, Poll},
};

use input_event::{Event, KeyboardEvent, PointerEvent};

pub use self::error::{EmulationCreationError, EmulationError, InputEmulationError};

#[cfg(windows)]
mod windows;

#[cfg(x11)]
mod x11;

#[cfg(wlroots)]
mod wlroots;

#[cfg(rdp)]
mod xdg_desktop_portal;

#[cfg(libei)]
mod libei;

#[cfg(target_os = "macos")]
mod macos;

/// fallback input emulation (logs events)
mod dummy;
mod error;

pub type EmulationHandle = u64;

/// Input whose release has not yet been accepted by a native backend.
/// Retained across backend recreation before another ownership visit is enabled.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingInputRelease {
    pub handle: EmulationHandle,
    pub keys: HashSet<u32>,
    pub buttons: HashSet<u32>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Backend {
    #[cfg(wlroots)]
    Wlroots,
    #[cfg(libei)]
    Libei,
    #[cfg(rdp)]
    Xdp,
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
            #[cfg(wlroots)]
            Backend::Wlroots => write!(f, "wlroots"),
            #[cfg(libei)]
            Backend::Libei => write!(f, "libei"),
            #[cfg(rdp)]
            Backend::Xdp => write!(f, "xdg-desktop-portal"),
            #[cfg(x11)]
            Backend::X11 => write!(f, "X11"),
            #[cfg(windows)]
            Backend::Windows => write!(f, "windows"),
            #[cfg(target_os = "macos")]
            Backend::MacOs => write!(f, "macos"),
            Backend::Dummy => write!(f, "dummy"),
        }
    }
}

pub struct InputEmulation {
    backend: Backend,
    emulation: EmulationBackend,
    handles: HashSet<EmulationHandle>,
    pressed_buttons: HashMap<EmulationHandle, HashSet<u32>>,
    pressed_keys: HashMap<EmulationHandle, HashSet<u32>>,
}

impl InputEmulation {
    async fn with_backend(
        backend: Backend,
        display_selector: Option<&str>,
    ) -> Result<InputEmulation, EmulationCreationError> {
        let emulation = match backend {
            #[cfg(wlroots)]
            Backend::Wlroots => EmulationBackend::Wlroots(Box::new(
                wlroots::WlrootsEmulation::new(display_selector)?,
            )),
            #[cfg(libei)]
            Backend::Libei => EmulationBackend::Libei(Box::new(
                libei::LibeiEmulation::new(display_selector).await?,
            )),
            #[cfg(x11)]
            Backend::X11 => {
                EmulationBackend::X11(Box::new(x11::X11Emulation::new(display_selector)?))
            }
            #[cfg(rdp)]
            Backend::Xdp => EmulationBackend::Xdp(Box::new(
                xdg_desktop_portal::DesktopPortalEmulation::new(display_selector).await?,
            )),
            #[cfg(windows)]
            Backend::Windows => EmulationBackend::Windows(Box::new(
                windows::WindowsEmulation::new(display_selector)?,
            )),
            #[cfg(target_os = "macos")]
            Backend::MacOs => {
                EmulationBackend::MacOs(Box::new(macos::MacOSEmulation::new(display_selector)?))
            }
            Backend::Dummy => {
                let _ = display_selector;
                EmulationBackend::Dummy(Box::new(dummy::DummyEmulation::new()))
            }
        };
        Ok(Self {
            backend,
            emulation,
            handles: HashSet::new(),
            pressed_buttons: HashMap::new(),
            pressed_keys: HashMap::new(),
        })
    }

    pub async fn new(
        backend: Option<Backend>,
        display_selector: Option<String>,
    ) -> Result<InputEmulation, EmulationCreationError> {
        if let Some(backend) = backend {
            let b = Self::with_backend(backend, display_selector.as_deref()).await;
            if b.is_ok() {
                log::info!("using emulation backend: {backend}");
            }
            return b;
        }

        for backend in [
            #[cfg(wlroots)]
            Backend::Wlroots,
            #[cfg(libei)]
            Backend::Libei,
            #[cfg(rdp)]
            Backend::Xdp,
            #[cfg(x11)]
            Backend::X11,
            #[cfg(windows)]
            Backend::Windows,
            #[cfg(target_os = "macos")]
            Backend::MacOs,
            Backend::Dummy,
        ] {
            match Self::with_backend(backend, display_selector.as_deref()).await {
                Ok(b) => {
                    log::info!("using emulation backend: {backend}");
                    return Ok(b);
                }
                Err(e) if e.cancelled_by_user() => return Err(e),
                Err(e) if e.is_transient_input_unavailable() => return Err(e),
                Err(e) => log::warn!("{e}"),
            }
        }

        Err(EmulationCreationError::NoAvailableBackend)
    }

    pub fn backend(&self) -> Backend {
        self.backend
    }

    pub async fn consume(
        &mut self,
        event: Event,
        handle: EmulationHandle,
    ) -> Result<(), EmulationError> {
        match event {
            Event::Keyboard(KeyboardEvent::Key { key, state, .. }) => {
                // prevent double pressed / released keys
                let Some(keys) = self.pressed_keys.get_mut(&handle) else {
                    return Ok(());
                };
                let should_send = if state == 0 {
                    keys.contains(&key)
                } else {
                    keys.insert(key)
                };
                if should_send {
                    self.emulation.consume(event, handle).await?;
                    if state == 0 {
                        self.pressed_keys
                            .get_mut(&handle)
                            .expect("registered handle")
                            .remove(&key);
                    }
                }
                Ok(())
            }
            Event::Pointer(PointerEvent::Button { button, state, .. }) => {
                let Some(buttons) = self.pressed_buttons.get_mut(&handle) else {
                    return Ok(());
                };
                let should_send = if state == 0 {
                    buttons.contains(&button)
                } else {
                    buttons.insert(button)
                };
                if should_send {
                    self.emulation.consume(event, handle).await?;
                    if state == 0 {
                        self.pressed_buttons
                            .get_mut(&handle)
                            .expect("registered handle")
                            .remove(&button);
                    }
                }
                Ok(())
            }
            _ => self.emulation.consume(event, handle).await,
        }
    }

    pub fn center_pointer(&mut self, handle: EmulationHandle) -> Result<(), EmulationError> {
        self.emulation.center_pointer(handle)
    }

    pub fn poll_error(&mut self, cx: &mut Context<'_>) -> Poll<EmulationError> {
        self.emulation.poll_error(cx)
    }

    pub async fn create(&mut self, handle: EmulationHandle) -> bool {
        if self.handles.insert(handle) {
            self.pressed_buttons.insert(handle, HashSet::new());
            self.pressed_keys.insert(handle, HashSet::new());
            self.emulation.create(handle).await;
            true
        } else {
            false
        }
    }

    pub async fn destroy(&mut self, handle: EmulationHandle) -> Result<(), EmulationError> {
        self.release_inputs(handle).await?;
        if self.handles.remove(&handle) {
            self.pressed_buttons.remove(&handle);
            self.pressed_keys.remove(&handle);
            self.emulation.destroy(handle).await;
        }
        Ok(())
    }

    pub async fn terminate(&mut self) -> Result<(), EmulationError> {
        let mut first_error = None;
        for handle in self.handles.iter().cloned().collect::<Vec<_>>() {
            if let Err(error) = self.destroy(handle).await {
                first_error.get_or_insert(error);
            }
        }
        self.emulation.terminate().await;
        first_error.map_or(Ok(()), Err)
    }

    pub fn pending_releases(&self) -> Vec<PendingInputRelease> {
        self.handles
            .iter()
            .map(|&handle| PendingInputRelease {
                handle,
                keys: self.pressed_keys.get(&handle).cloned().unwrap_or_default(),
                buttons: self
                    .pressed_buttons
                    .get(&handle)
                    .cloned()
                    .unwrap_or_default(),
            })
            .collect()
    }

    pub async fn recover_releases(
        &mut self,
        pending: &[PendingInputRelease],
    ) -> Result<(), EmulationError> {
        for state in pending {
            self.create(state.handle).await;
            self.pressed_keys.insert(state.handle, state.keys.clone());
            self.pressed_buttons
                .insert(state.handle, state.buttons.clone());
        }
        let mut first_error = None;
        for state in pending {
            if let Err(error) = self.destroy(state.handle).await {
                first_error.get_or_insert(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    pub async fn release_inputs(&mut self, handle: EmulationHandle) -> Result<(), EmulationError> {
        if !self.handles.contains(&handle) {
            return Ok(());
        }
        let mut first_error = None;
        if let Some(keys) = self.pressed_keys.get_mut(&handle) {
            let keys = keys.iter().copied().collect::<Vec<_>>();
            for key in keys {
                let event = Event::Keyboard(KeyboardEvent::Key {
                    time: 0,
                    key,
                    state: 0,
                });
                if let Err(error) = self.emulation.consume(event, handle).await {
                    first_error.get_or_insert(error);
                } else {
                    self.pressed_keys
                        .get_mut(&handle)
                        .expect("registered handle")
                        .remove(&key);
                }
                if let Ok(key) = input_event::scancode::Linux::try_from(key) {
                    log::warn!("releasing stuck key: {key:?}");
                }
            }
        }

        if let Some(buttons) = self.pressed_buttons.get_mut(&handle) {
            let buttons = buttons.iter().copied().collect::<Vec<_>>();
            for button in buttons {
                let event = Event::Pointer(PointerEvent::Button {
                    time: 0,
                    button,
                    state: 0,
                });
                if let Err(error) = self.emulation.consume(event, handle).await {
                    first_error.get_or_insert(error);
                } else {
                    self.pressed_buttons
                        .get_mut(&handle)
                        .expect("registered handle")
                        .remove(&button);
                }
                log::warn!("releasing stuck pointer button: {button:#x}");
            }
        }

        let event = Event::Keyboard(KeyboardEvent::Modifiers {
            depressed: 0,
            latched: 0,
            locked: 0,
            group: 0,
        });
        if let Err(error) = self.emulation.consume(event, handle).await {
            first_error.get_or_insert(error);
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

trait Emulation: Send {
    async fn consume(
        &mut self,
        event: Event,
        handle: EmulationHandle,
    ) -> Result<(), EmulationError>;
    async fn create(&mut self, handle: EmulationHandle);
    async fn destroy(&mut self, handle: EmulationHandle);
    async fn terminate(&mut self);

    fn center_pointer(&mut self, _handle: EmulationHandle) -> Result<(), EmulationError> {
        Ok(())
    }

    fn poll_error(&mut self, _cx: &mut Context<'_>) -> Poll<EmulationError> {
        Poll::Pending
    }
}

enum EmulationBackend {
    #[cfg(test)]
    Faulty(Box<tests::FaultyEmulation>),
    #[cfg(wlroots)]
    Wlroots(Box<wlroots::WlrootsEmulation>),
    #[cfg(libei)]
    Libei(Box<libei::LibeiEmulation>),
    #[cfg(x11)]
    X11(Box<x11::X11Emulation>),
    #[cfg(rdp)]
    Xdp(Box<xdg_desktop_portal::DesktopPortalEmulation>),
    #[cfg(windows)]
    Windows(Box<windows::WindowsEmulation>),
    #[cfg(target_os = "macos")]
    MacOs(Box<macos::MacOSEmulation>),
    Dummy(Box<dummy::DummyEmulation>),
}

macro_rules! dispatch_emulation {
    ($emulation:expr, $method:ident $(, $arg:expr)*) => {
        match $emulation {
            #[cfg(test)]
            EmulationBackend::Faulty(backend) => backend.$method($($arg),*),
            #[cfg(wlroots)]
            EmulationBackend::Wlroots(backend) => backend.$method($($arg),*),
            #[cfg(libei)]
            EmulationBackend::Libei(backend) => backend.$method($($arg),*),
            #[cfg(x11)]
            EmulationBackend::X11(backend) => backend.$method($($arg),*),
            #[cfg(rdp)]
            EmulationBackend::Xdp(backend) => backend.$method($($arg),*),
            #[cfg(windows)]
            EmulationBackend::Windows(backend) => backend.$method($($arg),*),
            #[cfg(target_os = "macos")]
            EmulationBackend::MacOs(backend) => backend.$method($($arg),*),
            EmulationBackend::Dummy(backend) => backend.$method($($arg),*),
        }
    };
}

macro_rules! dispatch_emulation_async {
    ($emulation:expr, $method:ident $(, $arg:expr)*) => {
        match $emulation {
            #[cfg(test)]
            EmulationBackend::Faulty(backend) => backend.$method($($arg),*).await,
            #[cfg(wlroots)]
            EmulationBackend::Wlroots(backend) => backend.$method($($arg),*).await,
            #[cfg(libei)]
            EmulationBackend::Libei(backend) => backend.$method($($arg),*).await,
            #[cfg(x11)]
            EmulationBackend::X11(backend) => backend.$method($($arg),*).await,
            #[cfg(rdp)]
            EmulationBackend::Xdp(backend) => backend.$method($($arg),*).await,
            #[cfg(windows)]
            EmulationBackend::Windows(backend) => backend.$method($($arg),*).await,
            #[cfg(target_os = "macos")]
            EmulationBackend::MacOs(backend) => backend.$method($($arg),*).await,
            EmulationBackend::Dummy(backend) => backend.$method($($arg),*).await,
        }
    };
}

impl Emulation for EmulationBackend {
    async fn consume(
        &mut self,
        event: Event,
        handle: EmulationHandle,
    ) -> Result<(), EmulationError> {
        dispatch_emulation_async!(self, consume, event, handle)
    }
    async fn create(&mut self, handle: EmulationHandle) {
        dispatch_emulation_async!(self, create, handle)
    }
    async fn destroy(&mut self, handle: EmulationHandle) {
        dispatch_emulation_async!(self, destroy, handle)
    }
    async fn terminate(&mut self) {
        dispatch_emulation_async!(self, terminate)
    }
    fn center_pointer(&mut self, handle: EmulationHandle) -> Result<(), EmulationError> {
        dispatch_emulation!(self, center_pointer, handle)
    }
    fn poll_error(&mut self, cx: &mut Context<'_>) -> Poll<EmulationError> {
        dispatch_emulation!(self, poll_error, cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use input_event::BTN_LEFT;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct NativeState {
        keys: HashSet<u32>,
        buttons: HashSet<u32>,
        failed_key: Option<u32>,
        failed_button: Option<u32>,
        fail_after_down: bool,
        destroyed: HashSet<EmulationHandle>,
    }

    pub(super) struct FaultyEmulation(Arc<Mutex<NativeState>>);

    impl Emulation for FaultyEmulation {
        async fn consume(
            &mut self,
            event: Event,
            _: EmulationHandle,
        ) -> Result<(), EmulationError> {
            let mut native = self.0.lock().unwrap();
            match event {
                Event::Keyboard(KeyboardEvent::Key { key, state: 0, .. }) => {
                    if native.failed_key == Some(key) {
                        return Err(std::io::Error::other("key-up rejected").into());
                    }
                    native.keys.remove(&key);
                }
                Event::Keyboard(KeyboardEvent::Key { key, .. }) => {
                    native.keys.insert(key);
                    if native.fail_after_down {
                        return Err(std::io::Error::other("key-down outcome uncertain").into());
                    }
                }
                Event::Pointer(PointerEvent::Button {
                    button, state: 0, ..
                }) => {
                    if native.failed_button == Some(button) {
                        return Err(std::io::Error::other("button-up rejected").into());
                    }
                    native.buttons.remove(&button);
                }
                Event::Pointer(PointerEvent::Button { button, .. }) => {
                    native.buttons.insert(button);
                }
                _ => {}
            }
            Ok(())
        }
        async fn create(&mut self, _: EmulationHandle) {}
        async fn destroy(&mut self, handle: EmulationHandle) {
            self.0.lock().unwrap().destroyed.insert(handle);
        }
        async fn terminate(&mut self) {}
    }

    async fn faulty_emulation(native: &Arc<Mutex<NativeState>>) -> InputEmulation {
        let mut emulation = InputEmulation::with_backend(Backend::Dummy, None)
            .await
            .unwrap();
        emulation.emulation = EmulationBackend::Faulty(Box::new(FaultyEmulation(native.clone())));
        emulation
    }

    #[tokio::test]
    async fn failed_releases_survive_destroy_and_backend_recreation() {
        let native = Arc::new(Mutex::new(NativeState::default()));
        let mut emulation = faulty_emulation(&native).await;
        emulation.create(7).await;
        for key in [28, 30] {
            emulation
                .consume(
                    Event::Keyboard(KeyboardEvent::Key {
                        time: 0,
                        key,
                        state: 1,
                    }),
                    7,
                )
                .await
                .unwrap();
        }
        emulation
            .consume(
                Event::Pointer(PointerEvent::Button {
                    time: 0,
                    button: BTN_LEFT,
                    state: 1,
                }),
                7,
            )
            .await
            .unwrap();
        {
            let mut native = native.lock().unwrap();
            native.failed_key = Some(28);
            native.failed_button = Some(BTN_LEFT);
        }
        assert!(
            emulation
                .consume(
                    Event::Keyboard(KeyboardEvent::Key {
                        time: 0,
                        key: 28,
                        state: 0
                    }),
                    7
                )
                .await
                .is_err()
        );
        assert!(
            emulation
                .consume(
                    Event::Pointer(PointerEvent::Button {
                        time: 0,
                        button: BTN_LEFT,
                        state: 0
                    }),
                    7
                )
                .await
                .is_err()
        );
        assert!(emulation.destroy(7).await.is_err());
        assert!(emulation.terminate().await.is_err());
        let pending = emulation.pending_releases();
        assert_eq!(
            pending,
            vec![PendingInputRelease {
                handle: 7,
                keys: HashSet::from([28]),
                buttons: HashSet::from([BTN_LEFT])
            }]
        );
        assert!(!native.lock().unwrap().destroyed.contains(&7));
        assert_eq!(native.lock().unwrap().keys, HashSet::from([28]));
        drop(emulation);
        {
            let mut native = native.lock().unwrap();
            native.failed_key = None;
            native.failed_button = None;
        }
        let mut recovered = faulty_emulation(&native).await;
        recovered.recover_releases(&pending).await.unwrap();
        assert!(recovered.pending_releases().is_empty());
        let native = native.lock().unwrap();
        assert!(native.keys.is_empty());
        assert!(native.buttons.is_empty());
        assert!(native.destroyed.contains(&7));
    }

    #[tokio::test]
    async fn uncertain_key_down_is_retained_until_release_succeeds() {
        let native = Arc::new(Mutex::new(NativeState {
            fail_after_down: true,
            ..Default::default()
        }));
        let mut emulation = faulty_emulation(&native).await;
        emulation.create(4).await;
        assert!(
            emulation
                .consume(
                    Event::Keyboard(KeyboardEvent::Key {
                        time: 0,
                        key: 42,
                        state: 1
                    }),
                    4
                )
                .await
                .is_err()
        );
        assert_eq!(emulation.pressed_keys[&4], HashSet::from([42]));
        assert_eq!(native.lock().unwrap().keys, HashSet::from([42]));
        emulation.release_inputs(4).await.unwrap();
        assert!(emulation.pressed_keys[&4].is_empty());
        assert!(native.lock().unwrap().keys.is_empty());
    }

    #[tokio::test]
    async fn release_drains_keyboard_and_pointer_state_together() {
        let mut emulation = InputEmulation::with_backend(Backend::Dummy, None)
            .await
            .unwrap();
        let handle = 7;
        assert!(emulation.create(handle).await);

        emulation
            .consume(
                Event::Keyboard(KeyboardEvent::Key {
                    time: 0,
                    key: 28,
                    state: 1,
                }),
                handle,
            )
            .await
            .unwrap();
        emulation
            .consume(
                Event::Pointer(PointerEvent::Button {
                    time: 0,
                    button: BTN_LEFT,
                    state: 1,
                }),
                handle,
            )
            .await
            .unwrap();

        assert_eq!(emulation.pressed_keys[&handle], HashSet::from([28]));
        assert_eq!(
            emulation.pressed_buttons[&handle],
            HashSet::from([BTN_LEFT])
        );

        emulation.release_inputs(handle).await.unwrap();

        assert!(emulation.pressed_keys[&handle].is_empty());
        assert!(emulation.pressed_buttons[&handle].is_empty());
    }
}
