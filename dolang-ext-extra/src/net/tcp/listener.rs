//! Binding TCP listeners, and claiming their connections from Rust.

use std::{
    io,
    net::{Ipv4Addr, SocketAddr},
};

use dolang::runtime::{
    AllocExt as _, Error, Result, Slot, State, Strand, Value, io::IoResultExt as _, unpack,
    vm::ModuleBuilder, with_instance,
};
use socket2::SockRef;
use tokio::net;

use super::{
    TcpFamily,
    resolve::{Endpoint, resolve_error},
};
use crate::net::{
    global::{Global, Tag},
    listener::{self, value_to_backlog},
    require_network,
    sock_addr::value_to_port,
};

/// Claims the connection of a Do `net.Accepted`, returning `Ok(None)` if it
/// was already closed (before claiming) and `StateError` if it was already
/// claimed. When `Some`, the caller owns the connection.
pub fn claim_accepted<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: &Value<'v>,
) -> Result<'v, 's, Option<(net::TcpStream, SocketAddr)>> {
    let global = strand.force_state::<Tag>();
    let Some(accepted) = global.tcp.types.accepted.cast(value) else {
        return Err(Error::type_error(strand, "expected net.Accepted"));
    };
    with_instance!(strand, accepted, |accepted| {
        let annex = accepted.annex();
        Ok(annex
            .claim_optional(strand)?
            .map(|stream| (stream, annex.peer)))
    })
}

/// How to bind a listener.
struct Options {
    backlog: u32,
    reuse: bool,
    v6_only: bool,
}

fn bind(addr: SocketAddr, options: &Options) -> io::Result<net::TcpListener> {
    let socket = if addr.is_ipv4() {
        net::TcpSocket::new_v4()?
    } else {
        let socket = net::TcpSocket::new_v6()?;
        SockRef::from(&socket).set_only_v6(options.v6_only)?;
        socket
    };
    // On Windows the option would let another process take the port, and what it
    // does elsewhere is the default there.
    if cfg!(unix) {
        socket.set_reuseaddr(options.reuse)?;
    }
    socket.bind(addr)?;
    socket.listen(options.backlog)
}

/// Binds the first of `addrs` that works.
fn bind_any(addrs: Vec<SocketAddr>, options: &Options) -> io::Result<net::TcpListener> {
    let mut first = None;
    for addr in addrs {
        match bind(addr, options) {
            Ok(listener) => return Ok(listener),
            Err(error) => {
                first.get_or_insert(error);
            }
        }
    }
    Err(first.expect("there is an address"))
}

fn flag<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: Option<Slot<'v, '_>>,
    default: bool,
    name: &str,
) -> Result<'v, 's, bool> {
    let Some(value) = value else {
        return Ok(default);
    };
    value
        .as_bool(strand)
        .ok_or_else(|| Error::type_error(strand, format!("{name}: expected Bool")))
}

pub(super) fn configure<'v, 'a>(
    module: ModuleBuilder<'v, 'a>,
    global: State<'v, Global<'v>>,
) -> ModuleBuilder<'v, 'a> {
    let syms = &global.tcp.syms;
    let (host, port, backlog) = (syms.host, syms.port, syms.backlog);
    let (reuse, v6_only) = (syms.reuse, syms.v6_only);
    module.function("listen", async move |strand, args, out| {
        unpack!(strand, args => ?block, ?:host, ?:port, ?:backlog, ?:reuse, ?:v6_only);
        let port = match port {
            Some(port) => value_to_port(strand, &port)?,
            None => 0,
        };
        let endpoint = match host {
            Some(host) => Endpoint::new(strand, global, &host, port)?,
            None => Endpoint::from_ip(Ipv4Addr::LOCALHOST.into(), port),
        };
        let backlog = value_to_backlog(strand, backlog)?;
        let options = Options {
            backlog,
            reuse: flag(strand, reuse, true, "reuse")?,
            v6_only: flag(strand, v6_only, false, "v6_only")?,
        };
        require_network(strand)?;
        let addrs = match endpoint.resolve().await {
            Ok(addrs) => addrs,
            Err(error) => return Err(resolve_error(strand, global, error)),
        };
        let listener = bind_any(addrs, &options).into_do_io(strand)?;
        let address = listener.local_addr().into_do_io(strand)?;
        listener::open::<TcpFamily>(strand, global, listener, address, (), block.as_deref(), out)
            .await
    })
}
