//! Listeners for every kind of connection, and the connections they accept but
//! nothing claims yet.

use std::{
    cell::RefCell,
    io,
    marker::PhantomData,
    mem,
    rc::{Rc, Weak},
};

use dolang::runtime::{
    AllocExt as _, Error, Instance, Object, Result, Slot, State, Strand, Value, call,
    io::IoResultExt as _, object::TypeBuilder, unpack, value::TypeObject, with_slots,
};
use tokio::sync::watch;

use crate::net::{family::Family, global::Global, stream};

/// Connections the system may hold for a listener by default.
const BACKLOG: u32 = 1024;

/// Something that accepts connections, registered with the reactor.
pub(crate) trait Accept: 'static {
    type Stream;
    type Peer;

    /// Accepts a connection. Several calls may wait at once.
    async fn accept(&self) -> io::Result<(Self::Stream, Self::Peer)>;

    /// Frees what the listener holds, for one that can't when it is dropped.
    /// Every call to `accept` has been dropped or is about to be.
    async fn stop(&self) {}
}

/// An accepted connection's progress.
enum Unclaimed<S> {
    Open(S),
    Claimed,
    /// `close` or the listener closed it.
    Closed,
}

/// An accepted connection, until something claims or closes it.
type Pending<S> = RefCell<Unclaimed<S>>;

impl<S> Unclaimed<S> {
    /// Takes the connection, or says why there is none.
    fn claim(&mut self) -> std::result::Result<S, &'static str> {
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
struct Shared<F: Family> {
    /// The socket, while the listener accepts. An accept holds its own
    /// reference, so none borrows the cell while it waits.
    listener: RefCell<Option<Rc<F::Listener>>>,
    address: F::Address,
    /// Held while the listener accepts, and dropped to clean up after it.
    bound: RefCell<Option<F::Bound>>,
    /// Turns true when the listener stops, to end the accepts in progress.
    stopped: watch::Sender<bool>,
    /// The connections that may still be unclaimed.
    pending: RefCell<Vec<Weak<Pending<F::Stream>>>>,
}

impl<F: Family> Shared<F> {
    /// Ends the accepts in progress and returns what they accepted from, unless
    /// that happened before.
    fn end(&self) -> Option<Rc<F::Listener>> {
        self.bound.take();
        let listener = self.listener.take();
        self.stopped.send_replace(true);
        listener
    }

    async fn shutdown(&self) {
        if let Some(listener) = self.end() {
            listener.stop().await;
        }
    }

    async fn close(&self) {
        self.close_pending();
        self.shutdown().await;
    }

    fn close_pending(&self) {
        for pending in self.pending.take() {
            if let Some(pending) = pending.upgrade() {
                pending.borrow_mut().close();
            }
        }
    }

    /// Accepts a connection, or returns `None` once the listener stops.
    async fn accept(&self) -> io::Result<Option<(F::Stream, F::Peer)>> {
        let mut stopped = self.stopped.subscribe();
        loop {
            let Some(listener) = self.listener.borrow().clone() else {
                return Ok(None);
            };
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

    fn track(&self, pending: &Rc<Pending<F::Stream>>) {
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

/// The native type of a family's listeners, such as `net.TcpListener`.
pub(crate) struct Listener<F>(PhantomData<F>);

pub(crate) struct ListenerAnnex<'v, F: Family> {
    global: State<'v, Global<'v>>,
    shared: Rc<Shared<F>>,
}

impl<F: Family> ListenerAnnex<'_, F> {
    pub(crate) fn address(&self) -> &F::Address {
        &self.shared.address
    }
}

/// Accepts a connection into `out`, returning whether there was one.
async fn accept<'v, 's, F: Family>(
    this: Instance<'v, '_, Listener<F>>,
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
    F::types(&global).accepted.create_with_annex(
        strand,
        Accepted(PhantomData),
        AcceptedAnnex {
            global,
            pending,
            peer,
        },
        out,
    );
    Ok(true)
}

impl<'v, F: Family> Object<'v> for Listener<F> {
    const NAME: &'v str = F::LISTENER;
    const MODULE: &'v str = F::MODULE;
    type Annex = ListenerAnnex<'v, F>;
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        let builder = builder
            .supertype(TypeObject::Iter)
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
                let shared = this.annex().shared.clone();
                shared.shutdown().await;
                Ok(())
            })
            .method("close", async move |this, strand, args, _out| {
                unpack!(strand, args =>);
                let shared = this.annex().shared.clone();
                shared.close().await;
                Ok(())
            });
        F::listener_members(builder)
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

/// The native type of the connections a family's listeners accept.
pub(crate) struct Accepted<F>(PhantomData<F>);

pub(crate) struct AcceptedAnnex<'v, F: Family> {
    global: State<'v, Global<'v>>,
    pending: Rc<Pending<F::Stream>>,
    pub(crate) peer: F::Peer,
}

impl<F: Family> AcceptedAnnex<'_, F> {
    pub(crate) fn claim<'v, 's>(&self, strand: &mut Strand<'v, 's>) -> Result<'v, 's, F::Stream> {
        let claimed = self.pending.borrow_mut().claim();
        claimed.map_err(|reason| Error::state_error(strand, reason))
    }

    /// Claims the connection, returning `Ok(None)` if it was already closed,
    /// and `StateError` if it was already claimed.
    pub(crate) fn claim_optional<'v, 's>(
        &self,
        strand: &mut Strand<'v, 's>,
    ) -> Result<'v, 's, Option<F::Stream>> {
        let mut pending = self.pending.borrow_mut();
        match mem::replace(&mut *pending, Unclaimed::Claimed) {
            Unclaimed::Open(stream) => Ok(Some(stream)),
            Unclaimed::Closed => Ok(None),
            Unclaimed::Claimed => Err(Error::state_error(strand, "connection already claimed")),
        }
    }
}

impl<'v, F: Family> Object<'v> for Accepted<F> {
    const NAME: &'v str = "Accepted";
    const MODULE: &'v str = F::MODULE;
    type Annex = AcceptedAnnex<'v, F>;
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        let builder = builder
            .method("with", async move |this, strand, args, out| {
                unpack!(strand, args => block);
                let (global, peer) = (this.annex().global, this.annex().peer.clone());
                let stream = this.annex().claim(strand)?;
                stream::open::<F>(strand, global, stream, peer, Some(&block), out).await
            })
            .method("close", async move |this, strand, args, _out| {
                unpack!(strand, args =>);
                this.annex().pending.borrow_mut().close();
                Ok(())
            });
        F::accepted_members(builder)
    }
}

/// Converts a `backlog:` argument.
pub(crate) fn value_to_backlog<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: Option<Slot<'v, '_>>,
) -> Result<'v, 's, u32> {
    let Some(value) = value else {
        return Ok(BACKLOG);
    };
    value
        .as_int(strand)
        .and_then(|backlog| i32::try_from(backlog).ok())
        .and_then(|backlog| u32::try_from(backlog).ok())
        .ok_or_else(|| Error::value(strand, "backlog out of range"))
}

/// Stores a listener object over `listener`, or, with a block, runs the block
/// with it and closes it afterward.
pub(crate) async fn open<'v, 's, F: Family>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, Global<'v>>,
    listener: F::Listener,
    address: F::Address,
    bound: F::Bound,
    block: Option<&Value<'v>>,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let shared = Rc::new(Shared::<F> {
        listener: RefCell::new(Some(Rc::new(listener))),
        address,
        bound: RefCell::new(Some(bound)),
        stopped: watch::Sender::new(false),
        pending: RefCell::default(),
    });
    let annex = ListenerAnnex {
        global,
        shared: shared.clone(),
    };
    let ty = F::types(&global).listener;
    let Some(block) = block else {
        ty.create_with_annex(strand, Listener(PhantomData), annex, out);
        return Ok(());
    };
    // Closes the listener even if the strand is dropped inside the block.
    let _close = CloseOnDrop(&shared);
    with_slots!(strand, |mut handle| {
        ty.create_with_annex(strand, Listener(PhantomData), annex, &mut handle);
        let res = call!(strand, block, &handle, out);
        shared.close().await;
        res
    })
}

struct CloseOnDrop<'a, F: Family>(&'a Shared<F>);

impl<F: Family> Drop for CloseOnDrop<'_, F> {
    fn drop(&mut self) {
        self.0.end();
        self.0.close_pending();
    }
}
