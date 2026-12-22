//! TCP connections and listeners.
//!
//! Sockets open in the interpreter process, so each function that opens one
//! consults the VFS context's network route first.

mod listener;
mod resolve;
mod stream;

use dolang::runtime::{
    Error, Result, State, Strand, Sym, Type,
    vm::{ModuleBuilder, Register},
};

pub use self::listener::claim_accepted;
use self::{
    listener::{Accepted, TcpListener},
    stream::TcpStream,
};
use crate::global::Global;

pub(crate) struct Tcp<'v> {
    stream: Type<'v, TcpStream>,
    listener: Type<'v, TcpListener>,
    accepted: Type<'v, Accepted>,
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
    pub(crate) fn new(builder: &mut Register<'v>) -> Self {
        Self {
            stream: builder.register_type(),
            listener: builder.register_type(),
            accepted: builder.register_type(),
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
        .value("TcpStream", global.tcp.stream)
        .value("TcpListener", global.tcp.listener)
        .value("Accepted", global.tcp.accepted);
    let module = resolve::configure(module, global);
    let module = stream::configure(module, global);
    listener::configure(module, global)
}

/// Refuses to open a socket where none can be: outside the host's network, or
/// without the reactor that drives it.
fn require_network<'v, 's>(strand: &mut Strand<'v, 's>) -> Result<'v, 's, ()> {
    if tokio::runtime::Handle::try_current().is_err() {
        return Err(Error::runtime(strand, "net requires a tokio runtime"));
    }
    dolang_ext_shell::require_host_network(strand)
}
