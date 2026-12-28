use std::fs::File;
use std::io;
use std::path::Path;

#[cfg(unix)]
use std::fs::{self, DirBuilder, OpenOptions};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};

/// Create `path` and any missing parent directories with owner-only permissions
/// (`0o700` on Unix). Existing directories keep their existing permissions.
pub(crate) fn create_private_dir_all(path: &Path) -> io::Result<()> {
    if path.as_os_str().is_empty() {
        return Ok(());
    }

    #[cfg(unix)]
    {
        DirBuilder::new().recursive(true).mode(0o700).create(path)
    }

    #[cfg(windows)]
    {
        std::fs::create_dir_all(path)
    }

    #[cfg(not(any(unix, windows)))]
    {
        std::fs::create_dir_all(path)
    }
}

/// Atomically create a new file at `path` with owner-only permissions
/// (`unix_mode` on Unix, protected owner-only DACL on Windows).
///
/// Fails with [`io::ErrorKind::AlreadyExists`] if `path` already exists
/// (including dangling symlinks on Unix).
pub(crate) fn create_new_private_file(path: &Path, unix_mode: u32) -> io::Result<File> {
    #[cfg(unix)]
    {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(unix_mode)
            .open(path)
    }

    #[cfg(windows)]
    {
        let _ = unix_mode;
        windows_impl::create_private_file(path, true)
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = unix_mode;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
    }
}

/// Create or truncate `path` for writing with owner-only permissions
/// (`unix_mode` on Unix, protected owner-only DACL on Windows), and tighten
/// permissions on the opened file handle if `path` already existed with more
/// permissive permissions.
pub(crate) fn open_private_file_for_write(path: &Path, unix_mode: u32) -> io::Result<File> {
    #[cfg(unix)]
    {
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(unix_mode)
            .open(path)?;
        file.set_permissions(fs::Permissions::from_mode(unix_mode))?;
        Ok(file)
    }

    #[cfg(windows)]
    {
        let _ = unix_mode;
        windows_impl::create_private_file(path, false)
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = unix_mode;
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
    }
}

#[cfg(windows)]
mod windows_impl {
    use std::ffi::c_void;
    use std::fs::File;
    use std::io;
    use std::mem::size_of;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use std::path::Path;
    use std::ptr;

    use windows::Win32::Foundation::{
        CloseHandle, ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, HANDLE, HLOCAL, LocalFree,
        WIN32_ERROR,
    };
    use windows::Win32::Security::Authorization::{
        EXPLICIT_ACCESS_W, GRANT_ACCESS, SE_FILE_OBJECT, SetEntriesInAclW, SetSecurityInfo,
        TRUSTEE_IS_SID, TRUSTEE_IS_USER, TRUSTEE_W,
    };
    use windows::Win32::Security::{
        ACL, DACL_SECURITY_INFORMATION, GetTokenInformation, InitializeSecurityDescriptor,
        NO_INHERITANCE, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
        SE_DACL_PROTECTED, SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR, SetSecurityDescriptorControl,
        SetSecurityDescriptorDacl, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows::Win32::Storage::FileSystem::{
        CREATE_ALWAYS, CREATE_NEW, CreateFileW, FILE_ALL_ACCESS, FILE_ATTRIBUTE_NORMAL,
        FILE_GENERIC_WRITE, FILE_SHARE_READ, WRITE_DAC,
    };
    use windows::Win32::System::SystemServices::SECURITY_DESCRIPTOR_REVISION;
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    use windows::core::{BOOL, PCWSTR, PWSTR};

    struct OwnedHandle(HANDLE);

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    struct OwnedAcl(*mut ACL);

    impl Drop for OwnedAcl {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = LocalFree(Some(HLOCAL(self.0.cast())));
                }
            }
        }
    }

    fn win_err_to_io(err: windows::core::Error) -> io::Error {
        let code = err.code().0 as u32;
        if (code & 0xffff_0000) == 0x8007_0000 {
            io::Error::from_raw_os_error((code & 0x0000_ffff) as i32)
        } else {
            io::Error::from_raw_os_error(err.code().0)
        }
    }

    fn win32_err_to_io(err: WIN32_ERROR) -> io::Error {
        io::Error::from_raw_os_error(err.0 as i32)
    }

    fn current_user_token_buf() -> io::Result<Vec<u8>> {
        let mut token = HANDLE::default();
        unsafe {
            OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)
                .map_err(win_err_to_io)?;
        }
        let _token_guard = OwnedHandle(token);

        let mut needed: u32 = 0;
        let first_res = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut needed) };
        if let Err(err) = first_res {
            if err.code() != ERROR_INSUFFICIENT_BUFFER.to_hresult() {
                return Err(win_err_to_io(err));
            }
        }
        if needed == 0 {
            return Err(io::Error::other("GetTokenInformation returned zero length"));
        }

        let mut buf = vec![0u8; needed as usize];
        unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                Some(buf.as_mut_ptr().cast::<c_void>()),
                needed,
                &mut needed,
            )
            .map_err(win_err_to_io)?;
        }
        Ok(buf)
    }

    fn build_owner_only_acl(user_sid: PSID) -> io::Result<OwnedAcl> {
        let explicit_access = EXPLICIT_ACCESS_W {
            grfAccessPermissions: FILE_ALL_ACCESS.0,
            grfAccessMode: GRANT_ACCESS,
            grfInheritance: NO_INHERITANCE,
            Trustee: TRUSTEE_W {
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_USER,
                ptstrName: PWSTR(user_sid.0.cast()),
                ..Default::default()
            },
        };

        let mut new_acl: *mut ACL = ptr::null_mut();
        let status = unsafe { SetEntriesInAclW(Some(&[explicit_access]), None, &mut new_acl) };
        if status != ERROR_SUCCESS {
            return Err(win32_err_to_io(status));
        }
        Ok(OwnedAcl(new_acl))
    }

    pub(super) fn create_private_file(path: &Path, create_new: bool) -> io::Result<File> {
        let token_buf = current_user_token_buf()?;
        let user_sid = unsafe { (*(token_buf.as_ptr().cast::<TOKEN_USER>())).User.Sid };
        let acl = build_owner_only_acl(user_sid)?;

        let mut sd = SECURITY_DESCRIPTOR::default();
        let psd = PSECURITY_DESCRIPTOR((&mut sd as *mut SECURITY_DESCRIPTOR).cast::<c_void>());
        unsafe {
            InitializeSecurityDescriptor(psd, SECURITY_DESCRIPTOR_REVISION)
                .map_err(win_err_to_io)?;
            SetSecurityDescriptorDacl(psd, true, Some(acl.0.cast_const()), false)
                .map_err(win_err_to_io)?;
            SetSecurityDescriptorControl(psd, SE_DACL_PROTECTED, SE_DACL_PROTECTED)
                .map_err(win_err_to_io)?;
        }

        let sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: psd.0,
            bInheritHandle: BOOL(0),
        };

        let mut wide_path: Vec<u16> = path.as_os_str().encode_wide().collect();
        wide_path.push(0);

        let desired_access = if create_new {
            FILE_GENERIC_WRITE.0
        } else {
            FILE_GENERIC_WRITE.0 | WRITE_DAC.0
        };
        let disposition = if create_new {
            CREATE_NEW
        } else {
            CREATE_ALWAYS
        };

        let handle = unsafe {
            CreateFileW(
                PCWSTR::from_raw(wide_path.as_ptr()),
                desired_access,
                FILE_SHARE_READ,
                Some(&sa),
                disposition,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
            .map_err(win_err_to_io)?
        };

        let file = unsafe { File::from_raw_handle(handle.0) };

        if !create_new {
            let status = unsafe {
                SetSecurityInfo(
                    handle,
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                    None,
                    None,
                    Some(acl.0.cast_const()),
                    None,
                )
            };
            if status != ERROR_SUCCESS {
                return Err(win32_err_to_io(status));
            }
        }

        Ok(file)
    }
}
