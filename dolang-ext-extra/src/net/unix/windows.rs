//! Unix sockets on Windows, which Tokio doesn't support yet. A Tokio
//! `TcpStream` drives them, since it never looks at the address family of a
//! socket it is given. That goes for listeners too: a `TcpListener` would fail
//! to convert the peer's address and drop the connection.

use std::{
    io::{self, IoSlice},
    mem::MaybeUninit,
    os::windows::io::{AsRawSocket as _, FromRawSocket as _, IntoRawSocket as _},
    ptr,
    task::{Context, Poll},
};

use socket2::{SockAddr, SockRef, Socket};
use tokio::{io::Interest, net::TcpStream};
use windows_sys::Win32::Networking::WinSock::{
    SIO_AF_UNIX_GETPEERPID, SOCKADDR_UN, SOCKET, WSAENOBUFS, WSAIoctl,
};

use super::{addr::Name, cred::CredAnnex};
use crate::net::{listener::Accept, socket::SocketTransport, stream::Transport};

fn register(socket: Socket) -> io::Result<TcpStream> {
    // SAFETY: the socket is valid, and its owner gives it up.
    let socket = unsafe { std::net::TcpStream::from_raw_socket(socket.into_raw_socket()) };
    TcpStream::from_std(socket)
}

pub(crate) struct UnixStream(TcpStream);

pub(crate) struct UnixListener(TcpStream);

pub(super) fn stream(socket: Socket) -> io::Result<UnixStream> {
    register(socket).map(UnixStream)
}

pub(super) fn listener(socket: Socket) -> io::Result<UnixListener> {
    register(socket).map(UnixListener)
}

impl UnixStream {
    pub(super) async fn writable(&self) -> io::Result<()> {
        self.0.writable().await
    }
}

impl Transport for UnixStream {
    fn poll_read_ready(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.0.poll_read_ready(cx)
    }

    fn poll_write_ready(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.0.poll_write_ready(cx)
    }

    fn try_recv(&self, buf: &mut [MaybeUninit<u8>]) -> io::Result<usize> {
        self.0.try_recv(buf)
    }

    fn try_write_vectored(&self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        self.0.try_write_vectored(bufs)
    }
}

impl SocketTransport for UnixStream {
    fn sock_ref(&self) -> SockRef<'_> {
        SockRef::from(&self.0)
    }
}

impl Accept for UnixListener {
    type Stream = UnixStream;
    type Peer = Name;

    async fn accept(&self) -> io::Result<(UnixStream, Name)> {
        let accept = || SockRef::from(&self.0).accept();
        let (socket, peer) = self.0.async_io(Interest::READABLE, accept).await?;
        socket.set_nonblocking(true)?;
        Ok((stream(socket)?, name(&peer)))
    }
}

/// The name in an address the system filled in. An unnamed socket's path is
/// empty.
pub(super) fn name(addr: &SockAddr) -> Name {
    if !addr.is_unix() {
        return Name::Unnamed;
    }
    // SAFETY: the address is a `SOCKADDR_UN`, in storage large enough for any
    // address and zeroed past what the system wrote.
    let addr = unsafe { &*addr.as_ptr().cast::<SOCKADDR_UN>() };
    let path: Vec<u8> = addr
        .sun_path
        .iter()
        .map(|&byte| byte as u8)
        .take_while(|&byte| byte != 0)
        .collect();
    if path.is_empty() {
        Name::Unnamed
    } else {
        Name::Path(String::from_utf8_lossy(&path).into_owned().into())
    }
}

pub(super) fn peer_cred(stream: &UnixStream) -> io::Result<CredAnnex> {
    let (mut pid, mut written) = (0u32, 0u32);
    // SAFETY: the socket is open, and the output is a live `u32` of the size
    // given.
    let status = unsafe {
        WSAIoctl(
            stream.0.as_raw_socket() as SOCKET,
            SIO_AF_UNIX_GETPEERPID,
            ptr::null(),
            0,
            (&raw mut pid).cast(),
            size_of::<u32>() as u32,
            &mut written,
            ptr::null_mut(),
            None,
        )
    };
    if status != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(CredAnnex {
        pid: Some(pid),
        ..CredAnnex::default()
    })
}

/// Whether a failed connect goes on in the background.
pub(super) fn is_connecting(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::WouldBlock
}

/// Whether a connect failed only because the listener's backlog is full.
pub(super) fn is_backlog_full(error: &io::Error) -> bool {
    error.raw_os_error() == Some(WSAENOBUFS)
}
