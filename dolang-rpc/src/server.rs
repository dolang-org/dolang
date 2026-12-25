//! The handling side of a bound RPC session.
//!
//! [`Server::serve`] dispatches each incoming request to a handler
//! concurrently with the others, passing it a [`CallContext`] used to send
//! the response.

use std::{marker::PhantomData, sync::Arc};

use tokio::sync::{mpsc, oneshot};

use crate::{
    Caller, Error, Limits, Protocol,
    driver::{DrainSignal, DrainWatch, drain_signal},
    endpoint::{
        CallerInner, Outgoing, RecvControl, RecvDriver, ResponseSink, Role, SendDriver, Shared,
    },
    fragment::{self, ErrorCode, Kind},
    session::{Cite, Gift, InvalidOpaque, OpaqueGuard, OpaqueResource, Session},
    trailer::{SendShared, TrailerRecv, TrailerSend},
    transport,
    window::PayloadCharge,
};

/// A negotiated server endpoint that has not yet been bound to a [`Protocol`].
///
/// Inspect its negotiated application protocol, then consume it with
/// [`bind`](Unbound::bind) to obtain a [`Server`].
pub use crate::unbound::UnboundServer as Unbound;

/// A server endpoint for one connection.
///
/// Consume it with [`serve`](Self::serve) to dispatch requests from the peer.
pub struct Server<P: Protocol> {
    sender: transport::AnySender,
    receiver: transport::AnyReceiver,
    outgoing: mpsc::UnboundedSender<Outgoing<P::CallbackRequest, P::Response>>,
    outgoing_rx: mpsc::UnboundedReceiver<Outgoing<P::CallbackRequest, P::Response>>,
    /// The other end of `Shared::shutdown`, held until `serve` hands it to
    /// the receive driver.
    shutdown_rx: oneshot::Receiver<()>,
    /// Held until `serve` hands the two ends to the two drivers.
    drain: (DrainSignal, DrainWatch),
    shared: Arc<Shared>,
    caller: Arc<CallerInner<P::CallbackRequest, P::CallbackResponse>>,
    marker: PhantomData<fn() -> P>,
}

impl<P: Protocol> Server<P> {
    /// Builds a `Server` from an already-negotiated transport. Only reachable
    /// via [`Unbound::bind`] — `Server` has
    /// no public constructors of its own, so it's never possible to hold one
    /// that hasn't already completed `fragment::negotiate`, and `serve`
    /// never needs to negotiate itself.
    pub(crate) fn from_transport(
        sender: transport::AnySender,
        receiver: transport::AnyReceiver,
        limits: Limits,
    ) -> Self {
        let (outgoing, outgoing_rx) =
            mpsc::unbounded_channel::<Outgoing<P::CallbackRequest, P::Response>>();
        let (shutdown, shutdown_rx) = oneshot::channel();
        let session = Session::new(Box::new(outgoing.downgrade()));
        let shared = Arc::new(Shared::new(
            Role::Server,
            limits,
            session,
            Arc::new(outgoing.downgrade()),
            shutdown,
        ));
        let caller = Arc::new(CallerInner::new(
            Arc::new(outgoing.downgrade()),
            shared.clone(),
        ));
        Self {
            sender,
            receiver,
            outgoing,
            outgoing_rx,
            shutdown_rx,
            drain: drain_signal(),
            shared,
            caller,
            marker: PhantomData,
        }
    }

    /// Returns a cloneable handle for issuing server-initiated callbacks on
    /// this session.
    ///
    /// The handle may be cloned and used before or during
    /// [`serve`](Self::serve), including outside the scope of any
    /// client-initiated request.
    pub fn caller(&self) -> Caller<P::CallbackRequest, P::CallbackResponse> {
        Caller::new(self.caller.clone())
    }

    /// Serves requests until the peer disconnects, the session fails, or a
    /// handler requests graceful shutdown.
    ///
    /// The handler may be called concurrently for independent requests. Each
    /// invocation must consume its [`CallContext`] with [`CallContext::respond`]
    /// or [`CallContext::respond_with_trailer`]; dropping the context without
    /// responding reports a per-request error to the peer.
    pub async fn serve<H>(self, handler: H) -> Result<(), Error>
    where
        H: AsyncFn(
                CallContext<P::Response, Caller<P::CallbackRequest, P::CallbackResponse>>,
                P::Request,
            ) + Send
            + Sync
            + 'static,
    {
        let (drain_sig, drain_watch) = self.drain;
        let send = SendDriver::<P::CallbackRequest, P::Response, P::CallbackResponse>::new(
            self.sender,
            self.outgoing_rx,
            self.shared.clone(),
            self.caller.clone(),
            drain_watch,
        )
        .run();
        tokio::pin!(send);
        let recv = RecvDriver::<
            P::CallbackRequest,
            P::Response,
            P::Request,
            P::CallbackResponse,
            H,
            Caller<P::CallbackRequest, P::CallbackResponse>,
        >::new(
            self.receiver,
            self.outgoing,
            self.shared,
            self.caller.clone(),
            Some(handler),
            Caller::new(self.caller),
            RecvControl {
                shutdown: self.shutdown_rx,
                abort: None,
                drain: drain_sig,
            },
        )
        .run();
        tokio::pin!(recv);
        let result = tokio::select! {
            result = &mut recv => result,
            // A successful send-side exit is not the end of the connection.
            // In practice graceful mode keeps the driver alive until the
            // receiver ends, so this only covers the ordinary channel-close
            // path. A send failure is fatal immediately because no further
            // receive-side progress can repair it.
            result = &mut send => {
                result?;
                return match recv.await {
                    Err(Error::ConnectionClosed) => Ok(()),
                    result => result,
                };
            }
        };
        // The receive half ended first, so the session is failing or the peer
        // is gone. It published `Drain::Abrupt` on the way out; the send
        // driver flushes what it had already committed to the wire and
        // abandons anything still waiting on credit that can no longer
        // arrive. Dropping `recv` above also dropped its sender, so nothing
        // new can be queued behind it either.
        result.and(send.await)
    }
}

/// Request-scoped services supplied to a handler.
///
/// A context is not cloneable and must be consumed to send a response.
pub struct CallContext<R: 'static, C = ()> {
    id: u64,
    shared: Arc<Shared>,
    request_trailer: Option<TrailerRecv>,
    /// A strong sender, so a live handler keeps the writer's channel — and
    /// with it the connection — open until it has answered.
    outgoing: Arc<dyn ResponseSink<R>>,
    responded: bool,
    shutdown_on_respond: bool,
    /// This request's share of the payload quota, returned to the peer when
    /// this context is dropped — which is every path a call can end on,
    /// including a handler that never responds, one aborted by a peer
    /// cancellation, and one that panics.
    charge: Option<PayloadCharge>,
    caller: C,
}

impl<R: 'static, C> CallContext<R, C> {
    pub(crate) fn new(
        id: u64,
        shared: Arc<Shared>,
        request_trailer: Option<TrailerRecv>,
        outgoing: Arc<dyn ResponseSink<R>>,
        charge: PayloadCharge,
        caller: C,
    ) -> Self {
        Self {
            id,
            shared,
            request_trailer,
            outgoing,
            responded: false,
            shutdown_on_respond: false,
            charge: Some(charge),
            caller,
        }
    }

    /// Returns the caller handle associated with this session, when available.
    pub fn caller(&self) -> &C {
        &self.caller
    }

    /// Takes this request's raw-byte trailer, if present.
    ///
    /// The returned value implements [`AsyncRead`](futures::io::AsyncRead).
    /// Dropping it stops local consumption and immediately tells the peer to
    /// stop sending, as does responding while the context still holds it.
    ///
    /// Taken rather than borrowed, so a handler may keep reading after it
    /// has responded. Paired with
    /// [`respond_with_trailer`](Self::respond_with_trailer) that gives a
    /// duplex byte pipe over one call: each direction is an independent
    /// stream that ends when its own end says so, and the call itself is
    /// complete as soon as the response head goes out. Neither direction
    /// holds a call slot after that, so the pipes are bounded by trailer
    /// credit rather than by `max_concurrent_calls` — and, as with a socket,
    /// nothing ties the two halves together: closing one does not close the
    /// other, and a peer that vanishes is noticed through the transport.
    pub fn trailer(&mut self) -> Option<TrailerRecv> {
        self.request_trailer.take()
    }

    /// Returns this request's raw-byte trailer in manual-credit mode.
    ///
    /// The consumer then owes the peer an explicit
    /// [`TrailerRecv::release`](crate::trailer::TrailerRecv::release) for
    /// every chunk it finishes with, instead of credit being returned on
    /// read. Use this when the bytes are being handed somewhere slower than
    /// this process, so that the peer's send rate follows the real drain
    /// rate; read [`release`](crate::trailer::TrailerRecv::release) first,
    /// since manual mode moves a deadlock rule into calling code.
    ///
    /// The mode is fixed here rather than switchable afterwards, so a
    /// trailer cannot be half auto-credited and half not. Taken rather than
    /// borrowed, exactly as in [`trailer`](Self::trailer).
    pub fn trailer_manual_credit(&mut self) -> Option<TrailerRecv> {
        let mut trailer = self.request_trailer.take()?;
        trailer.set_manual_credit();
        Some(trailer)
    }

    /// Sends a response without a trailer and consumes this call context.
    ///
    /// A request trailer this context still holds is discarded; one already
    /// taken by [`trailer`](Self::trailer) is untouched and stays readable.
    pub fn respond(mut self, response: R) {
        drop(self.request_trailer.take());
        self.responded = true;
        self.shared.outstanding.lock().unwrap().remove(&self.id);
        self.outgoing
            .send_response(self.id, response, fragment::Trailer::None);
        self.finish_shutdown();
    }

    /// Sends a response head and returns a writer for its raw-byte trailer.
    ///
    /// Call [`TrailerSend::finish`](crate::trailer::TrailerSend::finish), or
    /// asynchronously shut down the returned writer, to commit the trailer.
    /// Dropping it without finishing aborts the trailer. A request trailer
    /// this context still holds is discarded; one already taken by
    /// [`trailer`](Self::trailer) is untouched, which is what makes the two
    /// directions a duplex pipe.
    pub fn respond_with_trailer(mut self, response: R) -> TrailerSend<()> {
        drop(self.request_trailer.take());
        let lane = self.shared.role.peer_lane();
        let shared = SendShared::new(
            Kind::Message,
            self.id,
            &self.shared.limits,
            self.shared.trailer_session[lane.index()].clone(),
        );
        self.responded = true;
        self.shared.outstanding.lock().unwrap().remove(&self.id);
        self.outgoing
            .send_response(self.id, response, fragment::Trailer::Stream(shared.clone()));
        self.finish_shutdown();
        TrailerSend::new(shared, ())
    }

    /// Returns this request's payload quota to the peer now, rather than when
    /// this context is dropped.
    ///
    /// The quota is charged for the whole call, so a handler that pends for a
    /// long time throttles the connection for as long as it pends — which is
    /// fine for the small payloads a long-poll usually carries, and is not
    /// for a large one. This is the escape hatch: finish with the request,
    /// drop whatever you decoded from it, then release. Nothing checks that
    /// you did the first two, and releasing while still holding the request's
    /// data merely makes the peer's accounting optimistic.
    ///
    /// Idempotent, and never required — dropping the context releases just
    /// the same.
    pub fn release_payload(&mut self) {
        self.charge = None;
    }

    /// Requests graceful shutdown after this handler sends its response.
    ///
    /// The server stops accepting requests once this context is consumed by
    /// [`respond`](Self::respond) or [`respond_with_trailer`](Self::respond_with_trailer),
    /// then lets already-running handlers finish.
    pub fn shutdown(&mut self) {
        self.shutdown_on_respond = true;
    }

    fn finish_shutdown(&self) {
        if self.shutdown_on_respond {
            self.shared.request_shutdown();
        }
    }

    /// Runs an operation that can observe request cancellation without dropping
    /// the handler itself.
    ///
    /// If the peer cancels while `operation` is running, its future is dropped
    /// and this method returns [`RequestCancelled`]. The handler regains the
    /// context and may perform cleanup or send an application-level response.
    /// Only one cancellation guard may be active at a time; nesting guards
    /// panics.
    pub async fn cancel_guard<T, F>(&mut self, operation: F) -> Result<T, RequestCancelled>
    where
        F: AsyncFnOnce(&mut CallContext<R, C>) -> T,
    {
        struct Reset {
            id: u64,
            shared: Arc<Shared>,
        }
        impl Drop for Reset {
            fn drop(&mut self) {
                if let Some(cancel) = self.shared.outstanding.lock().unwrap().get_mut(&self.id) {
                    cancel.signal = None;
                }
            }
        }
        let (signal, cancelled) = oneshot::channel();
        {
            let mut outstanding = self.shared.outstanding.lock().unwrap();
            let cancel = outstanding
                .get_mut(&self.id)
                .expect("call context is not registered");
            assert!(cancel.signal.is_none(), "cancel guard is already active");
            cancel.signal = Some(signal);
        }
        let _reset = Reset {
            id: self.id,
            shared: self.shared.clone(),
        };
        let future = operation(&mut *self);
        tokio::pin!(future);
        tokio::select! {
            value = &mut future => Ok(value),
            result = cancelled => match result { Ok(()) => Err(RequestCancelled), Err(_) => Ok(future.await) },
        }
    }

    /// Register an opqaue handle.
    ///
    /// The underlying resource will be automatically dropped when both of
    /// the following hold:
    /// - It is no longer referenced by the client, or the server has unregistered it
    /// - All oustanding [`OpaqueGuard`]s have been dropped
    ///
    /// # Panics
    ///
    /// If a different concrete type has already been registered under
    /// `T::Marker` on this session.
    pub fn register<T: OpaqueResource>(&self, value: T) -> Gift<T::Marker> {
        self.shared.session.register(value)
    }

    /// Acquires a guard an opaque handle citation.
    ///
    /// Returns [`InvalidOpaque`] if the resource was unregistered while the peer
    /// still held a reference to it.
    ///
    /// # Panics
    ///
    /// If the handle was minted by a different session.
    pub fn acquire<T: OpaqueResource>(
        &self,
        value: Cite<T::Marker>,
    ) -> Result<OpaqueGuard<T>, InvalidOpaque> {
        self.shared.session.acquire(value)
    }

    /// Unregisters an opaque handle
    ///
    /// If no outstanding [`OpaqueGuard`]s existed, the resource is returned
    /// directly; otherwise, `None` is returned and the resource will be
    /// dropped with the last `OpaqueGuard`.  In either case, subsequent
    /// uses of [`Self::acquire`] will fail.  If the handle has already
    /// been unregistered, returns [`InvalidOpaque`].
    ///
    /// # Panics
    ///
    /// If the handle was minted by a different session.
    pub fn unregister<T: OpaqueResource>(
        &self,
        value: Cite<T::Marker>,
    ) -> Result<Option<T>, InvalidOpaque> {
        self.shared.session.unregister::<T>(value)
    }

    /// Unregisters an opaque handle if not busy
    ///
    /// The recoverable counterpart of [`unregister`](Self::unregister): if
    /// outstanding [`OpaqueGuard`]s exist, the handle is not unregistered,
    /// which is signaled by a `None` return value.
    ///
    /// # Panics
    ///
    /// If the handle was minted by a different session, as with
    /// [`acquire`](Self::acquire).
    pub fn try_unregister<T: OpaqueResource>(
        &self,
        value: Cite<T::Marker>,
    ) -> Result<Option<T>, InvalidOpaque> {
        self.shared.session.try_unregister::<T>(value)
    }
}

impl<R: 'static, C> Drop for CallContext<R, C> {
    fn drop(&mut self) {
        if !self.responded {
            self.shared.outstanding.lock().unwrap().remove(&self.id);
            self.outgoing.send_error(self.id, ErrorCode::Cancelled);
        }
    }
}

/// Indicates that a guarded operation was interrupted by request cancellation.
#[derive(Clone, Copy, Debug, thiserror::Error)]
#[error("request cancelled")]
pub struct RequestCancelled;

#[cfg(test)]
mod tests {
    use std::{future, time::Duration};

    use bytes::Bytes;
    use tokio::task::JoinHandle;

    use crate::{fragment::Lane, session, window::PayloadBudget};

    use super::*;

    const APP_PROTOCOL: (&str, &[u16]) = ("test", &[1]);
    const FRAGMENT_SIZE: usize = 512;

    struct Test;

    impl Protocol for Test {
        type Request = u32;
        type Response = u32;
        type CallbackRequest = crate::Never;
        type CallbackResponse = crate::Never;
    }

    /// A peer that speaks the wire format directly, so a test can send what
    /// a real client's own accounting would never let it send.
    struct Peer {
        transport: transport::AnySender,
        scheduler: fragment::Scheduler,
        /// Unread: nothing these tests do makes the server say anything back.
        _receiver: transport::AnyReceiver,
    }

    impl Peer {
        /// Queues a whole request, small enough to arrive in one fragment
        /// and be dispatched the moment it lands.
        fn request(&mut self, id: u64, value: u32) {
            self.admit(Kind::Message, id, postcard::to_stdvec(&value).unwrap());
        }

        /// Queues a request far too large for one fragment, so it stays in
        /// the server's reassembler for as long as the test declines to send
        /// the rest of it. Its bytes are never decoded, so they need not be
        /// a valid request.
        fn partial_request(&mut self, id: u64) {
            self.admit(Kind::Message, id, vec![0; 64 * FRAGMENT_SIZE]);
        }

        /// Queues a server-lane message fragment (odd id), which only a
        /// server may originate.
        fn response(&mut self, id: u64) {
            assert_eq!(Lane::from_id(id), Lane::Server);
            self.admit(Kind::Message, id, postcard::to_stdvec(&0u32).unwrap());
        }

        fn admit(&mut self, kind: Kind, id: u64, payload: Vec<u8>) {
            self.scheduler.admit_message(
                kind,
                id,
                Bytes::from(payload),
                Default::default(),
                fragment::Trailer::None,
                session::Ledger::default(),
            );
        }

        /// Writes `count` fragments. The scheduler round-robins, so a count
        /// equal to the number of queued messages puts one fragment of each
        /// on the wire.
        async fn send(&mut self, count: usize) {
            for _ in 0..count {
                self.scheduler.advance(&mut self.transport).await.unwrap();
            }
        }
    }

    fn endpoint_pair() -> (
        (transport::AnySender, transport::AnyReceiver),
        (transport::AnySender, transport::AnyReceiver),
    ) {
        let (a_write, a_read) = crate::tests::duplex(4096);
        let (b_write, b_read) = crate::tests::duplex(4096);
        let (a_sender, _unused) = transport::generic_duplex(a_write);
        let (_unused, a_receiver) = transport::generic_duplex(b_read);
        let (b_sender, _unused) = transport::generic_duplex(b_write);
        let (_unused, b_receiver) = transport::generic_duplex(a_read);
        (
            (
                transport::AnySender::Generic(a_sender),
                transport::AnyReceiver::Generic(a_receiver),
            ),
            (
                transport::AnySender::Generic(b_sender),
                transport::AnyReceiver::Generic(b_receiver),
            ),
        )
    }

    /// Negotiates a real session, serves one end of it, and hands back the
    /// wire-level peer on the other.
    ///
    /// The handler never responds, so every call it is given stays
    /// outstanding until the session ends under it — which is what lets a
    /// test hold calls in one custodian while it fills the other.
    async fn hostile_session(
        max_concurrent_calls: usize,
    ) -> (
        Peer,
        JoinHandle<Result<(), Error>>,
        mpsc::UnboundedReceiver<()>,
    ) {
        hostile_session_with(Limits {
            forward: crate::LaneLimits {
                max_concurrent_calls,
                ..crate::LaneLimits::default()
            },
            max_fragment_size: FRAGMENT_SIZE,
            ..Limits::default()
        })
        .await
    }

    async fn hostile_session_with(
        limits: Limits,
    ) -> (
        Peer,
        JoinHandle<Result<(), Error>>,
        mpsc::UnboundedReceiver<()>,
    ) {
        let ((mut peer_sender, mut peer_receiver), (mut server_sender, mut server_receiver)) =
            endpoint_pair();
        let (peer, server) = tokio::join!(
            fragment::negotiate(
                &mut peer_sender,
                &mut peer_receiver,
                &limits,
                APP_PROTOCOL,
                None
            ),
            fragment::negotiate(
                &mut server_sender,
                &mut server_receiver,
                &limits,
                APP_PROTOCOL,
                None
            ),
        );
        let peer_limits = peer.unwrap().limits;
        let server =
            Server::<Test>::from_transport(server_sender, server_receiver, server.unwrap().limits);
        let (dispatched_tx, dispatched) = mpsc::unbounded_channel();
        let serve = tokio::spawn(server.serve(async move |_, _: u32| {
            let _ = dispatched_tx.send(());
            future::pending::<()>().await
        }));
        (
            Peer {
                transport: peer_sender,
                // An unbounded budget, so the peer can send what its
                // negotiated quota would have stopped it sending. That is
                // the whole point of this harness: the server's checks are
                // backstops against a peer that ignores what it agreed to,
                // and a peer that honoured it could never reach them.
                scheduler: fragment::Scheduler::new(
                    &peer_limits,
                    [
                        Arc::new(PayloadBudget::new(usize::MAX)),
                        Arc::new(PayloadBudget::new(usize::MAX)),
                    ],
                ),
                _receiver: peer_receiver,
            },
            serve,
            dispatched,
        )
    }

    /// A server that fails to notice a violation wedges rather than fails,
    /// and which await it wedges on depends on the violation, so the bound
    /// goes around the whole test.
    async fn bounded<F: Future>(test: F) -> F::Output {
        tokio::time::timeout(Duration::from_secs(5), test)
            .await
            .expect("the server should have refused the peer by now")
    }

    /// A call that has only started arriving is charged to the same budget
    /// as one already dispatched. The reassembler counting it separately
    /// would let a peer hold twice the limit — and twice the reassembly
    /// memory the limit exists to bound.
    ///
    /// Filling the budget exactly, and seeing the second call dispatched
    /// anyway, is also what pins the comparison at `>` rather than `>=`.
    #[tokio::test]
    async fn a_call_still_arriving_counts_against_dispatched_ones() {
        bounded(async {
            let (mut peer, serve, mut dispatched) = hostile_session(2).await;
            peer.request(2, 7);
            peer.send(1).await;
            dispatched.recv().await.unwrap();
            peer.request(4, 8);
            peer.send(1).await;
            dispatched.recv().await.unwrap();

            // Two of two are dispatched and unanswered, so a third is over
            // the limit from its very first fragment.
            peer.partial_request(6);
            peer.send(1).await;

            assert!(matches!(
                serve.await.unwrap(),
                Err(Error::Protocol(message)) if message == "too many concurrent calls"
            ));
        })
        .await;
    }

    /// The mirror image: a dispatched call is charged to the same budget as
    /// one still arriving, so the check at dispatch has to add the
    /// reassembler's count to its own.
    #[tokio::test]
    async fn a_dispatched_call_counts_against_ones_still_arriving() {
        bounded(async {
            let (mut peer, serve, mut dispatched) = hostile_session(2).await;
            peer.request(2, 7);
            peer.send(1).await;
            dispatched.recv().await.unwrap();

            // Two of two: one dispatched and unanswered, one still arriving.
            peer.partial_request(4);
            peer.send(1).await;

            peer.request(6, 9);
            peer.send(2).await;

            assert!(matches!(
                serve.await.unwrap(),
                Err(Error::Protocol(message)) if message == "too many concurrent calls"
            ));
        })
        .await;
    }

    /// The arriving call is already in the count, so a limit of zero admits
    /// nothing at all.
    #[tokio::test]
    async fn a_zero_call_limit_refuses_the_first_request() {
        bounded(async {
            let (mut peer, serve, _dispatched) = hostile_session(0).await;
            peer.request(2, 7);
            peer.send(1).await;
            assert!(matches!(
                serve.await.unwrap(),
                Err(Error::Protocol(message)) if message == "too many concurrent calls"
            ));
        })
        .await;
    }

    #[tokio::test]
    async fn a_request_reusing_a_live_call_id_is_refused() {
        bounded(async {
            let (mut peer, serve, mut dispatched) = hostile_session(4).await;
            peer.request(2, 7);
            peer.send(1).await;
            dispatched.recv().await.unwrap();
            peer.request(2, 8);
            peer.send(1).await;
            assert!(matches!(
                serve.await.unwrap(),
                Err(Error::Protocol(message)) if message == "duplicate active request id 2"
            ));
        })
        .await;
    }

    /// The gate in front of the reassembler: a server-lane message arriving
    /// with no outstanding server-initiated call answers nothing.
    #[tokio::test]
    async fn a_response_from_the_peer_is_refused() {
        bounded(async {
            let (mut peer, serve, _dispatched) = hostile_session(4).await;
            peer.response(1);
            peer.send(1).await;
            assert!(matches!(
                serve.await.unwrap(),
                Err(Error::Protocol(message)) if message == "Response for message 1 with no call outstanding"
            ));
        })
        .await;
    }

    /// The attack `max_outstanding_payload` exists to close: open many
    /// messages and send one fragment of each, and `max_concurrent_calls`
    /// alone admits every one of them — `max_payload_size` bounds each
    /// message, and nothing bounds the sum. Here the call count is deliberately
    /// generous, so the only thing that can refuse this is the byte quota.
    #[tokio::test]
    async fn a_peer_that_ignores_its_payload_quota_is_refused() {
        bounded(async {
            let (mut peer, serve, _dispatched) = hostile_session_with(Limits {
                max_fragment_size: FRAGMENT_SIZE,
                // Both, because negotiation raises the quota to at least the
                // per-message cap: a pool that could not carry one legal
                // message would be a configuration with no legal traffic.
                max_payload_size: 4 * FRAGMENT_SIZE,
                forward: crate::LaneLimits {
                    max_concurrent_calls: 64,
                    max_outstanding_payload: 4 * FRAGMENT_SIZE,
                    ..crate::LaneLimits::default()
                },
                ..Limits::default()
            })
            .await;

            for i in 1..=16 {
                peer.partial_request(i * 2);
            }
            // One fragment of each, round-robin, until the sum of the
            // reassembly buffers passes the quota. Driven from its own task
            // because the server stops reading the moment it objects, and a
            // peer writing into a full pipe would otherwise block forever
            // instead of letting the assertion below run.
            let sending = tokio::spawn(async move { peer.send(16).await });

            assert!(matches!(
                serve.await.unwrap(),
                Err(Error::Protocol(message)) if message.contains("session payload quota")
            ));
            sending.abort();
        })
        .await;
    }
}
