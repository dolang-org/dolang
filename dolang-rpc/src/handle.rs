//! Native operating-system handles and sockets attached directly to RPC messages.
//!
//! [`OsHandle`] transfers a file descriptor (Unix) or handle (Windows) as a message attachment.
//! [`OsSocket`] transfers a socket descriptor (Unix) or Winsock socket (Windows) as a message
//! attachment. Both require a supported direct-handle transport.

use std::{cell::Cell, fmt, io};

#[cfg(unix)]
use std::os::fd::{AsFd, OwnedFd};

#[cfg(windows)]
use std::os::windows::io::{AsHandle, AsSocket, OwnedHandle, OwnedSocket};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// The platform's default owned native handle type.
#[cfg(unix)]
pub type DefaultHandle = OwnedFd;

/// The platform's default owned native handle type.
#[cfg(windows)]
pub type DefaultHandle = std::os::windows::io::OwnedHandle;

/// The platform's default owned native socket type.
#[cfg(unix)]
pub type DefaultSocket = OwnedFd;

/// The platform's default owned native socket type.
#[cfg(windows)]
pub type DefaultSocket = std::os::windows::io::OwnedSocket;

/// Supplies native handles, sockets, and opaques encountered during serialization.
pub(crate) trait PutHandle {
    #[cfg(unix)]
    fn put_handle(&mut self, handle: &dyn ErasedHandle) -> io::Result<u32>;
    #[cfg(windows)]
    fn put_handle(&mut self, handle: &dyn ErasedHandle) -> io::Result<usize>;
    #[cfg(unix)]
    fn put_socket(&mut self, socket: &dyn ErasedSocket) -> io::Result<u32>;
    #[cfg(windows)]
    fn put_socket(&mut self, socket: &dyn ErasedSocket) -> io::Result<Vec<u8>>;
    /// Records a session opaque encountered during serialization, returning
    /// its wire `(owner, id)`.
    fn put_opaque(&mut self, opaque: &crate::session::Inner) -> io::Result<(u8, u64)>;
}

pub(crate) trait ErasedHandle {
    #[cfg(unix)]
    fn steal_handle(&self) -> Option<OwnedFd>;
    #[cfg(windows)]
    fn steal_handle(&self) -> Option<OwnedHandle>;
}

pub(crate) trait ErasedSocket {
    #[cfg(unix)]
    fn steal_socket(&self) -> Option<OwnedFd>;
    #[cfg(windows)]
    fn steal_socket(&self) -> Option<OwnedSocket>;
}

/// Consumes native handles, sockets, and opaques encountered during deserialization.
pub(crate) trait TakeHandle {
    #[cfg(unix)]
    fn take_handle(&mut self, index: u32) -> io::Result<OwnedFd>;
    #[cfg(windows)]
    fn take_handle(&mut self, value: usize) -> io::Result<OwnedHandle>;
    #[cfg(unix)]
    fn take_socket(&mut self, index: u32) -> io::Result<OwnedFd>;
    #[cfg(windows)]
    fn take_socket(&mut self, info: &[u8]) -> io::Result<OwnedSocket>;

    fn finish(&mut self) -> io::Result<()> {
        Ok(())
    }
    /// Resolves an arriving wire `(owner, id)` in a position declared to hold
    /// a [`Gift`](crate::session::Gift) against the receiving session.
    fn take_gift(&mut self, owner: u8, id: u64) -> io::Result<crate::session::Inner>;

    /// Resolves an arriving wire `(owner, id)` in a position declared to hold
    /// a [`Cite`](crate::session::Cite) against the receiving session.
    ///
    /// `marker` is the [`TypeId`](std::any::TypeId) of the marker type the
    /// wire position declares, which the session checks against its own
    /// registration for the id.
    fn take_cite(
        &mut self,
        owner: u8,
        id: u64,
        marker: std::any::TypeId,
    ) -> io::Result<crate::session::Inner>;
}

/// A native operating system handle attachment.
///
/// Only compatible with the [`Builder`](crate::Builder) Unix-socket constructors on Unix or
/// named-pipe constructors on Windows. Serializing it over a generic byte stream fails the call
/// with [`Error::UnsupportedCapability`](crate::Error::UnsupportedCapability).
///
/// # Panics
///
/// Serializing or deserializing outside an active RPC session panics.
pub struct OsHandle<T = DefaultHandle>(Cell<Option<T>>);

impl<T> fmt::Debug for OsHandle<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("OsHandle(..)")
    }
}

impl<T> OsHandle<T> {
    /// Wraps a native handle-like value for message attachment.
    pub fn new(value: T) -> Self {
        Self(Cell::new(Some(value)))
    }

    /// Returns the wrapped value.
    ///
    /// # Panics
    ///
    /// Panics if successful serialization already consumed the handle.
    pub fn into_inner(self) -> T {
        self.0
            .into_inner()
            .expect("operating-system handle was already consumed")
    }
}

impl<T> From<T> for OsHandle<T> {
    fn from(value: T) -> Self {
        Self::new(value)
    }
}

#[cfg(unix)]
impl<T: AsFd + Into<OwnedFd>> ErasedHandle for OsHandle<T> {
    fn steal_handle(&self) -> Option<OwnedFd> {
        self.0.take().map(Into::into)
    }
}

#[cfg(unix)]
impl<T: AsFd + Into<OwnedFd>> Serialize for OsHandle<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        crate::serde::serialize_handle(self, serializer)
    }
}

#[cfg(unix)]
impl<'de, T: From<OwnedFd>> Deserialize<'de> for OsHandle<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        crate::serde::deserialize_handle(deserializer).map(|handle| OsHandle::new(T::from(handle)))
    }
}

#[cfg(windows)]
impl<T: AsHandle + Into<OwnedHandle>> ErasedHandle for OsHandle<T> {
    fn steal_handle(&self) -> Option<OwnedHandle> {
        self.0.take().map(Into::into)
    }
}

#[cfg(windows)]
impl<T: AsHandle + Into<OwnedHandle>> Serialize for OsHandle<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        crate::serde::serialize_handle(self, serializer)
    }
}

#[cfg(windows)]
impl<'de, T: From<OwnedHandle>> Deserialize<'de> for OsHandle<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        crate::serde::deserialize_handle(deserializer).map(|handle| OsHandle::new(T::from(handle)))
    }
}

/// A native operating-system socket attachment.
///
/// Only compatible with the [`Builder`](crate::Builder) Unix-socket constructors on Unix or
/// named-pipe constructors on Windows. Serializing it over a generic byte stream fails the call
/// with [`Error::UnsupportedCapability`](crate::Error::UnsupportedCapability).
///
/// On Unix, sockets are transferred over `SCM_RIGHTS` alongside [`OsHandle`]. On Windows, sockets
/// are duplicated by the sender via `WSADuplicateSocketW` and reconstructed by the receiver via
/// `WSASocketW` with `WSA_FLAG_OVERLAPPED | WSA_FLAG_NO_HANDLE_INHERIT`.
///
/// # Windows caveats
///
/// - `WSADuplicateSocketW` must be called by the socket's owner and internally opens the peer
///   process with `PROCESS_DUP_HANDLE`. Server-to-client transfer works in privilege-separated
///   deployments, while client-to-server transfer is best-effort and will fail with an access
///   error if the client cannot open the server with `PROCESS_DUP_HANDLE`.
/// - Transfer sockets before registering them with an I/O completion port (such as Tokio's
///   reactor), or ensure no overlapped I/O is in flight.
///
/// # Panics
///
/// Serializing or deserializing outside an active RPC session panics.
pub struct OsSocket<T = DefaultSocket>(Cell<Option<T>>);

impl<T> fmt::Debug for OsSocket<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("OsSocket(..)")
    }
}

impl<T> OsSocket<T> {
    /// Wraps a native socket-like value for message attachment.
    pub fn new(value: T) -> Self {
        Self(Cell::new(Some(value)))
    }

    /// Returns the wrapped value.
    ///
    /// # Panics
    ///
    /// Panics if successful serialization already consumed the socket.
    pub fn into_inner(self) -> T {
        self.0
            .into_inner()
            .expect("operating-system socket was already consumed")
    }
}

impl<T> From<T> for OsSocket<T> {
    fn from(value: T) -> Self {
        Self::new(value)
    }
}

#[cfg(unix)]
impl<T: AsFd + Into<OwnedFd>> ErasedSocket for OsSocket<T> {
    fn steal_socket(&self) -> Option<OwnedFd> {
        self.0.take().map(Into::into)
    }
}

#[cfg(unix)]
impl<T: AsFd + Into<OwnedFd>> Serialize for OsSocket<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        crate::serde::serialize_socket(self, serializer)
    }
}

#[cfg(unix)]
impl<'de, T: From<OwnedFd>> Deserialize<'de> for OsSocket<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        crate::serde::deserialize_socket(deserializer).map(|socket| OsSocket::new(T::from(socket)))
    }
}

#[cfg(windows)]
impl<T: AsSocket + Into<OwnedSocket>> ErasedSocket for OsSocket<T> {
    fn steal_socket(&self) -> Option<OwnedSocket> {
        self.0.take().map(Into::into)
    }
}

#[cfg(windows)]
impl<T: AsSocket + Into<OwnedSocket>> Serialize for OsSocket<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        crate::serde::serialize_socket(self, serializer)
    }
}

#[cfg(windows)]
impl<'de, T: From<OwnedSocket>> Deserialize<'de> for OsSocket<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        crate::serde::deserialize_socket(deserializer).map(|socket| OsSocket::new(T::from(socket)))
    }
}
