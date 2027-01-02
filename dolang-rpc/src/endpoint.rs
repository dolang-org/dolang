//! Unified bidirectional RPC connection engine shared by [`crate::client`]
//! and [`crate::server`].
//!
//! Both ends of an RPC session run the same [`SendDriver`] and [`RecvDriver`]
//! pair, parameterized only by [`Role`] (which selects the local/peer
//! [`Lane`], initial message ID parity, and Windows handle-duplication
//! privilege) and the inbound/outbound message types.

#[cfg(windows)]
use std::{
    any::TypeId,
    io,
    os::windows::io::{FromRawHandle, OwnedHandle, OwnedSocket},
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    mem,
    sync::{Arc, Mutex},
};

use ::serde::{Serialize, de::DeserializeOwned};
use futures::{
    StreamExt,
    future::{AbortHandle, Abortable},
    stream::FuturesUnordered,
};
use tokio::sync::{mpsc, oneshot};

#[cfg(unix)]
use crate::session::SessionHandles;
use crate::{
    Error, Limits,
    client::{Call, CallResult, CancelSink},
    driver::{Drain, DrainSignal, DrainWatch},
    fragment::{
        self, AbortOutcome, ErrorCode, Event, Flags, FragmentHeader, Kind, Lane, Message,
        Reassembler, Scheduler, Trailer,
    },
    serde::{decode_payload, encode_payload},
    server::CallContext,
    session::{
        Cite, Gift, InvalidOpaque, Ledger, OpaqueGuard, OpaqueResource, ReleaseSink, Session,
        SessionFrame,
    },
    trailer::{RecvShared, SendShared, TrailerRecv, TrailerSend},
    transport::{self, EncodeHandles, Receiver, Sender},
    window::{ControlSink, PayloadBudget, SessionWindow},
};
#[cfg(windows)]
use crate::{handle::TakeHandle, session::Inner as OpaqueInner};

/// Which end of the connection an endpoint represents.
///
/// Determines the local/peer [`Lane`], initial message ID parity, graceful
/// drain exit policy, and (on Windows) which end duplicates handles.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Role {
    Client,
    Server,
}

impl Role {
    pub(crate) fn local_lane(self) -> Lane {
        match self {
            Self::Client => Lane::Client,
            Self::Server => Lane::Server,
        }
    }

    pub(crate) fn peer_lane(self) -> Lane {
        match self {
            Self::Client => Lane::Server,
            Self::Server => Lane::Client,
        }
    }

    pub(crate) fn initial_id(self) -> u64 {
        self.local_lane().as_id()
    }

    #[cfg(windows)]
    pub(crate) fn is_server(self) -> bool {
        matches!(self, Self::Server)
    }
}

pub(crate) type Responder<R> = oneshot::Sender<Result<CallResult<R>, Error>>;
type BeginResult<R> = (u64, oneshot::Receiver<Result<CallResult<R>, Error>>, bool);

/// The registry of calls awaiting a response, poisoned once the session has
/// authoritatively failed.
pub(crate) enum Pending<R> {
    Live(HashMap<u64, Responder<R>>),
    Failed(Error),
}

impl<R> Pending<R> {
    pub(crate) fn new() -> Self {
        Self::Live(HashMap::new())
    }

    /// Registers a call, or settles it immediately with the error the session
    /// failed with. Returns whether it was registered.
    #[must_use]
    pub(crate) fn register(&mut self, id: u64, tx: Responder<R>) -> bool {
        match self {
            Self::Live(calls) => {
                calls.insert(id, tx);
                true
            }
            Self::Failed(error) => {
                let _ = tx.send(Err(error.copy()));
                false
            }
        }
    }

    pub(crate) fn remove(&mut self, id: u64) -> Option<Responder<R>> {
        match self {
            Self::Live(calls) => calls.remove(&id),
            Self::Failed(_) => None,
        }
    }

    pub(crate) fn contains(&self, id: u64) -> bool {
        match self {
            Self::Live(calls) => calls.contains_key(&id),
            Self::Failed(_) => false,
        }
    }
}

/// Type-erased request/cancel sender held by [`CallerInner<Req, Resp>`] so it
/// does not depend on the endpoint's outbound response type.
pub(crate) trait RequestSink<Req>: Send + Sync + 'static {
    fn send_request(&self, id: u64, value: Req, trailer: Trailer) -> bool;
    fn send_cancel(&self, id: u64);
}

/// Type-erased response/error sender held by [`CallContext<R, C>`] so it does
/// not depend on the endpoint's outbound request type.
pub(crate) trait ResponseSink<R>: Send + Sync + 'static {
    fn send_response(&self, id: u64, value: R, trailer: Trailer);
    fn send_error(&self, id: u64, code: ErrorCode);
}

pub(crate) enum Outgoing<OutReq, OutResp> {
    Request {
        id: u64,
        value: OutReq,
        trailer: Trailer,
    },
    Response {
        id: u64,
        value: OutResp,
        trailer: Trailer,
    },
    Error {
        id: u64,
        code: ErrorCode,
    },
    Cancel {
        id: u64,
    },
    /// We stopped reading a peer trailer (it arrived unwanted) and want to
    /// tell the peer to stop sending it. Always results in a wire
    /// `Kind::Discard` fragment.
    DiscardTrailer {
        id: u64,
    },
    /// A wire `Kind::Discard` fragment arrived, telling us the peer no longer
    /// wants our trailer. Applied to our own active send; never re-sent.
    PeerDiscarded {
        id: u64,
    },
    Ack {
        id: u64,
    },
    /// Drops `count` of this endpoint's references to the peer's opaque `id`.
    Release {
        id: u64,
        count: u32,
    },
    /// We retired `count` bytes of the peer trailer on `id` and are returning
    /// that much credit. Always results in a wire `Kind::Credit`.
    Credit {
        id: u64,
        count: u32,
    },
    /// A call released its payload and is returning `count` bytes of quota on
    /// `lane`. Always results in a wire `Kind::PayloadCredit`.
    PayloadCredit {
        lane: Lane,
        count: u32,
    },
    /// A locally initiated call ended, freeing a slot in `active_calls` so
    /// the writer can promote waiting requests.
    Terminal,
}

impl<OutReq: Send + 'static, OutResp: Send + 'static> RequestSink<OutReq>
    for mpsc::WeakUnboundedSender<Outgoing<OutReq, OutResp>>
{
    fn send_request(&self, id: u64, value: OutReq, trailer: Trailer) -> bool {
        self.upgrade()
            .is_some_and(|tx| tx.send(Outgoing::Request { id, value, trailer }).is_ok())
    }

    fn send_cancel(&self, id: u64) {
        if let Some(tx) = self.upgrade() {
            let _ = tx.send(Outgoing::Cancel { id });
        }
    }
}

impl<OutReq: Send + 'static, OutResp: Send + 'static> ResponseSink<OutResp>
    for mpsc::UnboundedSender<Outgoing<OutReq, OutResp>>
{
    fn send_response(&self, id: u64, value: OutResp, trailer: Trailer) {
        let _ = self.send(Outgoing::Response { id, value, trailer });
    }

    fn send_error(&self, id: u64, code: ErrorCode) {
        let _ = self.send(Outgoing::Error { id, code });
    }
}

impl<OutReq: Send + 'static, OutResp: Send + 'static> ReleaseSink
    for mpsc::WeakUnboundedSender<Outgoing<OutReq, OutResp>>
{
    fn release(&self, id: u64, count: u32) {
        if let Some(outgoing) = self.upgrade() {
            let _ = outgoing.send(Outgoing::Release { id, count });
        }
    }
}

impl<OutReq: Send + 'static, OutResp: Send + 'static> ControlSink
    for mpsc::WeakUnboundedSender<Outgoing<OutReq, OutResp>>
{
    fn credit(&self, id: u64, count: u32) {
        if let Some(outgoing) = self.upgrade() {
            let _ = outgoing.send(Outgoing::Credit { id, count });
        }
    }

    fn payload_credit(&self, lane: Lane, count: u32) {
        if let Some(outgoing) = self.upgrade() {
            let _ = outgoing.send(Outgoing::PayloadCredit { lane, count });
        }
    }

    fn discard(&self, id: u64) {
        if let Some(outgoing) = self.upgrade() {
            let _ = outgoing.send(Outgoing::DiscardTrailer { id });
        }
    }
}

pub(crate) struct Cancellation {
    pub(crate) signal: Option<oneshot::Sender<()>>,
    pub(crate) abort: AbortHandle,
}

/// Shared state held by both drivers, every live [`CallContext`], and
/// [`CallerInner`].
///
/// Nothing in `Shared` holds a strong `mpsc::UnboundedSender` into the writer,
/// so holding `Arc<Shared>` cannot keep the writer's channel open past the
/// receive driver and live handlers.
pub(crate) struct Shared {
    pub(crate) role: Role,
    pub(crate) session: Arc<Session>,
    /// Per-lane send-side trailer credit, indexed by `Lane::index()`.
    pub(crate) trailer_session: [Arc<SessionWindow>; 2],
    /// Per-lane send-side payload quota, indexed by `Lane::index()`.
    pub(crate) payload_budget: [Arc<PayloadBudget>; 2],
    /// Locally initiated calls whose request reached the scheduler and whose
    /// terminal message has not yet arrived.
    pub(crate) active_calls: Mutex<HashSet<u64>>,
    /// Peer-initiated calls currently dispatched to local handlers.
    pub(crate) outstanding: Mutex<HashMap<u64, Cancellation>>,
    /// Signals the receive driver to begin graceful draining. Taken by the
    /// first caller to request shutdown.
    pub(crate) shutdown: Mutex<Option<oneshot::Sender<()>>>,
    /// Weak control sink used by `Reassembler` / `TrailerRecv` /
    /// `PayloadCharge`.
    pub(crate) sink: Arc<dyn ControlSink>,
    #[cfg(windows)]
    pub(crate) handle_escrow: Mutex<HashMap<u64, Vec<transport::EscrowedAttachment>>>,
    #[cfg(target_os = "macos")]
    pub(crate) fd_escrow: Mutex<crate::escrow::FdEscrow>,
    pub(crate) limits: Limits,
}

impl Shared {
    pub(crate) fn new(
        role: Role,
        limits: Limits,
        session: Arc<Session>,
        sink: Arc<dyn ControlSink>,
        shutdown: oneshot::Sender<()>,
    ) -> Self {
        Self {
            role,
            session,
            trailer_session: [
                Arc::new(SessionWindow::new(limits.forward.trailer_session_window)),
                Arc::new(SessionWindow::new(limits.reverse.trailer_session_window)),
            ],
            payload_budget: [
                Arc::new(PayloadBudget::new(limits.forward.max_outstanding_payload)),
                Arc::new(PayloadBudget::new(limits.reverse.max_outstanding_payload)),
            ],
            active_calls: Default::default(),
            outstanding: Default::default(),
            shutdown: Mutex::new(Some(shutdown)),
            sink,
            #[cfg(windows)]
            handle_escrow: Mutex::new(HashMap::new()),
            #[cfg(target_os = "macos")]
            fd_escrow: Mutex::new(Default::default()),
            limits,
        }
    }

    /// Triggers graceful draining on the receive driver. Idempotent.
    pub(crate) fn request_shutdown(&self) {
        if let Some(shutdown) = self.shutdown.lock().unwrap().take() {
            let _ = shutdown.send(());
        }
    }

    /// Maximum handle attachments one message may carry.
    pub(crate) fn max_handles(&self) -> usize {
        #[cfg(unix)]
        if self.limits.max_handles_per_fragment == 0 {
            return 0;
        }
        self.limits.max_handles_per_message
    }

    #[cfg(unix)]
    fn finish_handles(&self, id: u64, handles: EncodeHandles) -> transport::OutgoingHandles {
        let handles = handles.finish();
        #[cfg(target_os = "macos")]
        if handles.needs_ack() {
            self.fd_escrow.lock().unwrap().register(id);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = id;
        handles
    }

    #[cfg(windows)]
    fn finish_handles(&self, id: u64, handles: EncodeHandles) -> transport::OutgoingHandles {
        let (handles, escrow) = handles.finish();
        if !escrow.is_empty() {
            self.handle_escrow.lock().unwrap().insert(id, escrow);
        }
        handles
    }

    #[cfg(target_os = "macos")]
    fn escrow_sent(&self, id: u64, fds: Vec<std::os::fd::OwnedFd>, done: bool) {
        self.fd_escrow.lock().unwrap().sent(id, fds, done);
    }

    fn discard_unsent_escrow(&self, id: u64) {
        #[cfg(target_os = "macos")]
        self.fd_escrow.lock().unwrap().discard_unsent(id);
        #[cfg(windows)]
        self.handle_escrow.lock().unwrap().remove(&id);
        #[cfg(not(any(target_os = "macos", windows)))]
        let _ = id;
    }

    fn release_escrow(&self, id: u64) -> bool {
        #[cfg(target_os = "macos")]
        return self.fd_escrow.lock().unwrap().release(id);
        #[cfg(windows)]
        return self.handle_escrow.lock().unwrap().remove(&id).is_some();
        #[cfg(not(any(target_os = "macos", windows)))]
        {
            let _ = id;
            false
        }
    }

    fn drop_escrowed_handles(&self, id: u64) {
        #[cfg(windows)]
        self.handle_escrow.lock().unwrap().remove(&id);
        #[cfg(not(windows))]
        let _ = id;
    }

    #[cfg(unix)]
    fn decode<T: DeserializeOwned>(
        &self,
        payload: &[u8],
        handles: transport::ReceivedHandles,
        _receiver: &transport::AnyReceiver,
    ) -> Result<T, Error> {
        decode_payload(
            payload,
            &mut SessionHandles {
                inner: handles,
                session: &self.session,
            },
        )
    }

    #[cfg(windows)]
    fn decode<T: DeserializeOwned>(
        &self,
        payload: &[u8],
        _handles: transport::ReceivedHandles,
        receiver: &transport::AnyReceiver,
    ) -> Result<T, Error> {
        if self.role.is_server() {
            decode_payload(
                payload,
                &mut ServerDecodeHandles {
                    receiver,
                    session: &self.session,
                    count: 0,
                    max_handles: self.max_handles(),
                },
            )
        } else {
            decode_payload(
                payload,
                &mut ClientDecodeHandles::new(receiver, self.max_handles(), &self.session),
            )
        }
    }

    /// Retires locally initiated call `id` now that its terminal message has
    /// settled it.
    fn finish_call(&self, id: u64) {
        self.drop_escrowed_handles(id);
        self.active_calls.lock().unwrap().remove(&id);
    }
}

#[cfg(windows)]
struct ClientDecodeHandles<'a> {
    receiver: &'a transport::AnyReceiver,
    consumed: HashSet<usize>,
    count: usize,
    max_handles: usize,
    session: &'a Arc<Session>,
}

#[cfg(windows)]
impl<'a> ClientDecodeHandles<'a> {
    fn new(
        receiver: &'a transport::AnyReceiver,
        max_handles: usize,
        session: &'a Arc<Session>,
    ) -> Self {
        Self {
            receiver,
            consumed: HashSet::new(),
            count: 0,
            max_handles,
            session,
        }
    }
}

#[cfg(windows)]
impl TakeHandle for ClientDecodeHandles<'_> {
    fn take_handle(&mut self, value: usize) -> io::Result<OwnedHandle> {
        if !self.receiver.supports_attachments() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "generic byte-stream transport does not support handle attachments",
            ));
        }
        if self.count >= self.max_handles {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "message contains too many handle attachments",
            ));
        }
        if value == 0 || (value as isize) < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid Windows handle value",
            ));
        }
        if !self.consumed.insert(value) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "handle value was already consumed",
            ));
        }
        self.count += 1;
        // SAFETY: the trusted server created this value in our process with
        // DuplicateHandle before transmitting it, and we rejected null and
        // negative pseudo-handles above.
        Ok(unsafe { OwnedHandle::from_raw_handle(value as _) })
    }

    fn take_socket(&mut self, info: &[u8]) -> io::Result<OwnedSocket> {
        if self.count == self.max_handles {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "message contains too many handle attachments",
            ));
        }
        self.count += 1;
        self.receiver.reconstruct_socket(info)
    }

    fn finish(&mut self) -> io::Result<()> {
        if self.count > self.max_handles {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "message contains too many handle attachments",
            ));
        }
        Ok(())
    }

    fn take_gift(&mut self, owner: u8, id: u64) -> io::Result<OpaqueInner> {
        self.session
            .take_gift(owner, id)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid opaque reference"))
    }

    fn take_cite(&mut self, owner: u8, id: u64, marker: TypeId) -> io::Result<OpaqueInner> {
        self.session
            .take_cite(owner, id, marker)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid opaque reference"))
    }
}

#[cfg(windows)]
struct ServerDecodeHandles<'a> {
    receiver: &'a transport::AnyReceiver,
    session: &'a Arc<Session>,
    count: usize,
    max_handles: usize,
}

#[cfg(windows)]
impl TakeHandle for ServerDecodeHandles<'_> {
    fn take_handle(&mut self, value: usize) -> io::Result<OwnedHandle> {
        if self.count == self.max_handles {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "message contains too many handle attachments",
            ));
        }
        self.count += 1;
        self.receiver.duplicate_peer_handle(value)
    }

    fn take_socket(&mut self, info: &[u8]) -> io::Result<OwnedSocket> {
        if self.count == self.max_handles {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "message contains too many handle attachments",
            ));
        }
        self.count += 1;
        self.receiver.reconstruct_socket(info)
    }

    fn take_gift(&mut self, owner: u8, id: u64) -> io::Result<OpaqueInner> {
        self.session
            .take_gift(owner, id)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid opaque reference"))
    }

    fn take_cite(&mut self, owner: u8, id: u64, marker: TypeId) -> io::Result<OpaqueInner> {
        self.session
            .take_cite(owner, id, marker)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid opaque reference"))
    }
}

/// Cloneable handle for issuing calls in one direction of an RPC session and
/// managing session opaques.
pub struct Caller<Req, Resp> {
    pub(crate) inner: Arc<CallerInner<Req, Resp>>,
}

impl<Req, Resp> Clone for Caller<Req, Resp> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<Req, Resp> std::fmt::Debug for Caller<Req, Resp> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Caller").finish_non_exhaustive()
    }
}

impl<Req, Resp> Caller<Req, Resp> {
    /// Returns whether both callers refer to the same RPC session.
    #[must_use]
    pub fn is_same_session(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
}

impl<Req: Send + 'static, Resp: Send + 'static> Caller<Req, Resp> {
    pub(crate) fn new(inner: Arc<CallerInner<Req, Resp>>) -> Self {
        Self { inner }
    }

    /// Issue a call request.
    pub fn call(&self, request: Req) -> Call<Resp> {
        self.inner.call(request)
    }

    /// Issue a call request with a byte trailer.
    ///
    /// Write the trailer through the returned [`TrailerSend`], then call
    /// [`TrailerSend::finish`] to obtain the [`Call`]. Dropping the sender
    /// without finishing aborts the trailer and cancels the partially sent
    /// request.
    pub fn call_with_trailer(&self, request: Req) -> TrailerSend<Call<Resp>> {
        self.inner.call_with_trailer(request)
    }

    /// Registers an opaque handle on this session.
    ///
    /// # Panics
    ///
    /// Panics if a different concrete type has already been registered under
    /// `T::Marker` on this session.
    pub fn register<T: OpaqueResource>(&self, value: T) -> Gift<T::Marker> {
        self.inner.session().register(value)
    }

    /// Acquires a guard for an opaque handle citation.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidOpaque`] if the resource was unregistered or does not
    /// belong to this endpoint.
    ///
    /// # Panics
    ///
    /// Panics if the handle was minted by a different session.
    pub fn acquire<T: OpaqueResource>(
        &self,
        value: Cite<T::Marker>,
    ) -> Result<OpaqueGuard<T>, InvalidOpaque> {
        self.inner.session().acquire(value)
    }

    /// Unregisters an opaque handle.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidOpaque`] if the handle was already unregistered or does
    /// not belong to this endpoint.
    ///
    /// # Panics
    ///
    /// Panics if the handle was minted by a different session.
    pub fn unregister<T: OpaqueResource>(
        &self,
        value: Cite<T::Marker>,
    ) -> Result<Option<T>, InvalidOpaque> {
        self.inner.session().unregister::<T>(value)
    }

    /// Unregisters an opaque handle if not busy.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidOpaque`] if the handle was already unregistered or does
    /// not belong to this endpoint.
    ///
    /// # Panics
    ///
    /// Panics if the handle was minted by a different session.
    pub fn try_unregister<T: OpaqueResource>(
        &self,
        value: Cite<T::Marker>,
    ) -> Result<Option<T>, InvalidOpaque> {
        self.inner.session().try_unregister::<T>(value)
    }
}

/// Core state backing [`Caller`] and [`crate::client::Client`] call issuance.
pub(crate) struct CallerInner<Req, Resp> {
    outgoing: Arc<dyn RequestSink<Req>>,
    pending: Mutex<Pending<Resp>>,
    next_id: Mutex<u64>,
    shared: Arc<Shared>,
}

impl<Req: Send + 'static, Resp: Send + 'static> CallerInner<Req, Resp> {
    pub(crate) fn new(outgoing: Arc<dyn RequestSink<Req>>, shared: Arc<Shared>) -> Self {
        let initial = shared.role.initial_id();
        Self {
            outgoing,
            pending: Mutex::new(Pending::new()),
            next_id: Mutex::new(initial),
            shared,
        }
    }

    pub(crate) fn session(&self) -> &Arc<Session> {
        &self.shared.session
    }

    #[cfg(test)]
    pub(crate) fn register_pending(&self, id: u64, tx: Responder<Resp>) -> bool {
        self.pending.lock().unwrap().register(id, tx)
    }

    pub(crate) fn contains_pending(&self, id: u64) -> bool {
        self.pending.lock().unwrap().contains(id)
    }

    pub(crate) fn complete(&self, id: u64, result: Result<CallResult<Resp>, Error>) {
        if let Some(tx) = self.pending.lock().unwrap().remove(id) {
            let _ = tx.send(result);
        }
    }

    /// Fails every waiting call and poisons the registry against later ones.
    pub(crate) fn fail(&self, error: Error) {
        let waiting = {
            let mut pending = self.pending.lock().unwrap();
            match mem::replace(&mut *pending, Pending::Failed(error.copy())) {
                Pending::Live(calls) => calls,
                already @ Pending::Failed(_) => {
                    *pending = already;
                    return;
                }
            }
        };
        for (_, tx) in waiting {
            let _ = tx.send(Err(error.copy()));
        }
    }

    pub(crate) fn call(self: &Arc<Self>, request: Req) -> Call<Resp> {
        let ((id, rx, cancel_sent), ()) = self.begin(|_| (request, Trailer::None, ()));
        Call::new(id, rx, self.clone(), cancel_sent)
    }

    pub(crate) fn call_with_trailer(self: &Arc<Self>, request: Req) -> TrailerSend<Call<Resp>> {
        let lane = self.shared.role.local_lane();
        let ((id, rx, cancel_sent), shared) = self.begin(|id| {
            let shared = SendShared::new(
                Kind::Message,
                id,
                &self.shared.limits,
                self.shared.trailer_session[lane.index()].clone(),
            );
            (request, Trailer::Stream(shared.clone()), shared)
        });
        if cancel_sent {
            SendShared::discard(&shared);
        }
        TrailerSend::new(shared, Call::new(id, rx, self.clone(), cancel_sent))
    }

    fn begin<T>(&self, build: impl FnOnce(u64) -> (Req, Trailer, T)) -> (BeginResult<Resp>, T) {
        let (tx, rx) = oneshot::channel();
        let id = {
            let mut next = self.next_id.lock().unwrap();
            let id = *next;
            *next = id.checked_add(2).expect("request identifiers exhausted");
            id
        };
        let (request, trailer, value) = build(id);
        let registered = self.pending.lock().unwrap().register(id, tx);
        let queued = registered && self.outgoing.send_request(id, request, trailer);
        if registered && !queued {
            self.complete(id, Err(Error::ConnectionClosed));
        }
        ((id, rx, !queued), value)
    }
}

impl<Req: Send + 'static, Resp: Send + 'static> CancelSink for CallerInner<Req, Resp> {
    fn send_cancel(&self, id: u64) {
        self.outgoing.send_cancel(id);
    }

    fn remove_pending(&self, id: u64) -> bool {
        self.pending.lock().unwrap().remove(id).is_some()
    }
}

/// Refuses a fragment the peer had no business sending, before the reassembler
/// can allocate anything for it.
pub(crate) fn check_header(
    role: Role,
    accept_peer_calls: bool,
    active_calls: &Mutex<HashSet<u64>>,
    header: &FragmentHeader,
) -> Result<(), Error> {
    let local_lane = role.local_lane();
    let msg_lane = Lane::from_id(header.id);
    match header.kind {
        Kind::Message if msg_lane == local_lane => {
            if header.flags.contains(Flags::FIRST)
                && !active_calls.lock().unwrap().contains(&header.id)
            {
                return Err(Error::Protocol(format!(
                    "Response for message {} with no call outstanding",
                    header.id
                )));
            }
            Ok(())
        }
        Kind::Message => {
            if !accept_peer_calls {
                return Err(Error::Protocol(
                    "received a peer-initiated Message fragment without a handler".into(),
                ));
            }
            Ok(())
        }
        Kind::Cancel if msg_lane == local_lane => Err(Error::Protocol(
            "received Cancel for a locally initiated call".into(),
        )),
        Kind::Error if msg_lane != local_lane => Err(Error::Protocol(
            "received Error for a peer-initiated call".into(),
        )),
        _ => Ok(()),
    }
}

/// Drives the send half of a bidirectional connection.
pub(crate) struct SendDriver<OutReq, OutResp, InResp> {
    transport: transport::AnySender,
    outgoing: mpsc::UnboundedReceiver<Outgoing<OutReq, OutResp>>,
    shared: Arc<Shared>,
    caller: Arc<CallerInner<OutReq, InResp>>,
    scheduler: Scheduler,
    /// Outgoing local-lane requests held back because `active_calls` is at
    /// the local lane's `max_concurrent_calls` limit.
    waiting: VecDeque<Outgoing<OutReq, OutResp>>,
    drain: DrainWatch,
}

impl<OutReq, OutResp, InResp> SendDriver<OutReq, OutResp, InResp>
where
    OutReq: Serialize + Send + 'static,
    OutResp: Serialize + Send + 'static,
    InResp: Send + 'static,
{
    pub(crate) fn new(
        transport: transport::AnySender,
        outgoing: mpsc::UnboundedReceiver<Outgoing<OutReq, OutResp>>,
        shared: Arc<Shared>,
        caller: Arc<CallerInner<OutReq, InResp>>,
        drain: DrainWatch,
    ) -> Self {
        let scheduler = Scheduler::new(&shared.limits, shared.payload_budget.clone());
        Self {
            transport,
            outgoing,
            shared,
            caller,
            scheduler,
            waiting: VecDeque::new(),
            drain,
        }
    }

    pub(crate) fn complete_err(&self, id: u64, error: Error) {
        self.shared.drop_escrowed_handles(id);
        self.caller.complete(id, Err(error));
    }

    async fn admit(&mut self, message: Outgoing<OutReq, OutResp>) -> Result<(), Error> {
        match message {
            Outgoing::Request { id, value, trailer } => {
                self.admit_request(id, value, trailer).await
            }
            Outgoing::Response { id, value, trailer } => {
                self.admit_response(id, value, trailer).await
            }
            Outgoing::Error { id, code } => {
                self.scheduler.admit_error(id, code);
                Ok(())
            }
            Outgoing::Cancel { id } => {
                self.admit_cancel_response(id);
                Ok(())
            }
            Outgoing::DiscardTrailer { id } => {
                self.scheduler.admit_empty(Kind::Discard, id);
                Ok(())
            }
            Outgoing::PeerDiscarded { id } => {
                self.shared.trailer_session[Lane::from_id(id).index()].settle(id);
                self.scheduler.discard_active_trailer(id);
                Ok(())
            }
            Outgoing::Ack { id } => {
                self.scheduler.admit_empty(Kind::Ack, id);
                Ok(())
            }
            Outgoing::Release { id, count } => {
                self.scheduler.admit_release(id, count);
                Ok(())
            }
            Outgoing::Credit { id, count } => {
                self.scheduler.admit_credit(id, count);
                Ok(())
            }
            Outgoing::PayloadCredit { lane, count } => {
                self.scheduler.admit_payload_credit(lane, count);
                Ok(())
            }
            Outgoing::Terminal => unreachable!("handled by the writer loop"),
        }
    }

    async fn admit_request(
        &mut self,
        id: u64,
        value: OutReq,
        trailer: Trailer,
    ) -> Result<(), Error> {
        if !self.caller.contains_pending(id) {
            return Ok(());
        }
        let mut ledger = Ledger::default();
        let mut put_handles = SessionFrame {
            inner: EncodeHandles::new(&self.transport, self.shared.max_handles()),
            session: &self.shared.session,
            ledger: &mut ledger,
        };
        let payload = match encode_payload(&value, &mut put_handles) {
            Ok(payload) => payload,
            Err(err) => {
                drop(put_handles);
                ledger.rescind();
                self.complete_err(id, err);
                return Ok(());
            }
        };
        let handles = self.shared.finish_handles(id, put_handles.inner);
        self.scheduler
            .admit_message(Kind::Message, id, payload, handles, trailer, ledger);
        self.shared.active_calls.lock().unwrap().insert(id);
        Ok(())
    }

    async fn admit_response(
        &mut self,
        id: u64,
        value: OutResp,
        trailer: Trailer,
    ) -> Result<(), Error> {
        let mut ledger = Ledger::default();
        let mut put_handles = SessionFrame {
            inner: EncodeHandles::new(&self.transport, self.shared.max_handles()),
            session: &self.shared.session,
            ledger: &mut ledger,
        };
        let payload = match encode_payload(&value, &mut put_handles) {
            Ok(payload) => payload,
            Err(error) => {
                drop(put_handles);
                ledger.rescind();
                return Err(error);
            }
        };
        let handles = self.shared.finish_handles(id, put_handles.inner);
        self.scheduler
            .admit_message(Kind::Message, id, payload, handles, trailer, ledger);
        Ok(())
    }

    fn admit_cancel_request(&mut self, id: u64) -> bool {
        match self.scheduler.try_cancel_active(id) {
            AbortOutcome::NotActive => {
                self.scheduler.admit_empty(Kind::Cancel, id);
                false
            }
            AbortOutcome::Discarded {
                started,
                dispatched,
            } => {
                if started {
                    self.scheduler.admit_abort(Kind::Message, id);
                }
                if !started {
                    self.shared.discard_unsent_escrow(id);
                }
                if dispatched {
                    self.scheduler.admit_empty(Kind::Cancel, id);
                    false
                } else {
                    self.complete_err(id, Error::Cancelled);
                    true
                }
            }
        }
    }

    fn admit_cancel_response(&mut self, id: u64) {
        match self.scheduler.try_cancel_active(id) {
            AbortOutcome::NotActive => {}
            AbortOutcome::Discarded { started, .. } => {
                if started {
                    self.scheduler.admit_abort(Kind::Message, id);
                }
                if !started {
                    self.shared.discard_unsent_escrow(id);
                }
            }
        }
    }

    async fn promote_waiting(&mut self) -> Result<(), Error> {
        let limit = self
            .shared
            .limits
            .lane(self.shared.role.local_lane())
            .max_concurrent_calls;
        while self.shared.active_calls.lock().unwrap().len() < limit {
            let Some(message) = self.waiting.pop_front() else {
                break;
            };
            let Outgoing::Request { id, .. } = &message else {
                unreachable!("only requests wait for call admission")
            };
            let id = *id;
            if !self.caller.contains_pending(id) {
                continue;
            }
            self.admit(message).await?;
        }
        Ok(())
    }

    async fn handle_outgoing(&mut self, message: Outgoing<OutReq, OutResp>) -> Result<(), Error> {
        let local_lane = self.shared.role.local_lane();
        match message {
            request @ Outgoing::Request { .. } => self.waiting.push_back(request),
            Outgoing::Cancel { id } if Lane::from_id(id) == local_lane => {
                if let Some(pos) = self.waiting.iter().position(
                    |message| matches!(message, Outgoing::Request { id: waiting_id, .. } if *waiting_id == id),
                ) {
                    self.waiting.remove(pos);
                    self.complete_err(id, Error::Cancelled);
                } else if self.shared.active_calls.lock().unwrap().contains(&id)
                    && self.admit_cancel_request(id)
                {
                    self.shared.active_calls.lock().unwrap().remove(&id);
                }
            }
            Outgoing::Terminal => {}
            message => self.admit(message).await?,
        }
        self.promote_waiting().await
    }

    pub(crate) async fn run(mut self) -> Result<(), Error> {
        let local_lane = self.shared.role.local_lane();
        let mut closed = false;
        let mut client_graceful_discarded = false;
        loop {
            let mode = self.drain.mode();
            if mode == Drain::Graceful && self.shared.role == Role::Client {
                if !client_graceful_discarded {
                    client_graceful_discarded = true;
                    self.waiting.clear();
                    self.scheduler.discard_waiting(Lane::Client);
                }
                if !closed {
                    loop {
                        match self.outgoing.try_recv() {
                            Ok(message) => {
                                if !matches!(message, Outgoing::Request { .. }) {
                                    self.handle_outgoing(message).await?;
                                }
                            }
                            Err(mpsc::error::TryRecvError::Empty) => break,
                            Err(mpsc::error::TryRecvError::Disconnected) => {
                                closed = true;
                                break;
                            }
                        }
                    }
                }
            }
            let done = match mode {
                Drain::Running => closed && !self.scheduler.has_work(),
                Drain::Graceful => match self.shared.role {
                    Role::Client => !self.scheduler.has_pending(),
                    Role::Server => closed && !self.scheduler.has_pending(),
                },
                Drain::Abrupt => !self.scheduler.has_work(),
            };
            if done {
                if self.shared.role == Role::Client {
                    self.transport.shutdown().await?;
                }
                return Ok(());
            }
            tokio::select! {
                message = self.outgoing.recv(), if !closed => {
                    let Some(message) = message else {
                        closed = true;
                        self.waiting.clear();
                        continue;
                    };
                    if client_graceful_discarded && matches!(message, Outgoing::Request { .. }) {
                        continue;
                    }
                    self.handle_outgoing(message).await?;
                }
                _ = self.drain.changed() => {}
                _ = self.scheduler.ready(), if self.scheduler.has_pending() => {
                    let result = self.scheduler.advance(&mut self.transport).await;
                    let _ = self.transport.flush().await;
                    match result {
                        Ok(fragment::AdvanceOutcome::Aborted(id)) => {
                            if Lane::from_id(id) == local_lane {
                                self.scheduler.admit_empty(Kind::Cancel, id);
                            }
                        }
                        Ok(fragment::AdvanceOutcome::None) => {}
                        #[cfg(target_os = "macos")]
                        Ok(fragment::AdvanceOutcome::Escrow { id, fds, handles_done }) => {
                            self.shared.escrow_sent(id, fds, handles_done);
                        }
                        Err(err) => return Err(err),
                    }
                }
            }
        }
    }
}

async fn wait_abort(abort: &mut Option<oneshot::Receiver<()>>) {
    match abort {
        Some(rx) => {
            let _ = rx.await;
        }
        None => std::future::pending().await,
    }
}

/// Shutdown, abort, and drain channels for [`RecvDriver`].
pub(crate) struct RecvControl {
    pub(crate) shutdown: oneshot::Receiver<()>,
    pub(crate) abort: Option<oneshot::Receiver<()>>,
    pub(crate) drain: DrainSignal,
}

/// Drives the receive half of a bidirectional connection.
pub(crate) struct RecvDriver<OutReq, OutResp, InReq, InResp, H, C> {
    transport: transport::AnyReceiver,
    reassembler: Reassembler,
    shared: Arc<Shared>,
    caller: Arc<CallerInner<OutReq, InResp>>,
    outgoing: mpsc::UnboundedSender<Outgoing<OutReq, OutResp>>,
    response_sink: Arc<dyn ResponseSink<OutResp>>,
    handler: Option<Arc<H>>,
    caller_handle: C,
    control: RecvControl,
    _in_req: std::marker::PhantomData<fn(InReq)>,
}

impl<OutReq, OutResp, InReq, InResp, H, C> RecvDriver<OutReq, OutResp, InReq, InResp, H, C>
where
    OutReq: Send + 'static,
    OutResp: Send + 'static,
    InReq: DeserializeOwned + Send + 'static,
    InResp: DeserializeOwned + Send + 'static,
    H: AsyncFn(CallContext<OutResp, C>, InReq) + Send + Sync + 'static,
    C: Clone + Send + Sync + 'static,
{
    pub(crate) fn new(
        transport: transport::AnyReceiver,
        outgoing: mpsc::UnboundedSender<Outgoing<OutReq, OutResp>>,
        shared: Arc<Shared>,
        caller: Arc<CallerInner<OutReq, InResp>>,
        handler: Option<H>,
        caller_handle: C,
        control: RecvControl,
    ) -> Self {
        let reassembler = Reassembler::new(shared.limits, shared.sink.clone());
        let response_sink: Arc<dyn ResponseSink<OutResp>> = Arc::new(outgoing.clone());
        Self {
            transport,
            reassembler,
            shared,
            caller,
            outgoing,
            response_sink,
            handler: handler.map(Arc::new),
            caller_handle,
            control,
            _in_req: std::marker::PhantomData,
        }
    }

    fn check_call_admission(&self, id: u64, incomplete: usize) -> Result<(), Error> {
        let outstanding = self.shared.outstanding.lock().unwrap();
        if outstanding.contains_key(&id) {
            return Err(Error::Protocol(format!("duplicate active request id {id}")));
        }
        let limit = self
            .shared
            .limits
            .lane(self.shared.role.peer_lane())
            .max_concurrent_calls;
        if outstanding.len() + incomplete > limit {
            return Err(Error::Protocol("too many concurrent calls".into()));
        }
        Ok(())
    }

    pub(crate) async fn run(mut self) -> Result<(), Error> {
        let local_lane = self.shared.role.local_lane();
        let peer_lane = self.shared.role.peer_lane();
        let mut tasks = FuturesUnordered::new();
        let mut draining = false;
        let mut aborted = false;
        let result = 'main: loop {
            let mut frame = self.transport.recv();
            let accept_peer_calls = self.handler.is_some();
            let complete = {
                let step = async {
                    let header = fragment::read_fragment_header(&mut frame).await?;
                    check_header(
                        self.shared.role,
                        accept_peer_calls,
                        &self.shared.active_calls,
                        &header,
                    )?;
                    self.reassembler.accept(header, &mut frame).await
                };
                tokio::pin!(step);
                loop {
                    tokio::select! {
                        result = &mut step => break result,
                        Some(_) = tasks.next(), if !tasks.is_empty() => {
                            self.control.drain.seal_if_idle(draining, tasks.is_empty());
                            continue;
                        }
                        _ = &mut self.control.shutdown, if !draining => {
                            draining = true;
                            self.control.drain.seal_if_idle(draining, tasks.is_empty());
                            continue;
                        }
                        _ = wait_abort(&mut self.control.abort) => {
                            aborted = true;
                            break 'main Ok(());
                        }
                    }
                }
            };
            let complete = match complete {
                Ok(complete) => complete,
                Err(error) => break 'main Err(error),
            };
            let (message, live_trailer) = match complete {
                Event::None => (None, None),
                Event::PayloadIncomplete { id } => {
                    if Lane::from_id(id) == peer_lane
                        && let Err(error) = self.check_call_admission(
                            id,
                            self.reassembler.payload_incomplete(peer_lane),
                        )
                    {
                        break 'main Err(error);
                    }
                    (None, None)
                }
                Event::Aborted {
                    kind: Kind::Message,
                    id,
                    dispatched,
                } => {
                    if Lane::from_id(id) == local_lane && !dispatched {
                        self.shared.finish_call(id);
                        self.caller.complete(id, Err(Error::Cancelled));
                        let _ = self.outgoing.send(Outgoing::Terminal);
                    }
                    (None, None)
                }
                Event::Aborted { kind, .. } => {
                    break 'main Err(Error::Protocol(format!(
                        "unexpected aborted {kind:?} message"
                    )));
                }
                Event::Message(message) => (Some(message), None),
                Event::Error { id, code } => {
                    self.shared.finish_call(id);
                    self.caller.complete(id, Err(Error::from(code)));
                    let _ = self.outgoing.send(Outgoing::Terminal);
                    (None, None)
                }
                Event::Ack { id } => {
                    let _ = self.outgoing.send(Outgoing::Ack { id });
                    (None, None)
                }
                Event::Trailer {
                    shared: trailer,
                    len,
                    ..
                } => (None, Some((trailer, len))),
                Event::Release { id, count } => {
                    self.shared.session.release(id, count);
                    (None, None)
                }
                Event::Credit { id, count } => {
                    self.shared.trailer_session[Lane::from_id(id).index()]
                        .refund(id, count as usize);
                    (None, None)
                }
                Event::PayloadCredit { lane, count } => {
                    self.shared.payload_budget[lane.index()].credit(count as usize);
                    (None, None)
                }
            };
            if let Some(Message {
                kind,
                id,
                payload,
                handles,
                trailer,
                want_ack,
                charge,
            }) = message
            {
                match kind {
                    Kind::Message if Lane::from_id(id) == local_lane => {
                        let response: InResp =
                            match self.shared.decode(&payload, handles, &self.transport) {
                                Ok(response) => response,
                                Err(error) => break 'main Err(error),
                            };
                        if want_ack {
                            let _ = self.outgoing.send(Outgoing::Ack { id });
                        }
                        let trailer = trailer.map(TrailerRecv::new);
                        self.shared.finish_call(id);
                        self.caller
                            .complete(id, Ok(CallResult::new(response, trailer, Some(charge))));
                        let _ = self.outgoing.send(Outgoing::Terminal);
                    }
                    Kind::Message if draining => {
                        #[cfg(unix)]
                        drop(handles);
                        #[cfg(not(unix))]
                        let _ = handles;
                        if want_ack {
                            let _ = self.outgoing.send(Outgoing::Ack { id });
                        }
                        let _ = self.outgoing.send(Outgoing::Error {
                            id,
                            code: ErrorCode::ShuttingDown,
                        });
                        drop(trailer.map(TrailerRecv::new));
                        drop(charge);
                    }
                    Kind::Message => {
                        if let Err(error) = self.check_call_admission(
                            id,
                            self.reassembler.payload_incomplete(peer_lane) + 1,
                        ) {
                            break 'main Err(error);
                        }
                        let request: InReq =
                            match self.shared.decode(&payload, handles, &self.transport) {
                                Ok(request) => request,
                                Err(error) => break 'main Err(error),
                            };
                        if want_ack {
                            let _ = self.outgoing.send(Outgoing::Ack { id });
                        }
                        let trailer = trailer.map(TrailerRecv::new);
                        let handler = self
                            .handler
                            .clone()
                            .expect("header gate refuses peer requests without a handler");
                        let task_shared = self.shared.clone();
                        let task_sink = self.response_sink.clone();
                        let task_caller = self.caller_handle.clone();
                        let (abort, registration) = AbortHandle::new_pair();
                        tasks.push(Abortable::new(
                            async move {
                                let context = CallContext::new(
                                    id,
                                    task_shared,
                                    trailer,
                                    task_sink,
                                    charge,
                                    task_caller,
                                );
                                handler(context, request).await;
                            },
                            registration,
                        ));
                        self.shared.outstanding.lock().unwrap().insert(
                            id,
                            Cancellation {
                                signal: None,
                                abort,
                            },
                        );
                    }
                    Kind::Cancel => {
                        let mut outstanding = self.shared.outstanding.lock().unwrap();
                        if let Some(signal) = outstanding
                            .get_mut(&id)
                            .and_then(|cancel| cancel.signal.take())
                        {
                            let _ = signal.send(());
                        } else if let Some(cancel) = outstanding.get(&id) {
                            cancel.abort.abort();
                        } else {
                            let _ = self.outgoing.send(Outgoing::Cancel { id });
                        }
                    }
                    Kind::Discard => {
                        let _ = self.outgoing.send(Outgoing::PeerDiscarded { id });
                    }
                    Kind::Ack => {
                        if !self.shared.release_escrow(id) {
                            break 'main Err(Error::Protocol(format!(
                                "Ack for message {id} with no active escrow"
                            )));
                        }
                    }
                    _ => {
                        break 'main Err(Error::Protocol(format!("unexpected {kind:?} frame")));
                    }
                }
            }
            if let Some((trailer, len)) = live_trailer {
                let frame = self.transport.recv();
                // SAFETY: the lease retains the receiver borrow and clears
                // the erased token before it ends.
                let lease = unsafe { RecvShared::grant(&trailer, frame, len) };
                let result = loop {
                    tokio::select! {
                        result = RecvShared::wait_fragment(&trailer) => break result,
                        Some(_) = tasks.next(), if !tasks.is_empty() => {
                            self.control.drain.seal_if_idle(draining, tasks.is_empty());
                            continue;
                        }
                        _ = &mut self.control.shutdown, if !draining => {
                            draining = true;
                            self.control.drain.seal_if_idle(draining, tasks.is_empty());
                            continue;
                        }
                        _ = wait_abort(&mut self.control.abort) => {
                            aborted = true;
                            break 'main Ok(());
                        }
                    }
                };
                if let Err(error) = result {
                    break 'main Err(error.into());
                }
                lease.complete();
            }
        };
        drop(self.transport);
        if draining && !aborted {
            while tasks.next().await.is_some() {}
        }
        let fail_err = match &result {
            Err(error) => error.copy(),
            Ok(()) => Error::ConnectionClosed,
        };
        self.caller.fail(fail_err);
        self.control.drain.set(Drain::Abrupt);
        if draining && matches!(&result, Err(Error::ConnectionClosed)) {
            Ok(())
        } else {
            result
        }
    }
}
