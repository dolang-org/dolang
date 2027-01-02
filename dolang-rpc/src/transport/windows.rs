use std::{
    io::{self, IoSlice},
    mem::{MaybeUninit, size_of},
    os::windows::io::{
        AsRawHandle, AsRawSocket, FromRawHandle, FromRawSocket, IntoRawHandle, OwnedHandle,
        OwnedSocket, RawHandle, RawSocket,
    },
    sync::{Arc, OnceLock},
    task::{Context, Poll},
};

use bytes::BufMut;
use tokio::net::windows::named_pipe::{NamedPipeClient, NamedPipeServer};
use windows_sys::Win32::{
    Foundation::{DUPLICATE_CLOSE_SOURCE, DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE},
    Networking::WinSock::{
        FROM_PROTOCOL_INFO, INVALID_SOCKET, SOCKET, WSA_FLAG_NO_HANDLE_INHERIT,
        WSA_FLAG_OVERLAPPED, WSADATA, WSADuplicateSocketW, WSAGetLastError, WSAPROTOCOL_INFOW,
        WSASocketW, WSAStartup,
    },
    System::{
        Pipes::{GetNamedPipeClientProcessId, GetNamedPipeServerProcessId},
        Threading::{GetCurrentProcess, OpenProcess, PROCESS_DUP_HANDLE},
    },
};

use super::{AnyAttachments, AnySender, Receiver, RecvFrame, SendFrame, Sender};
use crate::handle::{ErasedHandle, ErasedSocket};

/// An attachment held in sender-side escrow until the peer acknowledges
/// decoding the message.
#[allow(dead_code)] // Variants are held solely to keep their OS handles open until Drop.
pub(crate) enum EscrowedAttachment {
    Handle(OwnedHandle),
    Socket(OwnedSocket),
}

pub(crate) struct EncodeHandles {
    escrow: Vec<EscrowedAttachment>,
    count: usize,
    max_handles: usize,
    attachments: AnyAttachments,
}

impl EncodeHandles {
    pub(crate) fn new(sender: &AnySender, max_handles: usize) -> Self {
        Self {
            escrow: Vec::new(),
            count: 0,
            max_handles,
            attachments: sender.attachments(),
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test(max_handles: usize) -> Self {
        Self {
            escrow: Vec::new(),
            count: 0,
            max_handles,
            attachments: AnyAttachments::Generic,
        }
    }

    pub(crate) fn finish(self) -> (OutgoingHandles, Vec<EscrowedAttachment>) {
        let escrow = self.escrow;
        if let AnyAttachments::Windows(attachments) = self.attachments {
            attachments.finish();
        }
        let needs_ack = !escrow.is_empty();
        (OutgoingHandles { needs_ack }, escrow)
    }
}

impl EncodeHandles {
    pub(crate) fn put_handle(&mut self, handle: &dyn ErasedHandle) -> io::Result<usize> {
        if self.count == self.max_handles {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "message contains too many handle attachments",
            ));
        }
        if matches!(self.attachments, AnyAttachments::Generic) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "generic byte-stream transport does not support handle attachments",
            ));
        }
        let handle = handle.steal_handle().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "the same handle was serialized more than once",
            )
        })?;
        let (value, needs_escrow) = match &mut self.attachments {
            AnyAttachments::Generic => unreachable!(),
            AnyAttachments::Windows(attachments) => (
                attachments.attach(handle.as_raw_handle())?,
                !attachments.is_server(),
            ),
        };
        self.count += 1;
        if needs_escrow {
            self.escrow.push(EscrowedAttachment::Handle(handle));
        }
        Ok(value)
    }

    pub(crate) fn put_socket(&mut self, socket: &dyn ErasedSocket) -> io::Result<Vec<u8>> {
        if self.count == self.max_handles {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "message contains too many handle attachments",
            ));
        }
        if matches!(self.attachments, AnyAttachments::Generic) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "generic byte-stream transport does not support handle attachments",
            ));
        }
        let socket = socket.steal_socket().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "the same socket was serialized more than once",
            )
        })?;
        let info = match &self.attachments {
            AnyAttachments::Generic => unreachable!(),
            AnyAttachments::Windows(attachments) => {
                attachments.duplicate_socket(socket.as_raw_socket())?
            }
        };
        self.count += 1;
        self.escrow.push(EscrowedAttachment::Socket(socket));
        Ok(info)
    }
}

#[derive(Default)]
pub(crate) struct OutgoingHandles {
    needs_ack: bool,
}

impl OutgoingHandles {
    pub(crate) fn needs_ack(&self) -> bool {
        self.needs_ack
    }
}

#[derive(Default)]
pub(crate) struct ReceivedHandles;

enum Pipe {
    Server(NamedPipeServer),
    Client(NamedPipeClient),
}

impl Pipe {
    fn peer_pid(&self) -> io::Result<u32> {
        match self {
            Self::Server(pipe) => pipe_server_peer_pid(pipe.as_raw_handle()),
            Self::Client(pipe) => pipe_client_peer_pid(pipe.as_raw_handle()),
        }
    }

    fn poll_read_ready(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self {
            Self::Server(pipe) => pipe.poll_read_ready(cx),
            Self::Client(pipe) => pipe.poll_read_ready(cx),
        }
    }

    fn poll_write_ready(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self {
            Self::Server(pipe) => pipe.poll_write_ready(cx),
            Self::Client(pipe) => pipe.poll_write_ready(cx),
        }
    }

    fn try_read_buf<B: BufMut>(&self, buffer: &mut B) -> io::Result<usize> {
        match self {
            Self::Server(pipe) => pipe.try_read_buf(buffer),
            Self::Client(pipe) => pipe.try_read_buf(buffer),
        }
    }

    fn try_write_vectored(&self, buffers: &[IoSlice<'_>]) -> io::Result<usize> {
        match self {
            Self::Server(pipe) => pipe.try_write_vectored(buffers),
            Self::Client(pipe) => pipe.try_write_vectored(buffers),
        }
    }
}

fn pipe_server_peer_pid(handle: RawHandle) -> io::Result<u32> {
    let mut pid = 0;
    let ok = unsafe { GetNamedPipeClientProcessId(handle as HANDLE, &mut pid) };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(pid)
    }
}

fn pipe_client_peer_pid(handle: RawHandle) -> io::Result<u32> {
    let mut pid = 0;
    let ok = unsafe { GetNamedPipeServerProcessId(handle as HANDLE, &mut pid) };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(pid)
    }
}

pub(crate) fn server_pipe_peer_pid(pipe: &OwnedHandle) -> io::Result<u32> {
    pipe_server_peer_pid(pipe.as_raw_handle())
}

pub(crate) fn client_pipe_peer_pid(pipe: &OwnedHandle) -> io::Result<u32> {
    pipe_client_peer_pid(pipe.as_raw_handle())
}

struct Common {
    pipe: Pipe,
    is_server: bool,
    peer_pid: u32,
    peer_process: Option<OwnedHandle>,
}

pub(crate) struct WindowsSender(Arc<Common>);
pub(crate) struct WindowsReceiver(Arc<Common>);

/// Wraps a connected overlapped named-pipe server handle.
///
/// # Safety
///
/// `pipe` must be a valid, connected server-end named-pipe handle opened with
/// `FILE_FLAG_OVERLAPPED` and not yet registered with an I/O completion port.
pub(crate) unsafe fn server_pipe(
    pipe: OwnedHandle,
    is_server: bool,
) -> io::Result<(WindowsSender, WindowsReceiver)> {
    // SAFETY: caller upholds `NamedPipeServer::from_raw_handle` invariants.
    let pipe = unsafe { NamedPipeServer::from_raw_handle(pipe.into_raw_handle()) }?;
    new(Pipe::Server(pipe), is_server)
}

/// Wraps a connected overlapped named-pipe client handle.
///
/// # Safety
///
/// `pipe` must be a valid, connected client-end named-pipe handle opened with
/// `FILE_FLAG_OVERLAPPED` and not yet registered with an I/O completion port.
pub(crate) unsafe fn client_pipe(
    pipe: OwnedHandle,
    is_server: bool,
) -> io::Result<(WindowsSender, WindowsReceiver)> {
    // SAFETY: caller upholds `NamedPipeClient::from_raw_handle` invariants.
    let pipe = unsafe { NamedPipeClient::from_raw_handle(pipe.into_raw_handle()) }?;
    new(Pipe::Client(pipe), is_server)
}

fn new(pipe: Pipe, is_server: bool) -> io::Result<(WindowsSender, WindowsReceiver)> {
    let peer_pid = pipe.peer_pid()?;
    let peer_process = if is_server {
        let process = unsafe { OpenProcess(PROCESS_DUP_HANDLE, 0, peer_pid) };
        if process.is_null() {
            return Err(io::Error::last_os_error());
        }
        Some(unsafe { OwnedHandle::from_raw_handle(process as _) })
    } else {
        None
    };
    let common = Arc::new(Common {
        pipe,
        is_server,
        peer_pid,
        peer_process,
    });
    Ok((WindowsSender(common.clone()), WindowsReceiver(common)))
}

pub(crate) struct WindowsSend<'a>(&'a mut WindowsSender);

pub(crate) struct WindowsAttachments {
    common: Arc<Common>,
    duplicated: Vec<HANDLE>,
}

pub(crate) struct WindowsRecv<'a> {
    receiver: &'a mut WindowsReceiver,
}

impl Sender for WindowsSender {
    type Send<'a> = WindowsSend<'a>;

    fn send(&mut self) -> Self::Send<'_> {
        WindowsSend(self)
    }
}

impl WindowsSender {
    pub(crate) fn attachments(&self) -> WindowsAttachments {
        WindowsAttachments {
            common: self.0.clone(),
            duplicated: Vec::new(),
        }
    }
}

impl WindowsAttachments {
    pub(crate) fn attach(&mut self, raw: RawHandle) -> io::Result<usize> {
        let value = if self.common.is_server {
            let duplicated = unsafe {
                duplicate_raw(
                    GetCurrentProcess(),
                    raw as HANDLE,
                    self.common.peer_process.as_ref().unwrap().as_raw_handle() as HANDLE,
                )?
            };
            self.duplicated.push(duplicated);
            duplicated as usize
        } else {
            raw as usize
        };
        Ok(value)
    }

    pub(crate) fn duplicate_socket(&self, raw: RawSocket) -> io::Result<Vec<u8>> {
        duplicate_socket_raw(raw, self.common.peer_pid)
    }

    pub(crate) fn is_server(&self) -> bool {
        self.common.is_server
    }

    pub(crate) fn finish(mut self) {
        self.duplicated.clear();
    }
}

impl Receiver for WindowsReceiver {
    type Recv<'a> = WindowsRecv<'a>;

    fn recv(&mut self) -> Self::Recv<'_> {
        WindowsRecv { receiver: self }
    }
}

impl WindowsReceiver {
    pub(crate) fn duplicate_peer_handle(&self, value: usize) -> io::Result<OwnedHandle> {
        assert!(self.0.is_server);
        if value == 0 || (value as isize) < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid Windows handle value",
            ));
        }
        // SAFETY: the trusted peer serialized a handle valid in its own
        // process, and null / negative pseudo-handles were rejected above.
        // The duplicated result is valid in the current process.
        let raw = unsafe {
            duplicate_raw(
                self.0.peer_process.as_ref().unwrap().as_raw_handle() as HANDLE,
                value as HANDLE,
                GetCurrentProcess(),
            )?
        };
        if raw.is_null() || (raw as isize) < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid duplicated Windows handle value",
            ));
        }
        Ok(unsafe { OwnedHandle::from_raw_handle(raw as _) })
    }
    pub(crate) fn reconstruct_socket(&self, info: &[u8]) -> io::Result<OwnedSocket> {
        reconstruct_socket_raw(info)
    }
}

impl RecvFrame for WindowsRecv<'_> {
    fn poll_read_once<B: BufMut>(
        &mut self,
        cx: &mut Context<'_>,
        buffer: &mut B,
    ) -> Poll<io::Result<usize>> {
        loop {
            // Use separate readable and try_read_buf operations to avoid
            // using `&mut self` methods on the named pipe, allowing sender
            // and receiver sides to share it via `Arc` without additional
            // synchronization.
            match self.receiver.0.pipe.poll_read_ready(cx) {
                Poll::Ready(Ok(())) => {}
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Pending => return Poll::Pending,
            }
            match self.receiver.0.pipe.try_read_buf(buffer) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                result => return Poll::Ready(result),
            }
        }
    }
}

impl SendFrame<'_> for WindowsSend<'_> {
    fn poll_write_once(&mut self, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        self.poll_write_vectored_once(cx, &[IoSlice::new(buf)])
    }

    fn poll_write_vectored_once(
        &mut self,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        loop {
            // Use the raw, non-exclusive `poll_write_ready`/`try_write` pair
            // (rather than `AsyncWrite::poll_write`, which needs `&mut` on
            // the pipe itself) so the sender and receiver sides can share
            // the pipe via `Arc` without additional synchronization.
            match self.0.0.pipe.poll_write_ready(cx) {
                Poll::Ready(Ok(())) => {}
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Pending => return Poll::Pending,
            }
            match self.0.0.pipe.try_write_vectored(bufs) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
                result => return Poll::Ready(result),
            }
        }
    }
}

impl Drop for WindowsAttachments {
    fn drop(&mut self) {
        if !self.common.is_server {
            return;
        }
        let peer_process = self.common.peer_process.as_ref().unwrap().as_raw_handle() as HANDLE;
        for handle in self.duplicated.drain(..) {
            // SAFETY: `peer_process` remains owned by `common`, and every
            // recorded value was returned by DuplicateHandle for that process.
            unsafe { close_remote(peer_process, handle) };
        }
    }
}

/// Closes a handle in another process, discarding the duplicated local handle.
///
/// # Safety
///
/// `peer_process` must be a valid process handle with duplication rights, and
/// `handle` must be a valid handle in that process.
unsafe fn close_remote(peer_process: HANDLE, handle: HANDLE) {
    let mut local = std::ptr::null_mut();
    let ok = unsafe {
        DuplicateHandle(
            peer_process,
            handle,
            GetCurrentProcess(),
            &mut local,
            0,
            0,
            DUPLICATE_SAME_ACCESS | DUPLICATE_CLOSE_SOURCE,
        )
    };
    if ok != 0 {
        drop(unsafe { OwnedHandle::from_raw_handle(local as _) });
    }
}

/// Duplicates a raw handle between process handle tables.
///
/// # Safety
///
/// `source_process`, `source`, and `target_process` must be valid handles in
/// the contexts required by `DuplicateHandle`. The returned value is valid
/// only in `target_process` and must not be treated as locally owned unless
/// that is the current process.
unsafe fn duplicate_raw(
    source_process: HANDLE,
    source: HANDLE,
    target_process: HANDLE,
) -> io::Result<HANDLE> {
    let mut target = std::ptr::null_mut();
    let ok = unsafe {
        DuplicateHandle(
            source_process,
            source,
            target_process,
            &mut target,
            0,
            0,
            DUPLICATE_SAME_ACCESS,
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(target)
    }
}

/// Ensures Winsock 2.2 is initialized in the current process.
fn ensure_winsock() -> io::Result<()> {
    static INIT: OnceLock<Result<(), i32>> = OnceLock::new();
    match *INIT.get_or_init(|| {
        let mut data = MaybeUninit::<WSADATA>::zeroed();
        let err = unsafe { WSAStartup(0x0202, data.as_mut_ptr()) };
        if err == 0 { Ok(()) } else { Err(err) }
    }) {
        Ok(()) => Ok(()),
        Err(code) => Err(io::Error::from_raw_os_error(code)),
    }
}

fn duplicate_socket_raw(raw: RawSocket, peer_pid: u32) -> io::Result<Vec<u8>> {
    ensure_winsock()?;
    let mut info = MaybeUninit::<WSAPROTOCOL_INFOW>::zeroed();
    let ret = unsafe { WSADuplicateSocketW(raw as SOCKET, peer_pid, info.as_mut_ptr()) };
    if ret != 0 {
        return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }));
    }
    let bytes = unsafe {
        std::slice::from_raw_parts(info.as_ptr().cast::<u8>(), size_of::<WSAPROTOCOL_INFOW>())
    };
    Ok(bytes.to_vec())
}

fn reconstruct_socket_raw(info_bytes: &[u8]) -> io::Result<OwnedSocket> {
    if info_bytes.len() != size_of::<WSAPROTOCOL_INFOW>() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid Winsock protocol info length",
        ));
    }
    ensure_winsock()?;
    let mut info = MaybeUninit::<WSAPROTOCOL_INFOW>::uninit();
    // SAFETY: `info_bytes.len() == size_of::<WSAPROTOCOL_INFOW>()` and `info`
    // is properly aligned for `WSAPROTOCOL_INFOW`.
    unsafe {
        std::ptr::copy_nonoverlapping(
            info_bytes.as_ptr(),
            info.as_mut_ptr().cast::<u8>(),
            size_of::<WSAPROTOCOL_INFOW>(),
        );
    }
    let sock = unsafe {
        WSASocketW(
            FROM_PROTOCOL_INFO,
            FROM_PROTOCOL_INFO,
            FROM_PROTOCOL_INFO,
            info.as_ptr(),
            0,
            WSA_FLAG_OVERLAPPED | WSA_FLAG_NO_HANDLE_INHERIT,
        )
    };
    if sock == INVALID_SOCKET {
        return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }));
    }
    // SAFETY: `WSASocketW` returned a newly owned socket descriptor.
    Ok(unsafe { OwnedSocket::from_raw_socket(sock as RawSocket) })
}

#[cfg(test)]
mod tests {
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::Foundation::CompareObjectHandles;

    use super::*;

    fn pipe_pair() -> (OwnedHandle, OwnedHandle) {
        crate::tests::pipe_pair("dolang-rpc-transport")
    }

    #[tokio::test]
    async fn discovers_peer_from_either_pipe_end() {
        let (pipe_server, pipe_client) = pipe_pair();
        let _ = unsafe { server_pipe(pipe_server, true) }.unwrap();
        let _ = unsafe { client_pipe(pipe_client, true) }.unwrap();
    }

    #[tokio::test]
    async fn dropping_unfinished_handle_transaction_closes_duplicates() {
        let (pipe_server, pipe_client) = pipe_pair();
        let _client = unsafe { server_pipe(pipe_server, false) }.unwrap();
        let (server_sender, _) = unsafe { client_pipe(pipe_client, true) }.unwrap();
        let file = std::fs::File::open(std::env::current_exe().unwrap()).unwrap();
        let handle = OwnedHandle::from(file.try_clone().unwrap());
        let mut attachments = server_sender.attachments();
        let value = attachments.attach(handle.as_raw_handle()).unwrap();

        assert_ne!(
            unsafe { CompareObjectHandles(value as HANDLE, file.as_raw_handle() as HANDLE) },
            0
        );
        drop(attachments);
        assert_eq!(
            unsafe { CompareObjectHandles(value as HANDLE, file.as_raw_handle() as HANDLE) },
            0
        );
    }

    #[tokio::test]
    async fn duplicates_client_handle_into_server() {
        let (pipe_server, pipe_client) = pipe_pair();
        let (client_sender, _) = unsafe { server_pipe(pipe_server, false) }.unwrap();
        let (_, server_receiver) = unsafe { client_pipe(pipe_client, true) }.unwrap();
        let file = std::fs::File::open(std::env::current_exe().unwrap()).unwrap();
        let handle = OwnedHandle::from(file);
        let mut attachments = client_sender.attachments();
        let value = attachments.attach(handle.as_raw_handle()).unwrap();
        attachments.finish();
        let received = server_receiver.duplicate_peer_handle(value).unwrap();
        drop(received);
    }

    #[tokio::test]
    async fn put_handle_on_generic_transport_reports_unsupported_instead_of_panicking() {
        let (stream, _) = crate::tests::duplex(64);
        let (sender, _) = super::super::generic_duplex(stream);
        let any = AnySender::Generic(sender);
        let mut encode = EncodeHandles::new(&any, 1);
        let file = std::fs::File::open(std::env::current_exe().unwrap()).unwrap();
        let handle = crate::handle::OsHandle::new(OwnedHandle::from(file));
        let err = encode.put_handle(&handle).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    }

    #[tokio::test]
    async fn duplicate_peer_handle_on_generic_transport_reports_unsupported_instead_of_panicking() {
        let (stream, _) = crate::tests::duplex(64);
        let (_, receiver) = super::super::generic_duplex(stream);
        let any = super::super::AnyReceiver::Generic(receiver);
        let err = any.duplicate_peer_handle(0).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn put_socket_on_generic_transport_reports_unsupported_instead_of_panicking() {
        let (stream, _) = crate::tests::duplex(64);
        let (sender, _) = super::super::generic_duplex(stream);
        let any = AnySender::Generic(sender);
        let mut encode = EncodeHandles::new(&any, 1);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let socket = crate::handle::OsSocket::new(OwnedSocket::from(listener));
        let err = encode.put_socket(&socket).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    }

    #[tokio::test]
    async fn reconstruct_socket_on_generic_transport_reports_invalid_data() {
        let (stream, _) = crate::tests::duplex(64);
        let (_, receiver) = super::super::generic_duplex(stream);
        let any = super::super::AnyReceiver::Generic(receiver);
        let err = any.reconstruct_socket(&[]).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }
}
