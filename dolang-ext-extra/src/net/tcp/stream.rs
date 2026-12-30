//! TCP connections: opening them, waiting for a port, and the members only a
//! `net.TcpStream` has.

use std::{io, net::SocketAddr, pin::pin, time::Duration};

use dolang::runtime::{
    AllocExt as _, Error, Result, Slot, State, Strand, Value, io::IoResultExt as _,
    object::TypeBuilder, unpack, value::Nil, vm::ModuleBuilder,
};
use dolang_ext_core::time::{coerce_duration, duration};
use futures::{StreamExt as _, stream::FuturesUnordered};
use socket2::{SockRef, TcpKeepalive};
use tokio::{
    net,
    time::{sleep, timeout},
};

use super::{
    TcpFamily,
    resolve::{Endpoint, resolve_error},
};
use crate::net::{
    global::{Global, Tag},
    require_network,
    stream::{self, Stream},
};

/// How long a connection attempt runs alone before the next address is tried
/// beside it, as RFC 8305 recommends.
const ATTEMPT_DELAY: Duration = Duration::from_millis(250);

/// How long `wait_port` leaves one round of attempts unanswered.
const WAIT_ATTEMPT: Duration = Duration::from_secs(5);

/// Time between `wait_port`'s rounds by default.
const WAIT_INTERVAL: Duration = Duration::from_secs(1);

/// Orders addresses so that families alternate, starting with the first
/// address's own.
fn interleave(addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    let first_v4 = addrs.first().is_some_and(SocketAddr::is_ipv4);
    let (first, second): (Vec<_>, Vec<_>) = addrs
        .into_iter()
        .partition(|addr| addr.is_ipv4() == first_v4);
    let mut second = second.into_iter();
    let mut ordered = Vec::new();
    for addr in first {
        ordered.push(addr);
        ordered.extend(second.next());
    }
    ordered.extend(second);
    ordered
}

/// Connects to whichever address answers first. A failure carries each
/// attempt's error, in the order they failed.
async fn connect_any(
    addrs: Vec<SocketAddr>,
) -> std::result::Result<net::TcpStream, Vec<io::Error>> {
    let mut addrs = interleave(addrs).into_iter().peekable();
    let mut attempts = FuturesUnordered::new();
    let mut errors = Vec::new();
    loop {
        if let Some(addr) = addrs.next() {
            attempts.push(net::TcpStream::connect(addr));
        } else if attempts.is_empty() {
            return Err(errors);
        }
        let more = addrs.peek().is_some();
        tokio::select! {
            Some(res) = attempts.next() => match res {
                Ok(stream) => return Ok(stream),
                Err(error) => errors.push(error),
            },
            () = sleep(ATTEMPT_DELAY), if more => {}
        }
    }
}

/// Whether a failed attempt may succeed once the host or its service is up.
fn is_transient(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::HostUnreachable
            | io::ErrorKind::NetworkUnreachable
            | io::ErrorKind::NetworkDown
            | io::ErrorKind::TimedOut
    )
}

/// Adds the options only TCP has.
pub(super) fn members<'v, 'a>(
    builder: TypeBuilder<'v, 'a, Stream<TcpFamily>>,
) -> TypeBuilder<'v, 'a, Stream<TcpFamily>> {
    builder
        .get("nodelay", |this, strand, out| {
            let nodelay = this.annex().socket.with(net::TcpStream::nodelay);
            let nodelay = nodelay.into_do_io(strand)?;
            strand.store(out, nodelay);
            Ok(())
        })
        .set("nodelay", |this, strand, value| {
            let Some(nodelay) = value.as_bool(strand) else {
                return Err(Error::type_error(strand, "expected Bool"));
            };
            let set = this
                .annex()
                .socket
                .with(|stream| stream.set_nodelay(nodelay));
            set.into_do_io(strand)
        })
        .get("keepalive", |this, strand, out| {
            match this.annex().extra.options.get() {
                Some(idle) => duration(strand, idle, out),
                None => {
                    strand.store(out, Nil);
                    Ok(())
                }
            }
        })
        .set("keepalive", |this, strand, value| {
            let idle = if value.is_nil() {
                None
            } else {
                let idle = coerce_duration(strand, &value, "keepalive")?;
                if idle < Duration::from_secs(1) {
                    return Err(Error::value(strand, "keepalive is under one second"));
                }
                Some(idle)
            };
            let annex = this.annex();
            let set = annex.socket.with(|stream| {
                let socket = SockRef::from(stream);
                match idle {
                    Some(idle) => socket.set_tcp_keepalive(&TcpKeepalive::new().with_time(idle)),
                    None => socket.set_keepalive(false),
                }
            });
            set.into_do_io(strand)?;
            annex.extra.options.set(idle);
            Ok(())
        })
        .method("reset", async move |this, strand, args, _out| {
            unpack!(strand, args =>);
            let Some(stream) = this.annex().socket.take() else {
                return Ok(());
            };
            let res = SockRef::from(&stream).set_linger(Some(Duration::ZERO));
            drop(stream);
            res.into_do_io(strand)
        })
}

/// Wraps an owned `tokio::net::TcpStream` into a Do `net.TcpStream`, or, with
/// a block, runs the block with it and closes it afterward.
pub async fn open_tcp_stream<'v, 's>(
    strand: &mut Strand<'v, 's>,
    stream: net::TcpStream,
    peer: SocketAddr,
    block: Option<&Value<'v>>,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let global = strand.force_state::<Tag>();
    stream::open::<TcpFamily>(strand, global, stream, peer, block, out).await
}

/// One round of `wait_port`: whether the port accepted a connection. An error
/// is one that waiting won't fix.
async fn probe(endpoint: &Endpoint) -> io::Result<bool> {
    let Ok(addrs) = endpoint.resolve().await else {
        return Ok(false);
    };
    match connect_any(addrs).await {
        Ok(_) => Ok(true),
        Err(errors) if errors.iter().any(is_transient) => Ok(false),
        Err(mut errors) => Err(errors.swap_remove(0)),
    }
}

pub(super) fn configure<'v, 'a>(
    module: ModuleBuilder<'v, 'a>,
    global: State<'v, Global<'v>>,
) -> ModuleBuilder<'v, 'a> {
    let interval = global.tcp.syms.interval;
    module
        .function("connect", async move |strand, args, out| {
            unpack!(strand, args => host, ?port, ?block);
            let (endpoint, rest) = Endpoint::from_args(strand, global, &host, port)?;
            let block = match (rest, block) {
                (Some(_), Some(_)) => return Err(Error::unexpected_positional(strand, 2)),
                (rest, block) => rest.or(block),
            };
            require_network(strand)?;
            let addrs = match endpoint.resolve().await {
                Ok(addrs) => addrs,
                Err(error) => return Err(resolve_error(strand, global, error)),
            };
            let connected = connect_any(addrs)
                .await
                .map_err(|mut errors| errors.swap_remove(0));
            let stream = connected.into_do_io(strand)?;
            let peer = stream.peer_addr().into_do_io(strand)?;
            stream::open::<TcpFamily>(strand, global, stream, peer, block.as_deref(), out).await
        })
        .function("wait_port", async move |strand, args, _out| {
            unpack!(strand, args => host, ?port, ?:interval);
            let (endpoint, rest) = Endpoint::from_args(strand, global, &host, port)?;
            if rest.is_some() {
                return Err(Error::unexpected_positional(strand, 1));
            }
            let interval = match interval {
                Some(interval) => coerce_duration(strand, &interval, "interval")?,
                None => WAIT_INTERVAL,
            };
            require_network(strand)?;
            loop {
                let probe = pin!(probe(&endpoint));
                if let Ok(res) = timeout(WAIT_ATTEMPT, probe).await
                    && res.into_do_io(strand)?
                {
                    return Ok(());
                }
                sleep(interval).await;
            }
        })
}
