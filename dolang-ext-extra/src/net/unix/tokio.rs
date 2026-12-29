//! Unix sockets where Tokio has them.

use std::{
    io,
    os::{fd::OwnedFd, unix::net},
};

use socket2::{SockAddr, Socket};
pub(crate) use tokio::net::{UnixListener, UnixStream};

use super::{addr::Name, cred::CredAnnex};
use crate::net::listener::Accept;

pub(super) fn stream(socket: Socket) -> io::Result<UnixStream> {
    UnixStream::from_std(net::UnixStream::from(OwnedFd::from(socket)))
}

pub(super) fn listener(socket: Socket) -> io::Result<UnixListener> {
    UnixListener::from_std(net::UnixListener::from(OwnedFd::from(socket)))
}

impl Accept for UnixListener {
    type Stream = UnixStream;
    type Peer = Name;

    async fn accept(&self) -> io::Result<(UnixStream, Name)> {
        let (stream, peer) = self.accept().await?;
        if let Some(path) = peer.as_pathname() {
            return Ok((stream, Name::Path(path.into())));
        }
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if let Some(name) = peer.as_abstract_name() {
            return Ok((stream, Name::Abstract(name.into())));
        }
        Ok((stream, Name::Unnamed))
    }
}

/// The name in an address the system filled in.
pub(super) fn name(addr: &SockAddr) -> Name {
    if let Some(path) = addr.as_pathname() {
        Name::Path(path.into())
    } else if let Some(name) = addr.as_abstract_namespace() {
        Name::Abstract(name.into())
    } else {
        Name::Unnamed
    }
}

pub(super) fn peer_cred(stream: &UnixStream) -> io::Result<CredAnnex> {
    let cred = stream.peer_cred()?;
    Ok(CredAnnex {
        uid: Some(cred.uid()),
        gid: Some(cred.gid()),
        // Zero stands for a process this one's PID namespace can't see.
        pid: cred
            .pid()
            .and_then(|pid| u32::try_from(pid).ok())
            .filter(|&pid| pid != 0),
    })
}

/// Whether a failed connect goes on in the background.
pub(super) fn is_connecting(error: &io::Error) -> bool {
    error.raw_os_error() == Some(nix::errno::Errno::EINPROGRESS as i32)
}

/// Whether a connect failed only because the listener's backlog is full. Linux
/// says so; elsewhere the connection is refused.
pub(super) fn is_backlog_full(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::WouldBlock
}
