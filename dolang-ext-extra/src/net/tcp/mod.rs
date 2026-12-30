//! TCP connections and listeners.
//!
//! Sockets open in the interpreter process, so each function that opens one
//! consults the VFS context's network route first.

mod listener;
mod resolve;
mod stream;

use std::{cell::Cell, io, net::SocketAddr, time::Duration};

use dolang::runtime::{
    Result, Slot, State, Strand, Sym, Type,
    object::TypeBuilder,
    vm::{ModuleBuilder, Register},
};
use tokio::net;

pub use self::listener::claim_accepted;
pub use self::stream::open_tcp_stream;
use crate::net::{
    base::BaseStream,
    family::{Family, Types},
    global::Global,
    listener::{Accept, Accepted, Listener},
    sock_addr::create_sock_addr,
    socket::{self, SocketExtra, SocketFamily},
    stream::Stream,
};

/// TCP, as `net` exposes it.
pub(crate) struct TcpFamily;

impl Family for TcpFamily {
    const MODULE: &'static str = "net";
    const STREAM: &'static str = "TcpStream";
    const LISTENER: &'static str = "TcpListener";
    type Stream = net::TcpStream;
    type Listener = net::TcpListener;
    type Address = SocketAddr;
    type Peer = SocketAddr;
    type Bound = ();
    type Extra = SocketExtra<Self>;

    fn types<'a, 'v>(global: &'a Global<'v>) -> &'a Types<'v, Self> {
        &global.tcp.types
    }

    fn extra(stream: &Self::Stream, peer: SocketAddr) -> io::Result<SocketExtra<Self>> {
        SocketExtra::new(stream, peer)
    }

    fn stream_members<'v, 'a>(
        builder: TypeBuilder<'v, 'a, Stream<Self>>,
    ) -> TypeBuilder<'v, 'a, Stream<Self>> {
        stream::members(socket::stream_members(builder))
    }

    fn listener_members<'v, 'a>(
        builder: TypeBuilder<'v, 'a, Listener<Self>>,
    ) -> TypeBuilder<'v, 'a, Listener<Self>> {
        socket::listener_members(builder)
    }

    fn accepted_members<'v, 'a>(
        builder: TypeBuilder<'v, 'a, Accepted<Self>>,
    ) -> TypeBuilder<'v, 'a, Accepted<Self>> {
        socket::accepted_members(builder)
    }
}

impl SocketFamily for TcpFamily {
    type Addr = SocketAddr;
    /// The keepalive idle time last set, since not every system reports it.
    type Options = Cell<Option<Duration>>;

    fn local_addr(stream: &net::TcpStream) -> io::Result<SocketAddr> {
        stream.local_addr()
    }

    fn create_addr<'v, 's>(
        strand: &mut Strand<'v, 's>,
        addr: &SocketAddr,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        create_sock_addr(strand, *addr, out);
        Ok(())
    }
}

impl Accept for net::TcpListener {
    type Stream = net::TcpStream;
    type Peer = SocketAddr;

    async fn accept(&self) -> io::Result<(net::TcpStream, SocketAddr)> {
        // Unlike `poll_accept`, which wakes only its latest caller, this wakes
        // every strand waiting on the listener.
        self.accept().await
    }
}

pub(crate) struct Tcp<'v> {
    types: Types<'v, TcpFamily>,
    syms: Syms<'v>,
}

struct Syms<'v> {
    host: Sym<'v, 'v>,
    port: Sym<'v, 'v>,
    backlog: Sym<'v, 'v>,
    reuse: Sym<'v, 'v>,
    v6_only: Sym<'v, 'v>,
    interval: Sym<'v, 'v>,
}

impl<'v> Tcp<'v> {
    pub(crate) fn new(builder: &mut Register<'v>, base: Type<'v, BaseStream>) -> Self {
        Self {
            types: Types::new(builder, Some(base)),
            syms: Syms {
                host: builder.sym("host"),
                port: builder.sym("port"),
                backlog: builder.sym("backlog"),
                reuse: builder.sym("reuse"),
                v6_only: builder.sym("v6_only"),
                interval: builder.sym("interval"),
            },
        }
    }
}

pub(crate) fn configure<'v, 'a>(
    module: ModuleBuilder<'v, 'a>,
    global: State<'v, Global<'v>>,
) -> ModuleBuilder<'v, 'a> {
    let module = module
        .value("TcpStream", global.tcp.types.stream)
        .value("TcpListener", global.tcp.types.listener)
        .value("Accepted", global.tcp.types.accepted);
    let module = resolve::configure(module, global);
    let module = stream::configure(module, global);
    listener::configure(module, global)
}
