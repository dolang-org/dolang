//! Listeners, and the connections they accept but nothing claims yet.

use std::{
    cell::RefCell,
    io, mem,
    net::{Ipv4Addr, SocketAddr},
    rc::{Rc, Weak},
};

use dolang::runtime::{
    AllocExt as _, Error, Instance, Object, Result, Slot, State, Strand, Value, call,
    io::IoResultExt as _, object::TypeBuilder, unpack, value::TypeObject, vm::ModuleBuilder,
    with_instance, with_slots,
};
use socket2::SockRef;
use tokio::{net, sync::watch};

use super::{
    require_network,
    resolve::{Endpoint, resolve_error},
    stream,
};
use crate::{
    global::{Global, Tag},
    sock_addr::{create_sock_addr, value_to_port},
};

/// Connections the system may hold for a listener by default.
const BACKLOG: u32 = 1024;

/// An accepted connection's progress.
enum Unclaimed {
    Open(net::TcpStream),
    Claimed,
    /// `close` or the listener closed it.
    Closed,
}

/// An accepted connection, until something claims or closes it.
type Pending = RefCell<Unclaimed>;

impl Unclaimed {
    /// Takes the connection, or says why there is none.
    fn claim(&mut self) -> std::result::Result<net::TcpStream, &'static str> {
        match mem::replace(self, Unclaimed::Claimed) {
            Unclaimed::Open(stream) => Ok(stream),
            Unclaimed::Claimed => Err("connection already claimed"),
            Unclaimed::Closed => {
                *self = Unclaimed::Closed;
                Err("connection closed")
            }
        }
    }

    /// Closes an unclaimed connection; a claimed one stays claimed.
    fn close(&mut self) {
        if let Unclaimed::Open(_) = self {
            *self = Unclaimed::Closed;
        }
    }
}

/// A listener's state, shared with the accepts in progress.
struct Shared {
    /// The socket, while the listener accepts. An accept holds its own
    /// reference, so none borrows the cell while it waits.
    listener: RefCell<Option<Rc<net::TcpListener>>>,
    address: SocketAddr,
    /// Turns true when the listener stops, to end the accepts in progress.
    stopped: watch::Sender<bool>,
    /// The connections that may still be unclaimed.
    pending: RefCell<Vec<Weak<Pending>>>,
}

impl Shared {
    fn shutdown(&self) {
        self.listener.take();
        self.stopped.send_replace(true);
    }

    fn close(&self) {
        self.shutdown();
        for pending in self.pending.take() {
            if let Some(pending) = pending.upgrade() {
                pending.borrow_mut().close();
            }
        }
    }

    /// Accepts a connection, or returns `None` once the listener stops.
    async fn accept(&self) -> io::Result<Option<(net::TcpStream, SocketAddr)>> {
        let mut stopped = self.stopped.subscribe();
        loop {
            let Some(listener) = self.listener.borrow().clone() else {
                return Ok(None);
            };
            // Unlike `poll_accept`, which wakes only its latest caller, `accept`
            // wakes every strand waiting on the listener.
            let accepted = tokio::select! {
                biased;
                _ = stopped.changed() => return Ok(None),
                accepted = listener.accept() => accepted,
            };
            match accepted {
                Ok(accepted) => return Ok(Some(accepted)),
                Err(error) if concerns_connection(&error) => {}
                Err(error) => return Err(error),
            }
        }
    }

    fn track(&self, pending: &Rc<Pending>) {
        let mut all = self.pending.borrow_mut();
        // Prune before the vector grows, so it stays bounded by the number of
        // live `Accepted`s.
        if all.len() == all.capacity() {
            all.retain(|pending| pending.strong_count() != 0);
        }
        all.push(Rc::downgrade(pending));
    }
}

/// Whether an accept failed only for the connection being accepted. Linux
/// reports that connection's pending network errors from `accept`.
fn concerns_connection(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::Interrupted
            | io::ErrorKind::HostUnreachable
            | io::ErrorKind::NetworkUnreachable
            | io::ErrorKind::NetworkDown
            | io::ErrorKind::TimedOut
    )
}

pub(crate) struct TcpListener;

pub(crate) struct TcpListenerAnnex<'v> {
    global: State<'v, Global<'v>>,
    shared: Rc<Shared>,
}

/// Accepts a connection into `out`, returning whether there was one.
async fn accept<'v, 's>(
    this: Instance<'v, '_, TcpListener>,
    strand: &mut Strand<'v, 's>,
    out: Slot<'v, '_>,
) -> Result<'v, 's, bool> {
    let global = this.annex().global;
    let shared = this.annex().shared.clone();
    let Some((stream, peer)) = shared.accept().await.into_do_io(strand)? else {
        return Ok(false);
    };
    let pending = Rc::new(RefCell::new(Unclaimed::Open(stream)));
    shared.track(&pending);
    global.tcp.accepted.create_with_annex(
        strand,
        Accepted,
        AcceptedAnnex {
            global,
            pending,
            peer,
        },
        out,
    );
    Ok(true)
}

impl<'v> Object<'v> for TcpListener {
    const NAME: &'v str = "TcpListener";
    const MODULE: &'v str = "net";
    type Annex = TcpListenerAnnex<'v>;
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .supertype(TypeObject::Iter)
            .get("address", |this, strand, out| {
                create_sock_addr(strand, this.annex().shared.address, out);
                Ok(())
            })
            .method("accept", async move |this, strand, args, out| {
                unpack!(strand, args =>);
                if !accept(this, strand, out).await? {
                    return Err(Error::state_error(strand, "listener stopped"));
                }
                Ok(())
            })
            // `accept` and `next` wait on the socket together, so calls need
            // not take turns
            .method("locked", async move |this, strand, args, out| {
                unpack!(strand, args =>);
                strand.store(out, this);
                Ok(())
            })
            .method("shutdown", async move |this, strand, args, _out| {
                unpack!(strand, args =>);
                this.annex().shared.shutdown();
                Ok(())
            })
            .method("close", async move |this, strand, args, _out| {
                unpack!(strand, args =>);
                this.annex().shared.close();
                Ok(())
            })
    }

    async fn iter<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        strand.store(out, this);
        Ok(())
    }

    async fn next<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, bool> {
        accept(this, strand, out).await
    }
}

pub(crate) struct Accepted;

pub(crate) struct AcceptedAnnex<'v> {
    global: State<'v, Global<'v>>,
    pending: Rc<Pending>,
    peer: SocketAddr,
}

impl AcceptedAnnex<'_> {
    fn claim<'v, 's>(&self, strand: &mut Strand<'v, 's>) -> Result<'v, 's, net::TcpStream> {
        let claimed = self.pending.borrow_mut().claim();
        claimed.map_err(|reason| Error::state_error(strand, reason))
    }
}

/// Claims the connection of a Do `net.Accepted`, as its `with` method does, and
/// returns it with its peer's address. The caller owns the connection.
pub fn claim_accepted<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: &Value<'v>,
) -> Result<'v, 's, (net::TcpStream, SocketAddr)> {
    let global = strand.force_state::<Tag>();
    let Some(accepted) = global.tcp.accepted.cast(value) else {
        return Err(Error::type_error(strand, "expected net.Accepted"));
    };
    with_instance!(strand, accepted, |accepted| {
        let annex = accepted.annex();
        Ok((annex.claim(strand)?, annex.peer))
    })
}

impl<'v> Object<'v> for Accepted {
    const NAME: &'v str = "Accepted";
    const MODULE: &'v str = "net";
    type Annex = AcceptedAnnex<'v>;
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .get("peer", |this, strand, out| {
                create_sock_addr(strand, this.annex().peer, out);
                Ok(())
            })
            .method("with", async move |this, strand, args, out| {
                unpack!(strand, args => block);
                let (global, peer) = (this.annex().global, this.annex().peer);
                let stream = this.annex().claim(strand)?;
                stream::open(strand, global, stream, peer, Some(&block), out).await
            })
            .method("close", async move |this, strand, args, _out| {
                unpack!(strand, args =>);
                this.annex().pending.borrow_mut().close();
                Ok(())
            })
    }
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
        let backlog = match backlog {
            Some(backlog) => backlog
                .as_int(strand)
                .and_then(|backlog| i32::try_from(backlog).ok())
                .and_then(|backlog| u32::try_from(backlog).ok())
                .ok_or_else(|| Error::value(strand, "backlog out of range"))?,
            None => BACKLOG,
        };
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
        let shared = Rc::new(Shared {
            listener: RefCell::new(Some(Rc::new(listener))),
            address,
            stopped: watch::Sender::new(false),
            pending: RefCell::default(),
        });
        let annex = TcpListenerAnnex {
            global,
            shared: shared.clone(),
        };
        let ty = global.tcp.listener;
        let Some(block) = block else {
            ty.create_with_annex(strand, TcpListener, annex, out);
            return Ok(());
        };
        with_slots!(strand, |mut handle| {
            ty.create_with_annex(strand, TcpListener, annex, &mut handle);
            let res = call!(strand, block, &handle, out);
            shared.close();
            res
        })
    })
}
