mod bidirectional;
mod session;
mod unbound;

use tokio_util::compat::{Compat, TokioAsyncReadCompatExt as _};

/// One end of [`duplex`].
pub(crate) type Duplex = Compat<tokio::io::DuplexStream>;

/// An in-memory byte stream pair, as `tokio::io::duplex` makes, seen through
/// futures-io.
pub(crate) fn duplex(max_buf_size: usize) -> (Duplex, Duplex) {
    let (a, b) = tokio::io::duplex(max_buf_size);
    (a.compat(), b.compat())
}

/// Creates a connected pair of overlapped Windows named-pipe handles
/// (`(server, client)`) that are not registered with any I/O completion port.
#[cfg(windows)]
pub(crate) fn pipe_pair(
    prefix: &str,
) -> (
    std::os::windows::io::OwnedHandle,
    std::os::windows::io::OwnedHandle,
) {
    use std::{
        ffi::OsStr,
        os::windows::{
            ffi::OsStrExt,
            io::{AsRawHandle, FromRawHandle, OwnedHandle},
        },
        ptr,
        sync::atomic::{AtomicU64, Ordering},
    };
    use windows_sys::Win32::{
        Foundation::{
            ERROR_IO_PENDING, ERROR_PIPE_CONNECTED, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
        },
        Storage::FileSystem::{
            CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_GENERIC_READ,
            FILE_GENERIC_WRITE, OPEN_EXISTING, PIPE_ACCESS_DUPLEX,
        },
        System::{
            IO::{GetOverlappedResult, OVERLAPPED},
            Pipes::{
                ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_WAIT,
            },
            Threading::CreateEventW,
        },
    };

    static NEXT_PIPE: AtomicU64 = AtomicU64::new(0);
    let id = NEXT_PIPE.fetch_add(1, Ordering::Relaxed);
    let name: Vec<u16> = OsStr::new(&format!(r"\\.\pipe\{prefix}-{}-{id}", std::process::id()))
        .encode_wide()
        .chain(Some(0))
        .collect();

    let server_raw = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
            1,
            65536,
            65536,
            0,
            ptr::null(),
        )
    };
    assert_ne!(server_raw, INVALID_HANDLE_VALUE, "CreateNamedPipeW failed");
    let server = unsafe { OwnedHandle::from_raw_handle(server_raw as _) };

    let event_raw = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
    assert!(!event_raw.is_null(), "CreateEventW failed");
    let event = unsafe { OwnedHandle::from_raw_handle(event_raw as _) };

    let mut overlapped = OVERLAPPED {
        hEvent: event.as_raw_handle() as HANDLE,
        ..Default::default()
    };
    let connect_ok = unsafe { ConnectNamedPipe(server.as_raw_handle() as HANDLE, &mut overlapped) };
    let connect_pending = if connect_ok == 0 {
        let err = unsafe { GetLastError() };
        match err {
            ERROR_PIPE_CONNECTED => false,
            ERROR_IO_PENDING => true,
            _ => panic!("ConnectNamedPipe failed with error {err}"),
        }
    } else {
        false
    };

    let client_raw = unsafe {
        CreateFileW(
            name.as_ptr(),
            FILE_GENERIC_READ | FILE_GENERIC_WRITE,
            0,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED,
            std::ptr::null_mut(),
        )
    };
    assert_ne!(client_raw, INVALID_HANDLE_VALUE, "CreateFileW failed");
    let client = unsafe { OwnedHandle::from_raw_handle(client_raw as _) };

    if connect_pending {
        let mut transferred = 0;
        let ok = unsafe {
            GetOverlappedResult(
                server.as_raw_handle() as HANDLE,
                &overlapped,
                &mut transferred,
                1,
            )
        };
        assert_ne!(ok, 0, "GetOverlappedResult failed");
    }

    (server, client)
}
