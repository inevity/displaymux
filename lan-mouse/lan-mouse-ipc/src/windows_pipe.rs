use std::{
    collections::VecDeque,
    ffi::c_void,
    fs::{File, OpenOptions},
    future::Future,
    io::{self, ErrorKind, Read, Write},
    mem::size_of,
    os::windows::{
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use tokio::{
    net::windows::named_pipe::{NamedPipeServer, ServerOptions},
    time::Sleep,
};
use windows::{
    Win32::{
        Foundation::{
            CloseHandle, ERROR_ACCESS_DENIED, ERROR_BROKEN_PIPE, ERROR_INSUFFICIENT_BUFFER,
            ERROR_IO_PENDING, ERROR_PIPE_BUSY, ERROR_PIPE_NOT_CONNECTED, HANDLE, HLOCAL, LocalFree,
        },
        Security::{
            Authorization::{
                ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
                SDDL_REVISION_1,
            },
            GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY,
            TOKEN_USER, TokenUser,
        },
        Storage::FileSystem::{
            FILE_FLAG_OVERLAPPED, ReadFile, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
            WriteFile,
        },
        System::{
            IO::{GetOverlappedResult, OVERLAPPED},
            Threading::{CreateEventW, GetCurrentProcess, OpenProcessToken},
        },
    },
    core::{PCWSTR, PWSTR},
};

use crate::IpcListenerCreationError;

pub(crate) const WIN32_ERROR_PIPE_BUSY: i32 = ERROR_PIPE_BUSY.0 as i32;
pub(crate) const PIPE_CLIENT_SQOS_FLAGS: u32 = SECURITY_SQOS_PRESENT.0 | SECURITY_IDENTIFICATION.0;

const PIPE_BACKLOG: usize = 8;
const ACCEPT_RETRY_BACKOFF: Duration = Duration::from_millis(50);

struct OwnedWinHandle(HANDLE);

impl Drop for OwnedWinHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` is an owned Win32 handle obtained from `OpenProcessToken`.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

struct LocalAllocGuard(*mut c_void);

impl Drop for LocalAllocGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was allocated by a Win32 API via `LocalAlloc`.
            let _ = unsafe { LocalFree(Some(HLOCAL(self.0))) };
        }
    }
}

struct OwnedSecurityDescriptor(PSECURITY_DESCRIPTOR);

impl Drop for OwnedSecurityDescriptor {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: `self.0` was allocated by `ConvertStringSecurityDescriptorToSecurityDescriptorW`.
            let _ = unsafe { LocalFree(Some(HLOCAL(self.0.0))) };
        }
    }
}

fn win32_err(err: windows::core::Error) -> io::Error {
    let code = err.code().0 as u32;
    if (code & 0xFFFF_0000) == 0x8007_0000 {
        io::Error::from_raw_os_error((code & 0xFFFF) as i32)
    } else {
        io::Error::other(err)
    }
}

/// Returns the string SID (e.g. `S-1-5-21-...`) of the current process user.
pub(crate) fn current_user_sid() -> io::Result<String> {
    let mut token = HANDLE::default();
    // SAFETY: `GetCurrentProcess()` returns a pseudo-handle; `token` receives the opened handle.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.map_err(win32_err)?;
    let token = OwnedWinHandle(token);

    let mut needed: u32 = 0;
    // SAFETY: Querying required buffer length for `TokenUser`.
    let first = unsafe { GetTokenInformation(token.0, TokenUser, None, 0, &mut needed) };
    if let Err(e) = first {
        if e.code() != ERROR_INSUFFICIENT_BUFFER.to_hresult() {
            return Err(win32_err(e));
        }
    }
    if needed == 0 {
        return Err(io::Error::other("GetTokenInformation returned zero length"));
    }

    let word_count = (needed as usize).div_ceil(size_of::<usize>());
    let mut buf = vec![0usize; word_count];
    // SAFETY: `buf` is pointer-aligned and at least `needed` bytes long.
    unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            needed,
            &mut needed,
        )
    }
    .map_err(win32_err)?;

    // SAFETY: `GetTokenInformation(TokenUser)` initializes a `TOKEN_USER` at the start of `buf`.
    let token_user = unsafe { &*(buf.as_ptr() as *const TOKEN_USER) };
    let mut sid_pwstr = PWSTR::null();
    // SAFETY: `token_user.User.Sid` is valid for the lifetime of `buf`.
    unsafe { ConvertSidToStringSidW(token_user.User.Sid, &mut sid_pwstr) }.map_err(win32_err)?;
    let _sid_guard = LocalAllocGuard(sid_pwstr.0.cast());

    // SAFETY: `sid_pwstr` is a NUL-terminated UTF-16 string allocated by `ConvertSidToStringSidW`.
    unsafe { sid_pwstr.to_string() }.map_err(|e| io::Error::new(ErrorKind::InvalidData, e))
}

/// Builds a protected DACL granting `GENERIC_ALL` exclusively to `sid`.
fn build_user_only_security_descriptor(sid: &str) -> io::Result<OwnedSecurityDescriptor> {
    let sddl = format!("D:P(A;;GA;;;{sid})");
    let wide: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `wide` is NUL-terminated UTF-16; `sd` receives a LocalAlloc security descriptor.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(wide.as_ptr()),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
    }
    .map_err(win32_err)?;
    Ok(OwnedSecurityDescriptor(sd))
}

fn create_pipe_server(
    pipe_name: &str,
    user_sid: &str,
    first_instance: bool,
) -> io::Result<NamedPipeServer> {
    let sd = build_user_only_security_descriptor(user_sid)?;
    let mut sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0.0,
        bInheritHandle: false.into(),
    };

    let mut opts = ServerOptions::new();
    opts.first_pipe_instance(first_instance)
        .reject_remote_clients(true);

    // SAFETY: `sa` points to a valid `SECURITY_ATTRIBUTES` whose `SECURITY_DESCRIPTOR`
    // (`sd`) remains alive for the duration of `create_with_security_attributes_raw`.
    unsafe {
        opts.create_with_security_attributes_raw(
            pipe_name,
            (&mut sa as *mut SECURITY_ATTRIBUTES).cast::<c_void>(),
        )
    }
}

async fn accept_next(server: NamedPipeServer) -> io::Result<NamedPipeServer> {
    server.connect().await?;
    Ok(server)
}

type AcceptFuture = Pin<Box<dyn Future<Output = io::Result<NamedPipeServer>> + Send>>;

pub(crate) struct NamedPipeListener {
    pipe_name: String,
    user_sid: String,
    backlog: VecDeque<NamedPipeServer>,
    accepting: Option<AcceptFuture>,
    retry_sleep: Option<Pin<Box<Sleep>>>,
}

impl NamedPipeListener {
    pub(crate) fn bind(
        pipe_name: String,
        user_sid: String,
    ) -> Result<Self, IpcListenerCreationError> {
        let first_server = match create_pipe_server(&pipe_name, &user_sid, true) {
            Ok(server) => server,
            Err(e)
                if e.raw_os_error() == Some(ERROR_ACCESS_DENIED.0 as i32)
                    || e.kind() == ErrorKind::AddrInUse =>
            {
                return Err(IpcListenerCreationError::AlreadyRunning);
            }
            Err(e) => return Err(IpcListenerCreationError::Bind(e)),
        };

        let mut backlog = VecDeque::with_capacity(PIPE_BACKLOG.saturating_sub(1));
        for _ in 1..PIPE_BACKLOG {
            match create_pipe_server(&pipe_name, &user_sid, false) {
                Ok(server) => backlog.push_back(server),
                Err(e) => {
                    log::warn!("failed to pre-create named pipe backlog instance: {e}");
                    break;
                }
            }
        }

        Ok(Self {
            pipe_name,
            user_sid,
            backlog,
            accepting: Some(Box::pin(accept_next(first_server))),
            retry_sleep: None,
        })
    }

    fn replenish_backlog(&mut self) {
        let target = PIPE_BACKLOG.saturating_sub(1);
        while self.backlog.len() < target {
            match create_pipe_server(&self.pipe_name, &self.user_sid, false) {
                Ok(server) => self.backlog.push_back(server),
                Err(e) => {
                    log::warn!("failed to replenish named pipe backlog instance: {e}");
                    break;
                }
            }
        }
    }

    fn arm_retry_sleep(&mut self, cx: &mut Context<'_>) {
        let mut sleep = Box::pin(tokio::time::sleep(ACCEPT_RETRY_BACKOFF));
        if sleep.as_mut().poll(cx).is_pending() {
            self.retry_sleep = Some(sleep);
        } else {
            cx.waker().wake_by_ref();
        }
    }

    pub(crate) fn poll_accept(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<NamedPipeServer>> {
        if self.accepting.is_none() {
            if let Some(sleep) = self.retry_sleep.as_mut() {
                if sleep.as_mut().poll(cx).is_pending() {
                    return Poll::Pending;
                }
                self.retry_sleep = None;
            }

            if let Some(server) = self.backlog.pop_front() {
                self.accepting = Some(Box::pin(accept_next(server)));
                self.replenish_backlog();
            } else {
                match create_pipe_server(&self.pipe_name, &self.user_sid, false) {
                    Ok(server) => {
                        self.accepting = Some(Box::pin(accept_next(server)));
                        self.replenish_backlog();
                    }
                    Err(e) => {
                        self.arm_retry_sleep(cx);
                        return Poll::Ready(Err(e));
                    }
                }
            }
        }

        let res = match self
            .accepting
            .as_mut()
            .expect("accepting future initialized")
            .as_mut()
            .poll(cx)
        {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(res) => res,
        };

        self.accepting = None;
        self.replenish_backlog();
        if let Some(next_server) = self.backlog.pop_front() {
            self.accepting = Some(Box::pin(accept_next(next_server)));
            self.replenish_backlog();
        } else {
            match create_pipe_server(&self.pipe_name, &self.user_sid, false) {
                Ok(next_server) => {
                    self.accepting = Some(Box::pin(accept_next(next_server)));
                    self.replenish_backlog();
                }
                Err(e) => {
                    log::error!("failed to create next named pipe instance: {e}");
                    self.arm_retry_sleep(cx);
                }
            }
        }

        if res.is_err() && self.accepting.is_some() {
            cx.waker().wake_by_ref();
        }

        Poll::Ready(res)
    }
}

/// Overlapped synchronous wrapper for a Windows named pipe client handle.
///
/// Using `FILE_FLAG_OVERLAPPED` with per-direction event handles allows one thread
/// to block in `Read` while another thread concurrently calls `Write` on the same
/// named pipe without deadlocking in the Windows synchronous I/O lock.
pub(crate) struct OverlappedPipe {
    file: Arc<File>,
    event: OwnedHandle,
}

impl OverlappedPipe {
    fn new(file: Arc<File>) -> io::Result<Self> {
        // SAFETY: Creating an unnamed manual-reset Win32 event handle.
        let raw_event =
            unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.map_err(win32_err)?;
        // SAFETY: `raw_event` is a newly created, owned Win32 handle.
        let event = unsafe { OwnedHandle::from_raw_handle(raw_event.0) };
        Ok(Self { file, event })
    }
}

pub(crate) fn open_overlapped_pipe(
    pipe_name: &str,
) -> io::Result<(OverlappedPipe, OverlappedPipe)> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(FILE_FLAG_OVERLAPPED.0 | PIPE_CLIENT_SQOS_FLAGS)
        .open(pipe_name)?;
    let shared = Arc::new(file);
    let reader = OverlappedPipe::new(Arc::clone(&shared))?;
    let writer = OverlappedPipe::new(shared)?;
    Ok((reader, writer))
}

fn is_pipe_eof(code: windows::core::HRESULT) -> bool {
    code == ERROR_BROKEN_PIPE.to_hresult() || code == ERROR_PIPE_NOT_CONNECTED.to_hresult()
}

impl Read for OverlappedPipe {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let max_len = buf.len().min(u32::MAX as usize);
        let handle = HANDLE(self.file.as_raw_handle());
        let mut overlapped = OVERLAPPED {
            hEvent: HANDLE(self.event.as_raw_handle()),
            ..Default::default()
        };

        // SAFETY: `handle` is an overlapped pipe handle, `buf[..max_len]` is valid for writing,
        // and `overlapped` remains alive until `GetOverlappedResult` completes.
        let start = unsafe {
            ReadFile(
                handle,
                Some(&mut buf[..max_len]),
                None,
                Some(&mut overlapped),
            )
        };
        if let Err(e) = start {
            if is_pipe_eof(e.code()) {
                return Ok(0);
            }
            if e.code() != ERROR_IO_PENDING.to_hresult() {
                return Err(win32_err(e));
            }
        }

        let mut transferred: u32 = 0;
        // SAFETY: Waiting for the overlapped `ReadFile` started above to complete.
        match unsafe { GetOverlappedResult(handle, &overlapped, &mut transferred, true) } {
            Ok(()) => Ok(transferred as usize),
            Err(e) if is_pipe_eof(e.code()) => Ok(0),
            Err(e) => Err(win32_err(e)),
        }
    }
}

impl Write for OverlappedPipe {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let max_len = buf.len().min(u32::MAX as usize);
        let handle = HANDLE(self.file.as_raw_handle());
        let mut overlapped = OVERLAPPED {
            hEvent: HANDLE(self.event.as_raw_handle()),
            ..Default::default()
        };

        // SAFETY: `handle` is an overlapped pipe handle, `buf[..max_len]` is valid for reading,
        // and `overlapped` remains alive until `GetOverlappedResult` completes.
        let start =
            unsafe { WriteFile(handle, Some(&buf[..max_len]), None, Some(&mut overlapped)) };
        if let Err(e) = start {
            if e.code() != ERROR_IO_PENDING.to_hresult() {
                return Err(win32_err(e));
            }
        }

        let mut transferred: u32 = 0;
        // SAFETY: Waiting for the overlapped `WriteFile` started above to complete.
        unsafe { GetOverlappedResult(handle, &overlapped, &mut transferred, true) }
            .map_err(win32_err)?;
        Ok(transferred as usize)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::E_FAIL;

    #[test]
    fn win32_err_extracts_win32_code_from_win32_hresult() {
        let err = windows::core::Error::from_hresult(ERROR_ACCESS_DENIED.to_hresult());
        let io_err = win32_err(err);
        assert_eq!(io_err.raw_os_error(), Some(ERROR_ACCESS_DENIED.0 as i32));
        assert_eq!(io_err.kind(), ErrorKind::PermissionDenied);
    }

    #[test]
    fn win32_err_wraps_non_win32_hresult_as_other() {
        let err = windows::core::Error::from_hresult(E_FAIL);
        let io_err = win32_err(err);
        assert_eq!(io_err.raw_os_error(), None);
        assert_eq!(io_err.kind(), ErrorKind::Other);
    }
}
