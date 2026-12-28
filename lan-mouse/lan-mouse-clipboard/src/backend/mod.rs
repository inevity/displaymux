use crate::{
    ClipboardData, ClipboardReason, HostId, NativeGeneration, OwnershipToken, ProcessSessionId,
    SpawnedActor,
};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "linux")]
mod wayland;
#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "linux")]
mod x11;

/// Synchronous contract owned and called by one thread-affine clipboard actor.
pub trait ClipboardBackend: Send + 'static {
    fn initialize(&mut self) -> Result<NativeGeneration, ClipboardReason> {
        self.generation()
    }

    fn generation(&mut self) -> Result<NativeGeneration, ClipboardReason>;
    fn capture(&mut self, max_bytes: usize) -> Result<ClipboardData, ClipboardReason>;
    fn apply(
        &mut self,
        expected_generation: NativeGeneration,
        data: &ClipboardData,
    ) -> Result<NativeGeneration, ClipboardReason>;
    fn shutdown(&mut self) {}
}

/// Connects the native clipboard backend for the current platform and spawns its actor thread.
pub fn spawn_native_actor(
    name: &str,
    process_session_id: ProcessSessionId,
    local_host_id: HostId,
    initial_token: OwnershipToken,
) -> Result<SpawnedActor, ClipboardReason> {
    #[cfg(target_os = "linux")]
    {
        let backend = linux::LinuxClipboardBackend::connect()?;
        tracing::debug!(
            event = "clipboard_backend_selected",
            backend = backend.name()
        );
        crate::spawn_actor(
            name,
            backend,
            process_session_id,
            local_host_id,
            initial_token,
        )
    }
    #[cfg(target_os = "macos")]
    {
        let backend = macos::MacOsClipboardBackend::connect()?;
        crate::spawn_actor(
            name,
            backend,
            process_session_id,
            local_host_id,
            initial_token,
        )
    }
    #[cfg(target_os = "windows")]
    {
        let backend = windows::WindowsClipboardBackend::connect()?;
        crate::spawn_actor(
            name,
            backend,
            process_session_id,
            local_host_id,
            initial_token,
        )
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = (name, process_session_id, local_host_id, initial_token);
        Err(ClipboardReason::BackendUnavailable)
    }
}
