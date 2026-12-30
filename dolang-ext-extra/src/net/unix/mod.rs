//! Unix domain sockets, as the `net.unix` module.
//!
//! A socket's path names it on the interpreter's host, like the rest of the
//! network, whatever filesystem the VFS context has.

mod addr;
mod cred;
mod open;
#[cfg(unix)]
#[path = "tokio.rs"]
mod sys;
#[cfg(windows)]
#[path = "windows.rs"]
mod sys;

use std::io;

use dolang::runtime::{
    Result, Slot, State, Strand, Sym, Type,
    io::IoResultExt as _,
    object::TypeBuilder,
    unpack,
    vm::{ModuleBuilder, Register},
};

use self::{
    addr::{Addr, Name},
    cred::Cred,
    open::Bound,
};
use crate::net::{
    base::BaseStream,
    family::{Family, Types},
    global::Global,
    listener::{self, Accepted, Listener, value_to_backlog},
    require_network,
    socket::{self, SocketExtra, SocketFamily, SocketTransport as _},
    stream::{self, Stream},
};

/// Unix sockets, as `net.unix` exposes them.
pub(crate) struct UnixFamily;

impl Family for UnixFamily {
    const MODULE: &'static str = "net.unix";
    const STREAM: &'static str = "Stream";
    const LISTENER: &'static str = "Listener";
    type Stream = sys::UnixStream;
    type Listener = sys::UnixListener;
    type Address = Name;
    type Peer = Name;
    type Bound = Bound;
    type Extra = SocketExtra<Self>;

    fn types<'a, 'v>(global: &'a Global<'v>) -> &'a Types<'v, Self> {
        &global.unix.types
    }

    fn extra(stream: &Self::Stream, peer: Name) -> io::Result<SocketExtra<Self>> {
        SocketExtra::new(stream, peer)
    }

    fn stream_members<'v, 'a>(
        builder: TypeBuilder<'v, 'a, Stream<Self>>,
    ) -> TypeBuilder<'v, 'a, Stream<Self>> {
        socket::stream_members(builder).get("peer_cred", |this, strand, out| {
            let cred = this.annex().socket.with(sys::peer_cred);
            let cred = cred.into_do_io(strand)?;
            cred::create(strand, cred, out);
            Ok(())
        })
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

impl SocketFamily for UnixFamily {
    type Addr = Name;
    type Options = ();

    fn local_addr(stream: &sys::UnixStream) -> io::Result<Name> {
        Ok(sys::name(&stream.sock_ref().local_addr()?))
    }

    fn create_addr<'v, 's>(
        strand: &mut Strand<'v, 's>,
        addr: &Name,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        addr::create(strand, addr.clone(), out);
        Ok(())
    }
}

pub(crate) struct Unix<'v> {
    types: Types<'v, UnixFamily>,
    addr: Type<'v, Addr>,
    cred: Type<'v, Cred>,
    syms: Syms<'v>,
}

struct Syms<'v> {
    name: Sym<'v, 'v>,
    backlog: Sym<'v, 'v>,
}

impl<'v> Unix<'v> {
    pub(crate) fn new(builder: &mut Register<'v>, base: Type<'v, BaseStream>) -> Self {
        Self {
            types: Types::new(builder, Some(base)),
            addr: builder.register_type(),
            cred: builder.register_type(),
            syms: Syms {
                name: builder.sym("name"),
                backlog: builder.sym("backlog"),
            },
        }
    }
}

pub(crate) fn configure<'v, 'a>(
    module: ModuleBuilder<'v, 'a>,
    global: State<'v, Global<'v>>,
) -> ModuleBuilder<'v, 'a> {
    let backlog = global.unix.syms.backlog;
    module
        .value("Stream", global.unix.types.stream)
        .value("Listener", global.unix.types.listener)
        .value("Accepted", global.unix.types.accepted)
        .value("Addr", global.unix.addr)
        .value("Cred", global.unix.cred)
        .function("connect", async move |strand, args, out| {
            unpack!(strand, args => addr, ?block);
            let name = addr::coerce(strand, global, &addr)?;
            require_network(strand)?;
            let name = name.resolve(strand)?;
            let stream = open::connect(&name).await.into_do_io(strand)?;
            stream::open::<UnixFamily>(strand, global, stream, name, block.as_deref(), out).await
        })
        .function("listen", async move |strand, args, out| {
            unpack!(strand, args => addr, ?block, ?:backlog);
            let name = addr::coerce(strand, global, &addr)?;
            let backlog = value_to_backlog(strand, backlog)?;
            require_network(strand)?;
            let name = name.resolve(strand)?;
            let (listener, bound) = open::listen(&name, backlog).into_do_io(strand)?;
            let block = block.as_deref();
            listener::open::<UnixFamily>(strand, global, listener, name, bound, block, out).await
        })
}
