//! The calling side of a bound RPC session.
//!
//! [`Client::call`] sends a request and returns a [`Call`] future that
//! resolves to the peer's response. Multiple calls may be outstanding
//! concurrently on one [`Client`]; each is dispatched and matched to its
//! response independently.

use std::{
    fmt,
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
};

#[cfg(windows)]
use std::{
    io,
    os::windows::io::{AsRawHandle, OwnedHandle},
};

use futures::{FutureExt, future::BoxFuture};
use tokio::sync::{mpsc, oneshot};

#[cfg(windows)]
use windows_sys::Win32::System::Threading::GetProcessId;

use crate::{
    Error, Limits, Protocol,
    driver::drain_signal,
    endpoint::{CallerInner, Outgoing, RecvControl, RecvDriver, Role, SendDriver, Shared},
    session::{Cite, Gift, InvalidOpaque, OpaqueGuard, OpaqueResource, Session},
    trailer::{TrailerRecv, TrailerSend},
    transport,
    window::PayloadCharge,
};

pub use crate::endpoint::Caller;

/// A negotiated client endpoint that has not yet been bound to a [`Protocol`].
///
/// Inspect its negotiated application protocol with [`name`](Self::name) and
/// [`version`](Self::version), then consume it with [`bind`](Self::bind) or
/// [`bind_with_handler`](Self::bind_with_handler) to obtain a [`Client`].
pub struct Unbound {
    sender: transport::AnySender,
    receiver: transport::AnyReceiver,
    limits: Limits,
    #[cfg(windows)]
    peer_process: Option<OwnedHandle>,
    app_protocol: (String, u16),
}

impl fmt::Debug for Unbound {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Unbound")
            .field("name", &self.app_protocol.0)
            .field("version", &self.app_protocol.1)
            .finish_non_exhaustive()
    }
}

impl Unbound {
    pub(crate) fn new(
        sender: transport::AnySender,
        receiver: transport::AnyReceiver,
        limits: Limits,
        #[cfg(windows)] peer_process: Option<OwnedHandle>,
        app_protocol: (String, u16),
    ) -> Self {
        Self {
            sender,
            receiver,
            limits,
            #[cfg(windows)]
            peer_process,
            app_protocol,
        }
    }

    /// The negotiated application protocol name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.app_protocol.0
    }

    /// The negotiated application protocol version.
    #[must_use]
    pub fn version(&self) -> u16 {
        self.app_protocol.1
    }

    /// Consumes this endpoint and binds it to a concrete protocol type.
    ///
    /// The caller is responsible for choosing a `P` compatible with the
    /// negotiated application protocol name and version. A client bound with
    /// this method refuses server-initiated callbacks; use
    /// [`bind_with_handler`](Self::bind_with_handler) to handle them.
    pub fn bind<P: Protocol>(self) -> Client<P> {
        Client::from_transport(
            self.sender,
            self.receiver,
            self.limits,
            #[cfg(windows)]
            self.peer_process,
        )
    }

    /// Consumes this endpoint, binds it to a concrete protocol type, and
    /// installs a handler for server-initiated callbacks.
    ///
    /// The handler may be called concurrently for independent callbacks. Each
    /// invocation must consume its
    /// [`CallContext`](crate::server::CallContext) with
    /// [`respond`](crate::server::CallContext::respond) or
    /// [`respond_with_trailer`](crate::server::CallContext::respond_with_trailer);
    /// dropping the context without responding reports a per-request error to
    /// the peer.
    ///
    /// Unlike [`Server::serve`](crate::server::Server::serve), which drives the
    /// receive loop inline and accepts [`AsyncFn`], this method spawns the
    /// reader task onto Tokio immediately and therefore requires an explicit
    /// `F: Send + 'static` bound on the returned future.
    pub fn bind_with_handler<P: Protocol, H, F>(self, handler: H) -> Client<P>
    where
        H: Fn(crate::server::CallContext<P::CallbackResponse>, P::CallbackRequest) -> F
            + Send
            + Sync
            + 'static,
        F: Future<Output = ()> + Send + 'static,
    {
        Client::from_transport_with_handler(
            self.sender,
            self.receiver,
            self.limits,
            #[cfg(windows)]
            self.peer_process,
            Some(handler),
        )
    }
}

/// A driver task's completion, awaitable any number of times.
///
/// A `JoinHandle` can only be awaited once, and it is not `Clone`: `close`,
/// `abort` and `Drop` all need to observe the same task ending, possibly from
/// several client clones at once. `Shared` gives every awaiter its own handle
/// on one join, and hands the polling on to another awaiter if the one
/// currently driving it is dropped — which is exactly what happens when
/// `abort` on one clone interrupts a `close` waiting on another.
type Done = futures::future::Shared<BoxFuture<'static, ()>>;

fn done(handle: tokio::task::JoinHandle<impl Send + 'static>) -> Done {
    handle.map(|_| ()).boxed().shared()
}

#[derive(Clone)]
struct Tasks {
    writer_done: Done,
    reader_done: Done,
}

impl Tasks {
    async fn writer(&self) {
        self.writer_done.clone().await;
    }

    async fn reader(&self) {
        self.reader_done.clone().await;
    }

    async fn join(&self) {
        tokio::join!(self.writer(), self.reader());
    }
}

struct Inner<P: Protocol> {
    caller: Caller<P::Request, P::Response>,
    reader_abort: Mutex<Option<oneshot::Sender<()>>>,
    tasks: Mutex<Option<Tasks>>,
    requires_full_close: bool,
    shared: Arc<Shared>,
    #[cfg(windows)]
    _peer_process: Option<OwnedHandle>,
}

impl<P: Protocol> Drop for Inner<P> {
    fn drop(&mut self) {
        self.caller.inner.fail(Error::ConnectionClosed);
        if let Some(abort) = self.reader_abort.get_mut().unwrap().take() {
            let _ = abort.send(());
        }
    }
}

/// Type-erased cancel/pending hook held by [`Call<R>`] so the future depends
/// only on the response type `R`.
pub(crate) trait CancelSink: Send + Sync + 'static {
    fn send_cancel(&self, id: u64);
    fn remove_pending(&self, id: u64) -> bool;
}

/// RPC client handle.
pub struct Client<P: Protocol> {
    inner: Arc<Inner<P>>,
}

impl<P: Protocol> Clone for Client<P> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<P: Protocol> fmt::Debug for Client<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client").finish_non_exhaustive()
    }
}

impl<P: Protocol> Client<P> {
    /// Returns whether both clients refer to the same RPC session.
    #[must_use]
    pub fn is_same_session(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    /// Builds a `Client` from an already-negotiated transport. Only reachable
    /// via [`Unbound::bind`] — `Client` has
    /// no public constructors of its own, so every `Client<P>` has already
    /// completed `fragment::negotiate` by the time it exists.
    pub(crate) fn from_transport(
        sender: transport::AnySender,
        receiver: transport::AnyReceiver,
        limits: Limits,
        #[cfg(windows)] peer_process: Option<OwnedHandle>,
    ) -> Self {
        Self::from_transport_with_handler(
            sender,
            receiver,
            limits,
            #[cfg(windows)]
            peer_process,
            None::<
                fn(
                    crate::server::CallContext<P::CallbackResponse>,
                    P::CallbackRequest,
                ) -> std::future::Ready<()>,
            >,
        )
    }

    pub(crate) fn from_transport_with_handler<H, F>(
        sender: transport::AnySender,
        receiver: transport::AnyReceiver,
        limits: Limits,
        #[cfg(windows)] peer_process: Option<OwnedHandle>,
        handler: Option<H>,
    ) -> Self
    where
        H: Fn(crate::server::CallContext<P::CallbackResponse>, P::CallbackRequest) -> F
            + Send
            + Sync
            + 'static,
        F: Future<Output = ()> + Send + 'static,
    {
        let requires_full_close = sender.requires_full_close();
        let (outgoing, outgoing_rx) =
            mpsc::unbounded_channel::<Outgoing<P::Request, P::CallbackResponse>>();
        let (shutdown, shutdown_rx) = oneshot::channel();
        let (reader_abort, reader_abort_rx) = oneshot::channel();
        let (drain_sig, drain_watch) = drain_signal();
        let session = Session::new(Box::new(outgoing.downgrade()));
        let shared = Arc::new(Shared::new(
            Role::Client,
            limits,
            session,
            Arc::new(outgoing.downgrade()),
            shutdown,
        ));
        let caller_inner = Arc::new(CallerInner::<P::Request, P::Response>::new(
            Arc::new(outgoing.downgrade()),
            shared.clone(),
        ));
        let writer = tokio::spawn(
            SendDriver::new(
                sender,
                outgoing_rx,
                shared.clone(),
                caller_inner.clone(),
                drain_watch,
            )
            .run(),
        );
        let reader = tokio::spawn(
            RecvDriver::new(
                receiver,
                outgoing,
                shared.clone(),
                caller_inner.clone(),
                handler
                    .map(|handler| async move |context, request| handler(context, request).await),
                (),
                RecvControl {
                    shutdown: shutdown_rx,
                    abort: Some(reader_abort_rx),
                    drain: drain_sig,
                },
            )
            .run(),
        );
        let inner = Arc::new(Inner {
            caller: Caller::new(caller_inner),
            reader_abort: Mutex::new(Some(reader_abort)),
            tasks: Mutex::new(Some(Tasks {
                writer_done: done(writer),
                reader_done: done(reader),
            })),
            requires_full_close,
            shared,
            #[cfg(windows)]
            _peer_process: peer_process,
        });
        Self { inner }
    }

    /// Gracefully closes the session.
    ///
    /// This prevents new calls from being sent and completes all pending calls
    /// with [`Error::ConnectionClosed`]. It then drains committed writes,
    /// closes the outgoing transport, and waits for the peer to close its
    /// outgoing transport. It affects every clone of this client handle.
    ///
    /// This operation has no timeout. A peer that does not close its transport
    /// can make it wait indefinitely; callers that need a bound should apply a
    /// timeout and use [`Client::abort`] if the peer does not cooperate.
    /// Windows named pipes do not support half-close, so after draining the
    /// writer this closes the shared pipe instead of waiting for peer EOF.
    pub async fn close(self) {
        let tasks = self.inner.tasks.lock().unwrap().clone();
        self.inner.caller.inner.fail(Error::ConnectionClosed);
        self.inner.shared.request_shutdown();
        if let Some(tasks) = tasks {
            // The reader must remain alive while the writer drains because it
            // may still deliver the credit needed by a committed write or
            // finish in-flight reverse handlers. Once the writer exits,
            // dropping its transport tells the peer that no more input is
            // coming; natural EOF from the peer then ends the reader when the
            // transport supports half-close.
            tasks.writer().await;
            if self.inner.requires_full_close
                && let Some(abort) = self.inner.reader_abort.lock().unwrap().take()
            {
                // Windows named pipes have no write-side half-close. Both
                // drivers share one pipe handle, so after the writer drains
                // the reader must release its half to make the peer observe
                // EOF.
                let _ = abort.send(());
            }
            tasks.reader().await;
        }
        // Keep the abort sender alive until after natural EOF so `abort` on
        // another clone can interrupt a `close` waiting for an uncooperative
        // peer.
        self.inner.reader_abort.lock().unwrap().take();
    }

    /// Abruptly closes the session.
    ///
    /// This prevents new calls from being sent, completes all pending calls
    /// with [`Error::ConnectionClosed`], and stops the reader without waiting
    /// for the peer to close its transport. Committed writes are allowed to
    /// finish their current fragments before the writer exits. It affects
    /// every clone of this client handle.
    pub async fn abort(self) {
        let tasks = self.inner.tasks.lock().unwrap().clone();
        self.inner.caller.inner.fail(Error::ConnectionClosed);
        if let Some(abort) = self.inner.reader_abort.lock().unwrap().take() {
            let _ = abort.send(());
        }
        if let Some(tasks) = tasks {
            tasks.join().await;
        }
    }

    /// Issue a call request.
    pub fn call(&self, request: P::Request) -> Call<P::Response> {
        self.inner.caller.call(request)
    }

    /// Issue a call request with a byte trailer.
    ///
    /// Write the trailer through the returned [`TrailerSend`], then call
    /// [`TrailerSend::finish`] to obtain the
    /// [`Call`]. Dropping the sender without finishing aborts the trailer and
    /// cancels the partially sent request.
    pub fn call_with_trailer(&self, request: P::Request) -> TrailerSend<Call<P::Response>> {
        self.inner.caller.call_with_trailer(request)
    }

    /// Registers an opaque handle on this session.
    ///
    /// See [`CallContext::register`](crate::server::CallContext::register).
    ///
    /// # Panics
    ///
    /// Panics if a different concrete type has already been registered under
    /// `T::Marker` on this session.
    pub fn register<T: OpaqueResource>(&self, value: T) -> Gift<T::Marker> {
        self.inner.caller.register(value)
    }

    /// Acquires a guard for an opaque handle citation.
    ///
    /// See [`CallContext::acquire`](crate::server::CallContext::acquire).
    ///
    /// # Errors
    ///
    /// Returns [`InvalidOpaque`] if the resource was unregistered or does not
    /// belong to this endpoint.
    ///
    /// # Panics
    ///
    /// Panics if the citation was minted by a different session.
    pub fn acquire<T: OpaqueResource>(
        &self,
        value: Cite<T::Marker>,
    ) -> Result<OpaqueGuard<T>, InvalidOpaque> {
        self.inner.caller.acquire(value)
    }

    /// Unregisters an opaque handle.
    ///
    /// See [`CallContext::unregister`](crate::server::CallContext::unregister).
    ///
    /// # Errors
    ///
    /// Returns [`InvalidOpaque`] if the resource was already unregistered or
    /// does not belong to this endpoint.
    ///
    /// # Panics
    ///
    /// Panics if the citation was minted by a different session.
    pub fn unregister<T: OpaqueResource>(
        &self,
        value: Cite<T::Marker>,
    ) -> Result<Option<T>, InvalidOpaque> {
        self.inner.caller.unregister::<T>(value)
    }

    /// Unregisters an opaque handle if not busy.
    ///
    /// See [`CallContext::try_unregister`](crate::server::CallContext::try_unregister).
    ///
    /// # Errors
    ///
    /// Returns [`InvalidOpaque`] if the resource was already unregistered or
    /// does not belong to this endpoint.
    ///
    /// # Panics
    ///
    /// Panics if the citation was minted by a different session.
    pub fn try_unregister<T: OpaqueResource>(
        &self,
        value: Cite<T::Marker>,
    ) -> Result<Option<T>, InvalidOpaque> {
        self.inner.caller.try_unregister::<T>(value)
    }
}

#[cfg(windows)]
pub(crate) fn validate_peer_process(
    peer_process: &OwnedHandle,
    pipe_peer_pid: u32,
) -> io::Result<()> {
    let process_pid = unsafe { GetProcessId(peer_process.as_raw_handle() as _) };
    if process_pid == 0 {
        return Err(io::Error::last_os_error());
    }
    if process_pid != pipe_peer_pid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "named-pipe peer does not match the expected process",
        ));
    }
    Ok(())
}

/// A completed call's response and possible trailer.
///
/// Use [`into_response`](Self::into_response) when the trailer is not needed,
/// or [`into_response_trailer`](Self::into_response_trailer) to retain it —
/// or [`into_response_trailer_manual_credit`](Self::into_response_trailer_manual_credit)
/// to retain it and take charge of returning its credit.
pub struct CallResult<R> {
    response: R,
    trailer: Option<TrailerRecv>,
    /// This response's share of the payload quota, released when this value
    /// is decomposed or dropped — unless the caller took it out with
    /// [`take_payload_credit`](Self::take_payload_credit) first.
    charge: Option<PayloadCharge>,
}

impl<R: fmt::Debug> fmt::Debug for CallResult<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CallResult")
            .field("response", &self.response)
            .field("trailer", &self.trailer)
            .field("has_payload_credit", &self.charge.is_some())
            .finish()
    }
}

/// A held share of the session payload quota.
///
/// Obtained from [`CallResult::take_payload_credit`] by a caller that wants
/// the quota released later than the `CallResult` it came from — typically
/// because the deserialized response is potentially large. Holding it
/// prevents it being returned to the peer's pool, limited by
/// [`Builder::max_outstanding_payload`](crate::Builder::max_outstanding_payload).
#[must_use = "dropping PayloadCredit immediately releases the payload quota"]
pub struct PayloadCredit(Option<PayloadCharge>);

impl fmt::Debug for PayloadCredit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PayloadCredit")
            .field("held", &self.0.is_some())
            .finish()
    }
}

impl PayloadCredit {
    /// Returns the quota now. Identical to dropping this value, and offered
    /// only so the intent can be stated where it happens.
    pub fn release(self) {
        drop(self.0);
    }
}

impl<R> CallResult<R> {
    pub(crate) fn new(
        response: R,
        trailer: Option<TrailerRecv>,
        charge: Option<PayloadCharge>,
    ) -> Self {
        Self {
            response,
            trailer,
            charge,
        }
    }

    /// Takes charge of releasing this call response's payload quota.
    ///
    /// Calling this more than once yields a token that releases nothing.
    pub fn take_payload_credit(&mut self) -> PayloadCredit {
        PayloadCredit(self.charge.take())
    }

    /// Discards any response trailer and returns just the response.
    pub fn into_response(self) -> R {
        self.response
    }

    /// Decomposes into the response and its readable trailer, if present.
    pub fn into_response_trailer(self) -> (R, Option<TrailerRecv>) {
        (self.response, self.trailer)
    }

    /// Decomposes into the response and its trailer in manual-credit mode.
    ///
    /// The consumer then owes the server an explicit
    /// [`TrailerRecv::release`](crate::trailer::TrailerRecv::release) for
    /// every chunk it finishes using, instead of credit being returned on
    /// read.
    pub fn into_response_trailer_manual_credit(self) -> (R, Option<TrailerRecv>) {
        let mut trailer = self.trailer;
        if let Some(trailer) = trailer.as_mut() {
            trailer.set_manual_credit();
        }
        (self.response, trailer)
    }
}

/// An in-progress RPC call.
///
/// Await this future to receive the response and its optional trailer, or an
/// [`Error`]. Dropping it before completion sends best-effort cancellation to
/// the peer.
pub struct Call<R> {
    id: u64,
    rx: oneshot::Receiver<Result<CallResult<R>, Error>>,
    cancel: Arc<dyn CancelSink>,
    cancel_sent: bool,
}

impl<R> fmt::Debug for Call<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Call")
            .field("id", &self.id)
            .field("cancel_sent", &self.cancel_sent)
            .finish_non_exhaustive()
    }
}

impl<R> Call<R> {
    pub(crate) fn new(
        id: u64,
        rx: oneshot::Receiver<Result<CallResult<R>, Error>>,
        cancel: Arc<dyn CancelSink>,
        cancel_sent: bool,
    ) -> Self {
        Self {
            id,
            rx,
            cancel,
            cancel_sent,
        }
    }

    /// Requests best-effort cancellation and leaves the call awaitable.
    ///
    /// Idempotent. A call that races with cancellation may still
    /// complete successfully.
    pub fn cancel(&mut self) {
        if !self.cancel_sent {
            self.cancel_sent = true;
            self.cancel.send_cancel(self.id);
        }
    }
}

impl<R> Future for Call<R> {
    type Output = Result<CallResult<R>, Error>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match Pin::new(&mut self.rx).poll(cx) {
            Poll::Ready(Ok(Ok(result))) => Poll::Ready(Ok(result)),
            Poll::Ready(Ok(Err(e))) => Poll::Ready(Err(e)),
            Poll::Ready(Err(_)) => Poll::Ready(Err(Error::ConnectionClosed)),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl<R> Drop for Call<R> {
    fn drop(&mut self) {
        if self.cancel.remove_pending(self.id) {
            self.cancel();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use crate::{
        endpoint::{Outgoing, Role, Shared, check_header},
        fragment::{Flags, FragmentHeader, Kind},
    };

    use super::*;

    fn header(kind: Kind, flags: Flags, id: u64) -> FragmentHeader {
        FragmentHeader {
            flags,
            kind,
            id,
            payload_len: 0,
        }
    }

    /// The gate in front of the reassembler: a one-way client answers calls it
    /// made and nothing else.
    #[test]
    fn header_gate_refuses_requests_and_responses_to_calls_never_made() {
        let active = Mutex::new(HashSet::from([6u64]));
        let check = |header| check_header(Role::Client, false, &active, &header);

        // Odd ids belong to the server lane and are refused without a handler.
        assert!(matches!(
            check(header(Kind::Message, Flags::FIRST | Flags::LAST, 7)),
            Err(Error::Protocol(_)),
        ));
        // Even ids belong to the client lane, but must name an active call on FIRST.
        assert!(matches!(
            check(header(Kind::Message, Flags::FIRST, 8)),
            Err(Error::Protocol(_)),
        ));
        assert!(check(header(Kind::Message, Flags::FIRST, 6)).is_ok());
        // A continuation names a message this end already accepted, so the
        // reassembler owns rejecting an id it has no entry for.
        assert!(check(header(Kind::Message, Flags::LAST, 8)).is_ok());
        // Trailer credit and opaque releases outlive the call they name, so
        // control frames are not gated on it — and payload credit carries only
        // a lane id.
        assert!(check(header(Kind::Credit, Flags::FIRST | Flags::LAST, 8)).is_ok());
        assert!(check(header(Kind::PayloadCredit, Flags::FIRST | Flags::LAST, 0)).is_ok());
    }

    type TestOutgoing = Outgoing<u8, crate::Never>;

    fn test_shared(outgoing: &mpsc::UnboundedSender<TestOutgoing>) -> Arc<Shared> {
        let (shutdown, _shutdown_rx) = oneshot::channel();
        Arc::new(Shared::new(
            Role::Client,
            Limits::default(),
            Session::new(Box::new(outgoing.downgrade())),
            Arc::new(outgoing.downgrade()),
            shutdown,
        ))
    }

    struct PendingCall {
        call: Call<u8>,
        caller: Arc<CallerInner<u8, u8>>,
        _outgoing_tx: mpsc::UnboundedSender<TestOutgoing>,
        outgoing_rx: mpsc::UnboundedReceiver<TestOutgoing>,
    }

    fn pending_call() -> PendingCall {
        let (outgoing, outgoing_rx) = mpsc::unbounded_channel();
        let shared = test_shared(&outgoing);
        let caller = Arc::new(CallerInner::new(Arc::new(outgoing.downgrade()), shared));
        let (tx, rx) = oneshot::channel();
        assert!(caller.register_pending(0, tx));
        PendingCall {
            call: Call::new(0, rx, caller.clone(), false),
            caller,
            _outgoing_tx: outgoing,
            outgoing_rx,
        }
    }

    #[tokio::test]
    async fn completed_call_does_not_send_cancel_when_dropped() {
        let PendingCall {
            call,
            caller,
            _outgoing_tx,
            mut outgoing_rx,
        } = pending_call();
        caller.complete(call.id, Ok(CallResult::new(7, None, None)));
        assert_eq!(call.await.unwrap().into_response(), 7);
        assert!(matches!(
            outgoing_rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn dropped_pending_call_sends_cancel() {
        let PendingCall {
            call,
            _outgoing_tx,
            mut outgoing_rx,
            ..
        } = pending_call();
        drop(call);
        assert!(matches!(
            outgoing_rx.try_recv(),
            Ok(Outgoing::Cancel { id: 0 })
        ));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn complete_err_clears_handle_escrow() {
        let (outgoing, outgoing_rx) = mpsc::unbounded_channel();
        let shared = test_shared(&outgoing);
        let caller = Arc::new(CallerInner::<u8, u8>::new(
            Arc::new(outgoing.downgrade()),
            shared.clone(),
        ));
        let (tx, _rx) = oneshot::channel();
        assert!(caller.register_pending(0, tx));
        shared.handle_escrow.lock().unwrap().insert(0, Vec::new());
        shared.handle_escrow.lock().unwrap().insert(1, Vec::new());

        let (dummy_write, _unused) = crate::tests::duplex(64);
        let (sender, _unused) = transport::generic_duplex(dummy_write);
        let (_drain_sig, drain_watch) = drain_signal();
        let writer = SendDriver::<u8, crate::Never, u8>::new(
            transport::AnySender::Generic(sender),
            outgoing_rx,
            shared.clone(),
            caller,
            drain_watch,
        );

        writer.complete_err(0, Error::Cancelled);
        assert!(!shared.handle_escrow.lock().unwrap().contains_key(&0));

        writer.complete_err(1, Error::Cancelled);
        assert!(shared.handle_escrow.lock().unwrap().is_empty());
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use std::os::windows::io::FromRawHandle;

    use windows_sys::Win32::System::Threading::{
        GetCurrentProcessId, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    };

    use super::*;

    fn current_process_handle() -> OwnedHandle {
        let handle = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                0,
                GetCurrentProcessId(),
            )
        };
        assert!(!handle.is_null());
        unsafe { OwnedHandle::from_raw_handle(handle as _) }
    }

    #[test]
    fn validates_named_pipe_peer_process() {
        let process = current_process_handle();
        let pid = unsafe { GetCurrentProcessId() };
        validate_peer_process(&process, pid).unwrap();
        assert_eq!(
            validate_peer_process(&process, !pid).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }
}
