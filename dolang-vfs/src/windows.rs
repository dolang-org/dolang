use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
    io, mem,
    os::windows::{
        ffi::OsStrExt,
        io::{AsHandle, AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    ptr,
    sync::atomic::{AtomicBool, Ordering},
};

use dolang_winterop::{
    process::join_arguments,
    security::{
        AccessMask, AceBuf, AceBuildOptions, AclBuf, SecDesc, SecDescUpdate, Sid, WellKnownSid,
    },
};
use rand::{RngExt, distr::Alphanumeric};
use tokio::sync::oneshot;
use windows_sys::Win32::{
    Foundation::{
        ERROR_CANCELLED, ERROR_IO_PENDING, ERROR_PIPE_CONNECTED, GetLastError, HANDLE,
        INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    Security::SECURITY_ATTRIBUTES,
    Storage::FileSystem::{
        FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX,
    },
    System::{
        Com::{COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize},
        IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
        Pipes::{
            ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId,
            PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
        },
        Threading::{
            CreateEventW, GetProcessId, INFINITE, ResetEvent, TerminateProcess,
            WaitForMultipleObjects, WaitForSingleObject,
        },
    },
    UI::{
        Shell::{
            SEE_MASK_NO_CONSOLE, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
            ShellExecuteExW,
        },
        WindowsAndMessaging::SW_HIDE,
    },
};

use crate::{client::Client, security::SecurityInfo};

const EXIT_STARTUP_FAILURE: u32 = 1;

pub(crate) struct OwnedProcess {
    process: OwnedHandle,
    stopped: AtomicBool,
}

/// Launches an elevated copy of the current executable and connects to it.
pub(crate) async fn launch_admin(
    cwd: impl Into<PathBuf>,
    env: HashMap<String, Option<String>>,
) -> io::Result<Client> {
    launch_with(cwd.into(), env, launch_elevated).await
}

/// Launches a non-elevated copy of the current executable for automated tests.
#[doc(hidden)]
pub(crate) async fn launch_unelevated(
    cwd: impl Into<PathBuf>,
    env: HashMap<String, Option<String>>,
) -> io::Result<Client> {
    launch_with(cwd.into(), env, launch_process).await
}

impl OwnedProcess {
    pub(crate) fn terminate(&self) {
        terminate(&self.process);
    }

    /// Stops the VFS server and waits for the elevated process to exit.
    pub(crate) async fn stop(&self) -> io::Result<()> {
        let should_stop = !self.stopped.swap(true, Ordering::AcqRel);
        let mut guard = should_stop.then(|| ProcessGuard::new(&self.process));
        let wait_result = wait_for_exit(&self.process).await;
        if wait_result.is_ok()
            && let Some(guard) = guard.take()
        {
            guard.disarm();
        }
        wait_result
    }
}

async fn launch_with(
    cwd: PathBuf,
    env: HashMap<String, Option<String>>,
    launcher: impl FnOnce(&Path, &[OsString], &Path) -> io::Result<OwnedHandle> + Send + 'static,
) -> io::Result<Client> {
    let pipe_name = random_pipe_name();
    let pipe = create_pipe(&pipe_name)?;
    let executable =
        tokio::task::spawn_blocking(move || dunce::canonicalize(std::env::current_exe()?))
            .await
            .map_err(io::Error::other)??;
    let args = launch_args(&executable, pipe_name, env);
    let process = launch_on_sta_thread(executable, args, cwd, launcher).await?;
    let guard = ProcessGuard::new(&process);

    connect_or_exit(&pipe, &process).await?;
    let client_process = process.as_handle().try_clone_to_owned()?;
    let mut client = unsafe { Client::from_named_pipe_server(pipe, client_process) }
        .await
        .map_err(crate::error::Error::into_io_error)?;
    guard.disarm();

    client.process = Some(std::sync::Arc::new(OwnedProcess {
        process,
        stopped: AtomicBool::new(false),
    }));
    Ok(client)
}

fn launch_args(
    executable: &Path,
    pipe_name: OsString,
    env: HashMap<String, Option<String>>,
) -> Vec<OsString> {
    let mut args = Vec::new();
    if executable
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case("dolang.exe"))
    {
        args.push(OsString::from("--vfs"));
    }
    for (key, value) in env {
        match value {
            Some(value) => {
                args.push(OsString::from("--set"));
                args.push(OsString::from(format!("{key}={value}")));
            }
            None => {
                args.push(OsString::from("--unset"));
                args.push(OsString::from(key));
            }
        }
    }
    args.push(OsString::from("--connect"));
    args.push(pipe_name);
    args
}

async fn launch_on_sta_thread(
    executable: impl Into<std::path::PathBuf>,
    args: Vec<OsString>,
    cwd: PathBuf,
    launcher: impl FnOnce(&Path, &[OsString], &Path) -> io::Result<OwnedHandle> + Send + 'static,
) -> io::Result<OwnedHandle> {
    let executable = executable.into();
    let (tx, rx) = oneshot::channel();
    std::thread::Builder::new()
        .name("dolang-vfs-launch".into())
        .spawn(move || {
            let result = with_sta_com(|| launcher(&executable, &args, &cwd));
            let _ = tx.send(result);
        })?;
    rx.await
        .map_err(|_| io::Error::other("elevation thread exited without returning a result"))?
}

fn with_sta_com<T>(f: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    let result = unsafe {
        CoInitializeEx(
            std::ptr::null(),
            (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
        )
    };
    if result < 0 {
        return Err(io::Error::other(format!(
            "failed to initialize COM for elevation: HRESULT 0x{:08x}",
            result as u32
        )));
    }

    struct Uninitialize;
    impl Drop for Uninitialize {
        fn drop(&mut self) {
            unsafe { CoUninitialize() };
        }
    }
    let _uninitialize = Uninitialize;
    f()
}

impl Drop for OwnedProcess {
    fn drop(&mut self) {
        if !self.stopped.load(Ordering::Acquire) && !has_exited(&self.process) {
            terminate(&self.process);
        }
    }
}

fn random_pipe_name() -> OsString {
    let mut rng = rand::rng();
    let suffix: String = (0..32)
        .map(|_| rng.sample(Alphanumeric))
        .map(char::from)
        .collect();
    format!(r"\\.\pipe\dolang-vfs-{}-{suffix}", std::process::id()).into()
}

fn pipe_security_descriptor(user_sid: &Sid) -> io::Result<SecDesc> {
    let admins = Sid::from(WellKnownSid::BuiltinAdministrators);
    let system = Sid::from(WellKnownSid::LocalSystem);
    let mut allowed = vec![user_sid.clone()];
    for sid in [admins, system] {
        if !allowed.contains(&sid) {
            allowed.push(sid);
        }
    }
    let aces = allowed
        .iter()
        .map(|sid| AceBuf::allow(sid, AccessMask::GENERIC_ALL, AceBuildOptions::new()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(io::Error::other)?;
    let dacl = AclBuf::from_aces(aces, None).map_err(io::Error::other)?;
    SecDesc::empty()
        .with(SecDescUpdate::new().dacl(Some(dacl)).dacl_protected(true))
        .map_err(io::Error::other)
}

fn create_pipe(name: &OsStr) -> io::Result<OwnedHandle> {
    let security = SecurityInfo::current().map_err(crate::error::Error::into_io_error)?;
    let user_sid = security
        .windows()
        .ok_or_else(|| io::Error::other("missing Windows security context"))?
        .user_sid();
    let sec_desc = pipe_security_descriptor(user_sid)?;
    // The self-relative descriptor's offsets assume pointer alignment.
    let bytes = sec_desc.to_bytes();
    let mut storage = vec![0u64; bytes.len().div_ceil(8)];
    unsafe {
        ptr::copy_nonoverlapping(bytes.as_ptr(), storage.as_mut_ptr().cast(), bytes.len());
    }
    let mut attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: storage.as_mut_ptr().cast(),
        bInheritHandle: 0,
    };
    let wide_name: Vec<u16> = name.encode_wide().chain(Some(0)).collect();
    // SAFETY: `wide_name` is null-terminated and `attributes` points to
    // `storage`, which holds a valid self-relative `SECURITY_DESCRIPTOR` and
    // stays alive across `CreateNamedPipeW`.
    let raw = unsafe {
        CreateNamedPipeW(
            wide_name.as_ptr(),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            65536,
            65536,
            0,
            &raw mut attributes,
        )
    };
    if raw == INVALID_HANDLE_VALUE {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { OwnedHandle::from_raw_handle(raw as _) })
    }
}

fn launch_elevated(executable: &Path, args: &[OsString], cwd: &Path) -> io::Result<OwnedHandle> {
    let verb = wide_null(OsStr::new("runas"))?;
    let executable = wide_null(executable.as_os_str())?;
    let parameters = command_line(args.iter().map(OsString::as_os_str))?;
    let cwd = wide_null(cwd.as_os_str())?;
    let mut info: SHELLEXECUTEINFOW = unsafe { mem::zeroed() };
    info.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
    info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_NO_CONSOLE;
    info.lpVerb = verb.as_ptr();
    info.lpFile = executable.as_ptr();
    info.lpParameters = parameters.as_ptr();
    info.lpDirectory = cwd.as_ptr();
    info.nShow = SW_HIDE;

    if unsafe { ShellExecuteExW(&raw mut info) } == 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_CANCELLED as i32) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Windows elevation was cancelled",
            ));
        }
        return Err(error);
    }
    if info.hProcess.is_null() {
        return Err(io::Error::other(
            "elevated process did not return a process handle",
        ));
    }
    Ok(unsafe { OwnedHandle::from_raw_handle(info.hProcess as _) })
}

fn launch_process(executable: &Path, args: &[OsString], cwd: &Path) -> io::Result<OwnedHandle> {
    let child = std::process::Command::new(executable)
        .args(args)
        .current_dir(cwd)
        .spawn()?;
    child.as_handle().try_clone_to_owned()
}

fn pipe_peer_pid(pipe: &OwnedHandle) -> io::Result<u32> {
    let mut pid = 0;
    if unsafe { GetNamedPipeClientProcessId(pipe.as_raw_handle() as HANDLE, &mut pid) } == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(pid)
    }
}

fn process_pid(process: &OwnedHandle) -> io::Result<u32> {
    let pid = unsafe { GetProcessId(process.as_raw_handle() as HANDLE) };
    if pid == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(pid)
    }
}

async fn connect_or_exit(pipe: &OwnedHandle, process: &OwnedHandle) -> io::Result<()> {
    let expected_pid = process_pid(process)?;
    let pipe = pipe.as_handle().try_clone_to_owned()?;
    let process = process.as_handle().try_clone_to_owned()?;
    tokio::task::spawn_blocking(move || connect_or_exit_blocking(&pipe, &process, expected_pid))
        .await
        .map_err(io::Error::other)?
}

fn connect_or_exit_blocking(
    pipe: &OwnedHandle,
    process: &OwnedHandle,
    expected_pid: u32,
) -> io::Result<()> {
    let event_raw = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
    if event_raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    let event = unsafe { OwnedHandle::from_raw_handle(event_raw as _) };
    let handles = [
        event.as_raw_handle() as HANDLE,
        process.as_raw_handle() as HANDLE,
    ];

    loop {
        if unsafe { ResetEvent(event.as_raw_handle() as HANDLE) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut overlapped = OVERLAPPED {
            hEvent: event.as_raw_handle() as HANDLE,
            ..Default::default()
        };
        let ok = unsafe { ConnectNamedPipe(pipe.as_raw_handle() as HANDLE, &mut overlapped) };
        if ok == 0 {
            match unsafe { GetLastError() } {
                ERROR_PIPE_CONNECTED => {}
                ERROR_IO_PENDING => {
                    let wait = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
                    if wait == WAIT_OBJECT_0 {
                        let mut transferred = 0;
                        let done = unsafe {
                            GetOverlappedResult(
                                pipe.as_raw_handle() as HANDLE,
                                &overlapped,
                                &mut transferred,
                                0,
                            )
                        };
                        if done == 0 {
                            return Err(io::Error::last_os_error());
                        }
                    } else if wait == WAIT_OBJECT_0 + 1 {
                        // Cancel and wait for the pending overlapped connect
                        // before `overlapped` leaves the stack.
                        unsafe {
                            CancelIoEx(pipe.as_raw_handle() as HANDLE, &overlapped);
                            let mut transferred = 0;
                            let _ = GetOverlappedResult(
                                pipe.as_raw_handle() as HANDLE,
                                &overlapped,
                                &mut transferred,
                                1,
                            );
                        }
                        return Err(io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            "elevated VFS process exited before connecting",
                        ));
                    } else {
                        return Err(io::Error::last_os_error());
                    }
                }
                err => return Err(io::Error::from_raw_os_error(err as i32)),
            }
        }
        if pipe_peer_pid(pipe)? == expected_pid {
            return Ok(());
        }
        if unsafe { DisconnectNamedPipe(pipe.as_raw_handle() as HANDLE) } == 0 {
            return Err(io::Error::last_os_error());
        }
    }
}

async fn wait_for_exit(process: &OwnedHandle) -> io::Result<()> {
    let process = process.as_handle().try_clone_to_owned()?;
    tokio::task::spawn_blocking(move || {
        let result = unsafe { WaitForSingleObject(process.as_raw_handle() as HANDLE, INFINITE) };
        if result == WAIT_OBJECT_0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    })
    .await
    .map_err(io::Error::other)?
}

fn has_exited(process: &OwnedHandle) -> bool {
    (unsafe { WaitForSingleObject(process.as_raw_handle() as HANDLE, 0) }) != WAIT_TIMEOUT
}

fn terminate(process: &OwnedHandle) {
    unsafe {
        TerminateProcess(process.as_raw_handle() as HANDLE, EXIT_STARTUP_FAILURE);
    }
}

struct ProcessGuard<'a> {
    process: &'a OwnedHandle,
    armed: bool,
}

impl<'a> ProcessGuard<'a> {
    fn new(process: &'a OwnedHandle) -> Self {
        Self {
            process,
            armed: true,
        }
    }

    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for ProcessGuard<'_> {
    fn drop(&mut self) {
        if self.armed && !has_exited(self.process) {
            terminate(self.process);
        }
    }
}

fn wide_null(value: &OsStr) -> io::Result<Vec<u16>> {
    let mut wide = Vec::new();
    for unit in value.encode_wide() {
        if unit == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Windows process string contains an interior NUL character",
            ));
        }
        wide.push(unit);
    }
    wide.push(0);
    Ok(wide)
}

fn command_line<'a>(args: impl IntoIterator<Item = &'a OsStr>) -> io::Result<Vec<u16>> {
    let mut utf8_args = Vec::new();
    for argument in args {
        let Some(text) = argument.to_str() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "elevated launch argument is not valid UTF-8",
            ));
        };
        utf8_args.push(text);
    }
    let joined = join_arguments(utf8_args).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "elevated launch argument contains an interior NUL character",
        )
    })?;
    Ok(joined.encode_utf16().chain(Some(0)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn display_command_line(args: &[&str]) -> String {
        let args: Vec<_> = args.iter().map(OsStr::new).collect();
        let mut encoded = command_line(args).unwrap();
        encoded.pop();
        String::from_utf16(&encoded).unwrap()
    }

    #[test]
    fn pipe_names_use_random_suffixes() {
        let first = random_pipe_name();
        let second = random_pipe_name();
        let first = first.to_string_lossy();
        assert!(first.starts_with(r"\\.\pipe\dolang-vfs-"));
        assert_ne!(first, second.to_string_lossy());
        assert!(
            first
                .rsplit('-')
                .next()
                .unwrap()
                .chars()
                .all(char::is_alphanumeric)
        );
        assert_eq!(first.rsplit('-').next().unwrap().len(), 32);
    }

    #[test]
    fn quotes_windows_arguments() {
        assert_eq!(
            display_command_line(&["--vfs", "--connect", r"\\.\pipe\plain"]),
            r"--vfs --connect \\.\pipe\plain"
        );
        assert_eq!(
            display_command_line(&["", "two words"]),
            r#""" "two words""#
        );
        assert_eq!(display_command_line(&[r#"a\"b"#]), r#""a\\\"b""#);
        assert_eq!(
            display_command_line(&[r"C:\path with space\"]),
            "\"C:\\path with space\\\\\""
        );
    }

    #[test]
    fn launch_arguments_apply_environment_before_connect_mode() {
        let args = launch_args(
            Path::new("dolang.exe"),
            OsString::from(r"\\.\pipe\test"),
            HashMap::from([
                ("SET".to_string(), Some("value with spaces".to_string())),
                ("UNSET".to_string(), None),
            ]),
        );
        let args: Vec<_> = args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args.first().map(String::as_str), Some("--vfs"));
        assert_eq!(args[args.len() - 2], "--connect");
        assert_eq!(args.last().map(String::as_str), Some(r"\\.\pipe\test"));
        assert!(
            args.windows(2)
                .any(|args| args == ["--set", "SET=value with spaces"])
        );
        assert!(args.windows(2).any(|args| args == ["--unset", "UNSET"]));
    }

    #[test]
    fn launch_arguments_only_dispatch_through_dolang() {
        let dolang = launch_args(
            Path::new("DoLaNg.ExE"),
            OsString::from(r"\\.\pipe\dolang"),
            HashMap::new(),
        );
        assert_eq!(dolang.first(), Some(&OsString::from("--vfs")));

        for executable in ["dolang-vfs.exe", "embedded.exe"] {
            let args = launch_args(
                Path::new(executable),
                OsString::from(r"\\.\pipe\direct"),
                HashMap::new(),
            );
            assert_ne!(args.first(), Some(&OsString::from("--vfs")));
        }
    }

    #[tokio::test]
    async fn launcher_errors_are_reported_without_uac() {
        let error = match launch_with(
            std::env::current_dir().unwrap(),
            HashMap::new(),
            |_, _, _| Err(io::Error::other("launch failed")),
        )
        .await
        {
            Ok(_) => panic!("launcher unexpectedly succeeded"),
            Err(error) => error,
        };
        assert_eq!(error.to_string(), "launch failed");
    }

    #[test]
    fn pipe_security_descriptor_allows_only_user_admins_and_system() {
        let user: Sid = "S-1-5-21-1-2-3-1001".parse().unwrap();
        let desc = pipe_security_descriptor(&user).unwrap();
        assert!(desc.dacl_present());
        assert!(desc.dacl_protected());
        let dacl = desc.dacl().expect("pipe descriptor must have a DACL");
        let sids: Vec<_> = dacl
            .aces()
            .map(|ace| {
                assert_eq!(ace.mask(), Some(AccessMask::GENERIC_ALL));
                ace.sid().unwrap()
            })
            .collect();
        assert_eq!(
            sids,
            vec![
                user,
                Sid::from(WellKnownSid::BuiltinAdministrators),
                Sid::from(WellKnownSid::LocalSystem),
            ]
        );

        let system = Sid::from(WellKnownSid::LocalSystem);
        let deduped = pipe_security_descriptor(&system).unwrap();
        let deduped_sids: Vec<_> = deduped
            .dacl()
            .unwrap()
            .aces()
            .map(|ace| ace.sid().unwrap())
            .collect();
        assert_eq!(
            deduped_sids,
            vec![system, Sid::from(WellKnownSid::BuiltinAdministrators)]
        );
    }

    #[tokio::test]
    async fn created_pipe_applies_restricted_dacl() {
        use tokio::net::windows::named_pipe::ClientOptions;
        use windows_sys::Win32::{
            Foundation::LocalFree,
            Security::{
                Authorization::{GetSecurityInfo, SE_KERNEL_OBJECT},
                DACL_SECURITY_INFORMATION, GetSecurityDescriptorLength,
            },
        };

        let name = random_pipe_name();
        let pipe = create_pipe(&name).unwrap();

        let mut sd_ptr = ptr::null_mut();
        let status = unsafe {
            GetSecurityInfo(
                pipe.as_raw_handle() as HANDLE,
                SE_KERNEL_OBJECT,
                DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                &mut sd_ptr,
            )
        };
        assert_eq!(status, 0, "GetSecurityInfo failed with status {status}");
        assert!(!sd_ptr.is_null());
        let bytes = unsafe {
            let len = GetSecurityDescriptorLength(sd_ptr) as usize;
            let slice = std::slice::from_raw_parts(sd_ptr.cast::<u8>(), len);
            let copy = slice.to_vec();
            LocalFree(sd_ptr);
            copy
        };

        let desc = SecDesc::from_bytes_with_mask(&bytes, dolang_winterop::security::SecInfo::DACL)
            .unwrap();
        let dacl = desc.dacl().expect("pipe must have an explicit DACL");
        let sids: Vec<_> = dacl.aces().filter_map(|ace| ace.sid()).collect();
        let current_user = SecurityInfo::current()
            .unwrap()
            .windows()
            .unwrap()
            .user_sid()
            .clone();
        assert!(sids.contains(&current_user));
        assert!(sids.contains(&Sid::from(WellKnownSid::BuiltinAdministrators)));
        assert!(sids.contains(&Sid::from(WellKnownSid::LocalSystem)));
        assert!(!sids.contains(&Sid::from(WellKnownSid::Everyone)));

        let _client = ClientOptions::new().open(&name).unwrap();
    }

    #[tokio::test]
    async fn connect_or_exit_rejects_mismatched_peer_pid() {
        use tokio::net::windows::named_pipe::ClientOptions;

        let name = random_pipe_name();
        let pipe = create_pipe(&name).unwrap();
        let mut child = std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "ping -n 2 127.0.0.1 >nul"])
            .spawn()
            .unwrap();
        let child_handle = child.as_handle().try_clone_to_owned().unwrap();

        let connect_task = tokio::spawn(async move { connect_or_exit(&pipe, &child_handle).await });

        // Give `connect_or_exit` a moment to enter `ConnectNamedPipe`, then
        // connect from the current process (whose PID differs from `child`).
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let _rogue = ClientOptions::new().open(&name).unwrap();

        let err = connect_task.await.unwrap().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
        let _ = child.wait();
    }
}
