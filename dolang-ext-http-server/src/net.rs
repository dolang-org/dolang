//! The listener and the connections it accepts but nothing serves yet. This
//! half knows nothing of HTTP, so a socket API can replace it.

use std::{
    cell::RefCell,
    io, mem,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    rc::{Rc, Weak},
};

use dolang::runtime::{
    AllocExt as _, Error, Object, Result, Slot, State, Strand, call,
    io::IoResultExt as _,
    object::{Instance, TypeBuilder},
    unpack,
    value::TypeObject,
    vm::ModuleBuilder,
    with_slots,
};
use dolang_ext_net::{cast_ip_addr, create_sock_addr};
use dolang_ext_url::create_url;
use tokio::{
    net::{TcpListener, TcpStream},
    sync::watch,
};

use crate::{
    conn::Phase,
    global::{Global, Tag},
    server,
};

/// What `listen` binds to.
enum Host {
    Addr(IpAddr),
    Name(String),
}

/// An accepted stream's progress.
enum Unserved {
    /// Nothing has served or closed it yet.
    Open(TcpStream),
    /// `serve` took it.
    Served,
    /// `close` or the listener closed it.
    Closed,
}

/// An accepted stream, until something serves or closes it.
type Pending = RefCell<Unserved>;

impl Unserved {
    /// Takes the stream for `serve`, or says why there is none.
    fn claim(&mut self) -> std::result::Result<TcpStream, &'static str> {
        match self {
            Unserved::Open(_) => {}
            Unserved::Served => return Err("connection already served"),
            // The listener closed it first, or `close` did.
            Unserved::Closed => return Err("connection closed"),
        }
        let Unserved::Open(stream) = mem::replace(self, Unserved::Served) else {
            unreachable!()
        };
        Ok(stream)
    }
}

/// Closes an unserved stream; a served one stays served.
fn close_pending(pending: &Pending) {
    let mut pending = pending.borrow_mut();
    if let Unserved::Open(_) = *pending {
        *pending = Unserved::Closed;
    }
}

/// A listener's state, shared with what it accepted.
pub(crate) struct Shared {
    /// The socket, while the listener accepts. Accepts hold their own
    /// reference, so none borrows the cell while it waits.
    listener: RefCell<Option<Rc<TcpListener>>>,
    address: SocketAddr,
    phase: watch::Sender<Phase>,
    /// The accepted streams that may still be unserved.
    pending: RefCell<Vec<Weak<Pending>>>,
}

impl Shared {
    /// A receiver of the listener's phase, for a served connection.
    pub(crate) fn phase(&self) -> watch::Receiver<Phase> {
        self.phase.subscribe()
    }

    fn shutdown(&self) {
        self.listener.take();
        self.phase.send_if_modified(|phase| {
            let open = *phase == Phase::Open;
            if open {
                *phase = Phase::Stopping;
            }
            open
        });
    }

    fn close(&self) {
        self.listener.take();
        self.phase.send_replace(Phase::Closed);
        for pending in self.pending.take() {
            if let Some(pending) = pending.upgrade() {
                close_pending(&pending);
            }
        }
    }

    /// Accepts a connection, or returns `None` once the listener stops.
    /// Errors that concern only the connection being accepted are skipped.
    async fn accept(&self) -> io::Result<Option<(TcpStream, SocketAddr)>> {
        let mut phase = self.phase.subscribe();
        loop {
            if *phase.borrow_and_update() != Phase::Open {
                return Ok(None);
            }
            let Some(listener) = self.listener.borrow().clone() else {
                return Ok(None);
            };
            // Unlike `poll_accept`, which wakes only its latest caller, `accept`
            // wakes every strand waiting on the listener.
            let accepted = tokio::select! {
                biased;
                _ = phase.changed() => continue,
                accepted = listener.accept() => accepted,
            };
            match accepted {
                Ok(accepted) => return Ok(Some(accepted)),
                Err(err) => match err.kind() {
                    io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::Interrupted => {}
                    _ => return Err(err),
                },
            }
        }
    }
}

pub(crate) struct Listener;

pub(crate) struct ListenerAnnex<'v> {
    global: State<'v, Global<'v>>,
    shared: Rc<Shared>,
}

/// Accepts a connection into `out`, returning whether there was one.
async fn accept<'v, 's>(
    this: Instance<'v, '_, Listener>,
    strand: &mut Strand<'v, 's>,
    out: Slot<'v, '_>,
) -> Result<'v, 's, bool> {
    let annex = this.annex();
    let shared = annex.shared.clone();
    let Some((stream, peer)) = shared.accept().await.into_do_io(strand)? else {
        return Ok(false);
    };
    let pending = Rc::new(RefCell::new(Unserved::Open(stream)));
    {
        let mut all = shared.pending.borrow_mut();
        // Prune before the vector grows, so it stays bounded by the number
        // of live `Accepted`s.
        if all.len() == all.capacity() {
            all.retain(|pending| pending.strong_count() != 0);
        }
        all.push(Rc::downgrade(&pending));
    }
    annex.global.types.accepted.create_with_annex(
        strand,
        Accepted,
        AcceptedAnnex {
            global: annex.global,
            shared,
            pending,
            peer,
        },
        out,
    );
    Ok(true)
}

impl<'v> Object<'v> for Listener {
    const NAME: &'v str = "Listener";
    const MODULE: &'v str = "http.server";
    type Annex = ListenerAnnex<'v>;
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .supertype(TypeObject::Iter)
            .get("url", |this, strand, out| {
                // A wildcard address can't be connected to, so the URL names
                // the loopback address of its family.
                let mut address = this.annex().shared.address;
                if address.ip().is_unspecified() {
                    address.set_ip(match address.ip() {
                        IpAddr::V4(_) => Ipv4Addr::LOCALHOST.into(),
                        IpAddr::V6(_) => Ipv6Addr::LOCALHOST.into(),
                    });
                }
                let url = url::Url::parse(&format!("http://{address}"))
                    .map_err(|err| Error::runtime(strand, err))?;
                create_url(strand, url, out);
                Ok(())
            })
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
    shared: Rc<Shared>,
    pending: Rc<Pending>,
    peer: SocketAddr,
}

impl<'v> Object<'v> for Accepted {
    const NAME: &'v str = "Accepted";
    const MODULE: &'v str = "http.server";
    type Annex = AcceptedAnnex<'v>;
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .get("peer", |this, strand, out| {
                create_sock_addr(strand, this.annex().peer, out);
                Ok(())
            })
            .method("serve", async move |this, strand, args, out| {
                unpack!(strand, args => block);
                let annex = this.annex();
                let claimed = annex.pending.borrow_mut().claim();
                let stream = claimed.map_err(|reason| Error::state_error(strand, reason))?;
                server::serve(strand, annex.global, stream, &annex.shared, &block, out).await
            })
            .method("close", async move |this, strand, args, _out| {
                unpack!(strand, args =>);
                close_pending(&this.annex().pending);
                Ok(())
            })
    }
}

pub(crate) fn configure<'v, 'a>(
    module: ModuleBuilder<'v, 'a>,
    global: State<'v, Global<'v>>,
) -> ModuleBuilder<'v, 'a> {
    let host = global.syms.host;
    let port = global.syms.port;
    module
        .value("Listener", global.types.listener)
        .value("Accepted", global.types.accepted)
        .function("listen", async move |strand, args, mut out| {
            unpack!(strand, args => ?block, ?:host, ?:port);
            let global = strand.state::<Tag>();
            // An address binds as given; a string may be a name to resolve.
            let host = match host {
                Some(host) => match cast_ip_addr(strand, &host) {
                    Some(addr) => Host::Addr(addr),
                    None => Host::Name(host.to_string(strand)?),
                },
                None => Host::Addr(Ipv4Addr::LOCALHOST.into()),
            };
            let port = match port {
                Some(port) => port
                    .as_int(strand)
                    .and_then(|port| u16::try_from(port).ok())
                    .ok_or_else(|| Error::value(strand, "port out of range"))?,
                None => 0,
            };
            if tokio::runtime::Handle::try_current().is_err() {
                return Err(Error::runtime(
                    strand,
                    "http.server requires a tokio runtime",
                ));
            }
            dolang_ext_shell::require_host_network(strand)?;
            let listener = match &host {
                Host::Addr(addr) => TcpListener::bind((*addr, port)).await,
                Host::Name(name) => TcpListener::bind((name.as_str(), port)).await,
            }
            .into_do_io(strand)?;
            let address = listener.local_addr().into_do_io(strand)?;
            let shared = Rc::new(Shared {
                listener: RefCell::new(Some(Rc::new(listener))),
                address,
                phase: watch::Sender::new(Phase::Open),
                pending: RefCell::default(),
            });
            let annex = ListenerAnnex {
                global,
                shared: shared.clone(),
            };
            let Some(block) = block else {
                global
                    .types
                    .listener
                    .create_with_annex(strand, Listener, annex, out);
                return Ok(());
            };
            with_slots!(strand, |mut handle| {
                global
                    .types
                    .listener
                    .create_with_annex(strand, Listener, annex, &mut handle);
                let res = call!(strand, block, &handle, &mut out);
                shared.close();
                res
            })
        })
}
