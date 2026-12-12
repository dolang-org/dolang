//! Windows security-descriptor primitives shared across VFS extensions.
//!
//! Only [`with_security_privilege`], [`with_restore_privilege`] and
//! [`with_backup_restore_privileges`] live here — everything else needed to
//! get/set a security descriptor (native self-relative byte-form
//! conversion via [`super::SecDesc::from_bytes_with_mask`]/
//! [`super::SecDesc::to_bytes`], and the actual Win32 API call) is either
//! already public or specific enough to each object type (file handles vs.
//! registry keys use different APIs entirely) that it doesn't belong here.

use std::io;

#[cfg(windows)]
use std::{
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr,
};

#[cfg(windows)]
use windows_sys::Win32::{
    Foundation::{ERROR_NOT_ALL_ASSIGNED, GetLastError, SetLastError},
    Security::{
        AdjustTokenPrivileges, DuplicateTokenEx, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW,
        RevertToSelf, SE_BACKUP_NAME, SE_PRIVILEGE_ENABLED, SE_RESTORE_NAME, SE_SECURITY_NAME,
        SecurityImpersonation, TOKEN_ADJUST_PRIVILEGES, TOKEN_DUPLICATE, TOKEN_IMPERSONATE,
        TOKEN_PRIVILEGES, TOKEN_QUERY, TokenImpersonation,
    },
    System::Threading::{GetCurrentProcess, OpenProcessToken, SetThreadToken},
};

/// Runs `f` with `SeSecurityPrivilege` enabled on the current thread,
/// reverting to the process token afterward.
///
/// Callers decide whether the operation requires the privilege. In particular,
/// it is required while opening a handle for `ACCESS_SYSTEM_SECURITY` and while
/// setting a SACL, but not while querying a SACL through a handle that already
/// has `ACCESS_SYSTEM_SECURITY` access.
#[cfg_attr(docsrs, doc(cfg(windows)))]
pub fn with_security_privilege<T, E: From<io::Error>>(
    f: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    #[cfg(windows)]
    {
        with_privileges(&[(SE_SECURITY_NAME, "SeSecurityPrivilege")], f)
    }
    #[cfg(all(docsrs, not(windows)))]
    {
        let _ = f;
        unreachable!()
    }
}

/// Runs `f` with `SeRestorePrivilege` enabled on the current thread,
/// reverting to the process token afterward.
///
/// The privilege lets a handle opened with `FILE_FLAG_BACKUP_SEMANTICS` write
/// any owner, rather than only the caller or a group it may own.
#[cfg_attr(docsrs, doc(cfg(windows)))]
pub fn with_restore_privilege<T, E: From<io::Error>>(
    f: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    #[cfg(windows)]
    {
        with_privileges(&[(SE_RESTORE_NAME, "SeRestorePrivilege")], f)
    }
    #[cfg(all(docsrs, not(windows)))]
    {
        let _ = f;
        unreachable!()
    }
}

/// Runs `f` with `SeBackupPrivilege` and `SeRestorePrivilege` enabled on the
/// current thread, reverting to the process token afterward.
///
/// Loading and unloading a registry hive requires both.
#[cfg_attr(docsrs, doc(cfg(windows)))]
pub fn with_backup_restore_privileges<T, E: From<io::Error>>(
    f: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    #[cfg(windows)]
    {
        with_privileges(
            &[
                (SE_BACKUP_NAME, "SeBackupPrivilege"),
                (SE_RESTORE_NAME, "SeRestorePrivilege"),
            ],
            f,
        )
    }
    #[cfg(all(docsrs, not(windows)))]
    {
        let _ = f;
        unreachable!()
    }
}

/// Runs `f` with each privilege `(name, label)` enabled on the current thread,
/// reverting to the process token afterward. `label` names the privilege in
/// errors.
#[cfg(windows)]
fn with_privileges<T, E: From<io::Error>>(
    privileges: &[(windows_sys::core::PCWSTR, &str)],
    f: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    struct RevertGuard;
    impl Drop for RevertGuard {
        fn drop(&mut self) {
            unsafe {
                RevertToSelf();
            }
        }
    }

    let mut process_token = ptr::null_mut();
    if unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_DUPLICATE | TOKEN_QUERY,
            &mut process_token,
        )
    } == 0
    {
        return Err(io::Error::last_os_error().into());
    }
    let process_token = unsafe { OwnedHandle::from_raw_handle(process_token) };

    let mut token = ptr::null_mut();
    if unsafe {
        DuplicateTokenEx(
            process_token.as_raw_handle(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY | TOKEN_IMPERSONATE,
            ptr::null(),
            SecurityImpersonation,
            TokenImpersonation,
            &mut token,
        )
    } == 0
    {
        return Err(io::Error::last_os_error().into());
    }
    let token = unsafe { OwnedHandle::from_raw_handle(token) };

    for &(name, label) in privileges {
        let mut luid = Default::default();
        if unsafe { LookupPrivilegeValueW(ptr::null(), name, &mut luid) } == 0 {
            return Err(io::Error::last_os_error().into());
        }
        let privileges = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES {
                Luid: luid,
                Attributes: SE_PRIVILEGE_ENABLED,
            }],
        };
        unsafe { SetLastError(0) };
        if unsafe {
            AdjustTokenPrivileges(
                token.as_raw_handle(),
                0,
                &privileges,
                0,
                ptr::null_mut(),
                ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error().into());
        }
        if unsafe { GetLastError() } == ERROR_NOT_ALL_ASSIGNED {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("{label} is not available"),
            )
            .into());
        }
    }
    if unsafe { SetThreadToken(ptr::null(), token.as_raw_handle()) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    let _guard = RevertGuard;
    f()
}
