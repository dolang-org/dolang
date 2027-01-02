//! Temporarily enabling Windows thread privileges.

use std::io;

#[cfg(windows)]
use std::{
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr,
};

#[cfg(windows)]
use windows_sys::Win32::{
    Foundation::{ERROR_NO_TOKEN, ERROR_NOT_ALL_ASSIGNED, GetLastError, SetLastError},
    Security::{
        AdjustTokenPrivileges, DuplicateTokenEx, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW,
        RevertToSelf, SE_BACKUP_NAME, SE_PRIVILEGE_ENABLED, SE_RESTORE_NAME, SE_SECURITY_NAME,
        SecurityImpersonation, TOKEN_ADJUST_PRIVILEGES, TOKEN_DUPLICATE, TOKEN_IMPERSONATE,
        TOKEN_PRIVILEGES, TOKEN_QUERY, TokenImpersonation,
    },
    System::Threading::{
        GetCurrentProcess, GetCurrentThread, OpenProcessToken, OpenThreadToken, SetThreadToken,
    },
};

bitflags::bitflags! {
    /// Windows thread privileges that can be temporarily enabled with
    /// [`with_privileges`].
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub struct Privileges: u32 {
        /// `SeSecurityPrivilege` (accessing and modifying SACLs).
        const SECURITY = 1 << 0;
        /// `SeRestorePrivilege` (setting arbitrary owners and restoring files or keys).
        const RESTORE = 1 << 1;
        /// `SeBackupPrivilege` (bypassing read ACLs for backup or hive operations).
        const BACKUP = 1 << 2;
    }
}

/// Runs `f` with the specified `privileges` enabled on the current thread,
/// restoring the previous thread token (or reverting to the process token if
/// none was set) afterward.
///
/// If a thread impersonation token is already active, it is duplicated so
/// nested calls accumulate privileges and restore the outer token on return.
/// An empty `privileges` mask invokes `f` directly without touching tokens.
pub fn with_privileges<T, E: From<io::Error>>(
    privileges: Privileges,
    f: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    #[cfg(windows)]
    {
        if privileges.is_empty() {
            return f();
        }
        if !Privileges::all().contains(privileges) {
            return Err(
                io::Error::new(io::ErrorKind::InvalidInput, "unknown privilege flag").into(),
            );
        }
        let mut requested = Vec::new();
        if privileges.contains(Privileges::SECURITY) {
            requested.push((SE_SECURITY_NAME, "SeSecurityPrivilege"));
        }
        if privileges.contains(Privileges::BACKUP) {
            requested.push((SE_BACKUP_NAME, "SeBackupPrivilege"));
        }
        if privileges.contains(Privileges::RESTORE) {
            requested.push((SE_RESTORE_NAME, "SeRestorePrivilege"));
        }
        with_privilege_names(&requested, f)
    }
    #[cfg(all(docsrs, not(windows)))]
    {
        let _ = (privileges, f);
        unreachable!()
    }
}

/// Runs `f` with `SeSecurityPrivilege` enabled on the current thread,
/// restoring the previous thread token (or reverting to the process token)
/// afterward.
///
/// Callers decide whether the operation requires the privilege. In particular,
/// it is required while opening a handle for `ACCESS_SYSTEM_SECURITY` and while
/// setting a SACL, but not while querying a SACL through a handle that already
/// has `ACCESS_SYSTEM_SECURITY` access.
pub fn with_security_privilege<T, E: From<io::Error>>(
    f: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    with_privileges(Privileges::SECURITY, f)
}

/// Runs `f` with `SeRestorePrivilege` enabled on the current thread,
/// restoring the previous thread token (or reverting to the process token)
/// afterward.
///
/// The privilege lets a handle opened with `FILE_FLAG_BACKUP_SEMANTICS` write
/// any owner, rather than only the caller or a group it may own.
pub fn with_restore_privilege<T, E: From<io::Error>>(
    f: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    with_privileges(Privileges::RESTORE, f)
}

/// Runs `f` with `SeBackupPrivilege` and `SeRestorePrivilege` enabled on the
/// current thread, restoring the previous thread token (or reverting to the
/// process token) afterward.
///
/// Loading and unloading a registry hive requires both.
pub fn with_backup_restore_privileges<T, E: From<io::Error>>(
    f: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    with_privileges(Privileges::BACKUP | Privileges::RESTORE, f)
}

/// Runs `f` with each privilege `(name, label)` enabled on the current thread,
/// restoring any pre-existing thread token (or calling `RevertToSelf` if none
/// was active) afterward. `label` names the privilege in errors.
#[cfg(windows)]
fn with_privilege_names<T, E: From<io::Error>>(
    privileges: &[(windows_sys::core::PCWSTR, &str)],
    f: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    let mut previous_raw = ptr::null_mut();
    let previous = if unsafe {
        OpenThreadToken(
            GetCurrentThread(),
            TOKEN_DUPLICATE | TOKEN_IMPERSONATE | TOKEN_QUERY,
            1,
            &mut previous_raw,
        )
    } != 0
    {
        Some(unsafe { OwnedHandle::from_raw_handle(previous_raw) })
    } else {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_NO_TOKEN as i32) {
            None
        } else {
            return Err(error.into());
        }
    };

    let duplicate = |source| -> io::Result<OwnedHandle> {
        let mut token = ptr::null_mut();
        if unsafe {
            DuplicateTokenEx(
                source,
                TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY | TOKEN_IMPERSONATE,
                ptr::null(),
                SecurityImpersonation,
                TokenImpersonation,
                &mut token,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { OwnedHandle::from_raw_handle(token) })
    };

    let token = match &previous {
        Some(prev) => duplicate(prev.as_raw_handle())?,
        None => {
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
            duplicate(process_token.as_raw_handle())?
        }
    };
    apply_and_run(token, previous, privileges, f)
}

#[cfg(windows)]
fn apply_and_run<T, E: From<io::Error>>(
    token: OwnedHandle,
    previous: Option<OwnedHandle>,
    privileges: &[(windows_sys::core::PCWSTR, &str)],
    f: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    struct RevertGuard {
        previous: Option<OwnedHandle>,
    }
    impl Drop for RevertGuard {
        fn drop(&mut self) {
            unsafe {
                if let Some(previous) = &self.previous {
                    SetThreadToken(ptr::null(), previous.as_raw_handle());
                } else {
                    RevertToSelf();
                }
            }
        }
    }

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
    let _guard = RevertGuard { previous };
    f()
}

#[cfg(all(windows, test))]
mod tests {
    use super::*;

    #[test]
    fn empty_privileges_is_noop() {
        let value = with_privileges(Privileges::empty(), || Ok::<_, io::Error>(42)).unwrap();
        assert_eq!(value, 42);
    }

    #[test]
    fn unknown_privilege_flag_errors() {
        let err = with_privileges(Privileges::from_bits_retain(1 << 30), || {
            Ok::<_, io::Error>(())
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }
}
