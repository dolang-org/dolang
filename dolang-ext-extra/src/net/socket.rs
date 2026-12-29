//! What sockets of every kind have beyond other connections: addresses for both
//! ends, and a sending side that closes by itself.

use std::{
    io::{self, IoSlice},
    mem::MaybeUninit,
    net::Shutdown,
    task::{Context, Poll},
};

use dolang::runtime::{Result, Slot, Strand, io::IoResultExt as _, object::TypeBuilder, unpack};
use socket2::SockRef;
use tokio::{io::Interest, net};

use crate::net::{
    family::Family,
    listener::{Accepted, Listener},
    stream::{Stream, Transport},
};

/// A connected socket.
pub(crate) trait SocketTransport: Transport {
    fn sock_ref(&self) -> SockRef<'_>;
}

/// Implements [`SocketTransport`] for a Tokio stream.
macro_rules! tokio_transport {
    ($ty:ty) => {
        impl Transport for $ty {
            fn poll_read_ready(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                self.poll_read_ready(cx)
            }

            fn poll_write_ready(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                self.poll_write_ready(cx)
            }

            fn try_recv(&self, buf: &mut [MaybeUninit<u8>]) -> io::Result<usize> {
                self.try_io(Interest::READABLE, || SockRef::from(self).recv(buf))
            }

            fn try_write_vectored(&self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
                self.try_write_vectored(bufs)
            }
        }

        impl SocketTransport for $ty {
            fn sock_ref(&self) -> SockRef<'_> {
                SockRef::from(self)
            }
        }
    };
}

tokio_transport!(net::TcpStream);
#[cfg(unix)]
tokio_transport!(net::UnixStream);

/// A kind of socket.
pub(crate) trait SocketFamily:
    Family<Stream: SocketTransport, Address = Self::Addr, Peer = Self::Addr, Extra = SocketExtra<Self>>
{
    type Addr: Clone + 'static;
    /// State for the members only this family's streams have.
    type Options: Default + 'static;

    fn local_addr(stream: &Self::Stream) -> io::Result<Self::Addr>;

    fn create_addr<'v, 's>(
        strand: &mut Strand<'v, 's>,
        addr: &Self::Addr,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()>;
}

/// What a socket's stream object holds beside the socket.
pub(crate) struct SocketExtra<F: SocketFamily> {
    local: F::Addr,
    peer: F::Addr,
    pub(crate) options: F::Options,
}

impl<F: SocketFamily> SocketExtra<F> {
    pub(crate) fn new(stream: &F::Stream, peer: F::Addr) -> io::Result<Self> {
        Ok(Self {
            local: F::local_addr(stream)?,
            peer,
            options: F::Options::default(),
        })
    }
}

/// Adds the members every socket's stream has.
pub(crate) fn stream_members<'v, 'a, F: SocketFamily>(
    builder: TypeBuilder<'v, 'a, Stream<F>>,
) -> TypeBuilder<'v, 'a, Stream<F>> {
    builder
        .get("local", |this, strand, out| {
            F::create_addr(strand, &this.annex().extra.local, out)
        })
        .get("peer", |this, strand, out| {
            F::create_addr(strand, &this.annex().extra.peer, out)
        })
        .method("shutdown_write", async move |this, strand, args, _out| {
            unpack!(strand, args =>);
            let mut writer = this.annex().writer.clone();
            async {
                writer.lock().await?.0.end_write(|stream| {
                    match stream.sock_ref().shutdown(Shutdown::Write) {
                        // The connection already broke, so there is nothing to
                        // end.
                        Err(error) if error.kind() == io::ErrorKind::NotConnected => Ok(()),
                        res => res,
                    }
                })
            }
            .await
            .into_do_io(strand)
        })
}

/// Adds the members every socket's listener has.
pub(crate) fn listener_members<'v, 'a, F: SocketFamily>(
    builder: TypeBuilder<'v, 'a, Listener<F>>,
) -> TypeBuilder<'v, 'a, Listener<F>> {
    builder.get("address", |this, strand, out| {
        F::create_addr(strand, this.annex().address(), out)
    })
}

/// Adds the members every accepted socket has.
pub(crate) fn accepted_members<'v, 'a, F: SocketFamily>(
    builder: TypeBuilder<'v, 'a, Accepted<F>>,
) -> TypeBuilder<'v, 'a, Accepted<F>> {
    builder.get("peer", |this, strand, out| {
        F::create_addr(strand, &this.annex().peer, out)
    })
}
