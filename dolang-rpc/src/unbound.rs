//! Staged construction: negotiate first, choose a concrete
//! [`Protocol`](crate::Protocol) afterward.
//!
//! [`Client<P>`](crate::client::Client) and [`Server<P>`](crate::server::Server)
//! are generic over a statically known `P`, but which concrete `P` to use can
//! depend on the negotiated application-protocol version. [`Builder`]
//! negotiates an application protocol first, returning a [`client::Unbound`] or
//! [`server::Unbound`] endpoint whose negotiated name and version can be
//! inspected before binding to a concrete `P`.

use std::fmt;

use futures::io::{AsyncRead, AsyncWrite};

#[cfg(unix)]
use std::os::unix::net::UnixStream;

#[cfg(windows)]
use std::os::windows::io::OwnedHandle;
#[cfg(all(docsrs, not(windows)))]
struct OwnedHandle;

use crate::{
    Error, Limits,
    auth::{Auth, AuthKey},
    client, fragment, server, transport,
};

/// Builds an unbound client or server endpoint.
///
/// A builder advertises one application-protocol name and supported versions.
/// Its terminal `client*` or `server*` method consumes it, performs the
/// handshake, and returns an unbound endpoint that can be inspected before
/// binding it to a concrete [`Protocol`](crate::Protocol). Limit setters
/// override defaults; negotiated limits take the more conservative value,
/// while coalescing and copy thresholds remain local settings.
#[derive(Clone)]
pub struct Builder {
    name: String,
    versions: Vec<u16>,
    limits: Limits,
    key: Option<AuthKey>,
}

impl fmt::Debug for Builder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Builder")
            .field("name", &self.name)
            .field("versions", &self.versions)
            .field("limits", &self.limits)
            .field("key", &self.key)
            .finish()
    }
}

impl Builder {
    /// Starts a builder for an application-protocol name and supported versions.
    ///
    /// `versions` must be nonempty and unique.
    ///
    /// # Panics
    ///
    /// Panics if `versions` is empty or contains duplicate version numbers.
    #[must_use]
    pub fn new(name: &str, versions: &[u16]) -> Self {
        assert!(
            !versions.is_empty(),
            "application protocol versions must be nonempty"
        );
        let mut sorted = versions.to_vec();
        sorted.sort_unstable();
        assert!(
            sorted.windows(2).all(|pair| pair[0] != pair[1]),
            "application protocol versions must be unique"
        );
        Self {
            name: name.to_owned(),
            versions: versions.to_vec(),
            limits: Limits::default(),
            key: None,
        }
    }

    /// Requires mutual proof of a pre-shared key during negotiation.
    ///
    /// Both endpoints must be configured with the same key, or neither: a
    /// mismatch in either direction aborts the handshake. See [`crate::auth`]
    /// for what this does and does not protect against.
    #[must_use]
    pub fn key(mut self, key: AuthKey) -> Self {
        self.key = Some(key);
        self
    }

    /// Sets the maximum complete wire-fragment size, including its header.
    ///
    /// Bounds one round-robin write of a fragmented message. Defaults to
    /// 512 KiB; the peers negotiate the smaller advertised value.
    #[must_use]
    pub fn max_fragment_size(mut self, value: usize) -> Self {
        self.limits.max_fragment_size = value;
        self
    }

    /// Sets the maximum reassembled message payload size, excluding any trailer.
    ///
    /// Defaults to 2 MiB; the peers negotiate the smaller advertised value,
    /// capped to the negotiated
    /// [`max_outstanding_payload`](Self::max_outstanding_payload).
    #[must_use]
    pub fn max_payload_size(mut self, value: usize) -> Self {
        self.limits.max_payload_size = value;
        self
    }

    /// Sets the session-wide payload quota for forward calls, in bytes.
    ///
    /// Bounds the total charged wire-payload bytes of all forward calls that
    /// have not yet released. Payload quota is charged for the entire call
    /// lifecycle until released on drop or explicitly via
    /// [`CallContext::release_payload`](crate::server::CallContext::release_payload)
    /// / [`CallResult::take_payload_credit`](crate::client::CallResult::take_payload_credit).
    /// Trailers are budgeted separately by
    /// [`trailer_session_window`](Self::trailer_session_window).
    ///
    /// Defaults to 16 MiB; the peers negotiate the smaller advertised value,
    /// raised to at least this endpoint's `max_payload_size`.
    #[must_use]
    pub fn max_outstanding_payload(mut self, value: usize) -> Self {
        self.limits.forward.max_outstanding_payload = value;
        self
    }

    /// Sets how much retired trailer credit accumulates before it is returned
    /// to the peer, in bytes.
    ///
    /// Purely a local coalescing knob: it is not negotiated and bounds nothing.
    /// Larger values send fewer credit updates. Credit is always flushed when
    /// the pool is exhausted, a trailer ends, or a consumer is waiting.
    ///
    /// Defaults to 256 KiB.
    #[must_use]
    pub fn trailer_credit_interval(mut self, value: usize) -> Self {
        self.limits.trailer_credit_interval = value;
        self
    }

    /// Sets the session-wide trailer credit pool for forward calls, in bytes.
    ///
    /// Bounds trailer data the peer has sent but this end has not yet retired
    /// across all concurrent forward trailers. Trailers have no total size cap.
    ///
    /// Defaults to 16 MiB; the peers negotiate the smaller advertised value,
    /// floored at `1`.
    #[must_use]
    pub fn trailer_session_window(mut self, value: usize) -> Self {
        self.limits.forward.trailer_session_window = value;
        self
    }

    /// Sets the maximum native handles carried by one wire fragment.
    ///
    /// Defaults to 8, is capped to the transport's operating-system limit,
    /// and is negotiated down to the peer's advertised value.
    #[must_use]
    pub fn max_handles_per_fragment(mut self, value: usize) -> Self {
        self.limits.max_handles_per_fragment = value;
        self
    }

    /// Sets the maximum native handles carried by one message.
    ///
    /// Defaults to 8; the peers negotiate the smaller advertised value.
    #[must_use]
    pub fn max_handles_per_message(mut self, value: usize) -> Self {
        self.limits.max_handles_per_message = value;
        self
    }

    /// Sets the receive-side eager-copy threshold for an undemanded fragment.
    ///
    /// A fragment at or below this size is copied immediately so the receive
    /// driver can continue without waiting for the trailer reader. Defaults to
    /// 64 KiB. Set to `0` to disable nonempty eager copies.
    #[must_use]
    pub fn trailer_recv_copy_threshold(mut self, value: usize) -> Self {
        self.limits.trailer_recv_copy_threshold = value;
        self
    }

    /// Sets the receive-side eager-copy threshold for a demanded fragment.
    ///
    /// Applies when the trailer reader is already waiting for the next
    /// fragment. Defaults to 256 KiB. Set to `0` to disable nonempty eager
    /// copies on this path.
    #[must_use]
    pub fn trailer_recv_demand_copy_threshold(mut self, value: usize) -> Self {
        self.limits.trailer_recv_demand_copy_threshold = value;
        self
    }

    /// Sets the send-side staging threshold for a trailer fragment.
    ///
    /// A write at or below this size is copied into staging without waiting
    /// for a transport grant. Defaults to 64 KiB. Set to `0` to disable
    /// nonempty eager staging.
    #[must_use]
    pub fn trailer_send_copy_threshold(mut self, value: usize) -> Self {
        self.limits.trailer_send_copy_threshold = value;
        self
    }

    /// Sets the maximum number of concurrent forward calls, counted from a
    /// request's first fragment to its response.
    ///
    /// Requests still being reassembled count against this limit alongside
    /// dispatched handlers. Messages that have entered their trailer phase are
    /// excluded.
    ///
    /// Defaults to 1024; the peers negotiate the smaller advertised value.
    #[must_use]
    pub fn max_concurrent_calls(mut self, value: usize) -> Self {
        self.limits.forward.max_concurrent_calls = value;
        self
    }

    /// Sets the maximum number of concurrent server-initiated (reverse) calls.
    ///
    /// Tracked independently from
    /// [`max_concurrent_calls`](Self::max_concurrent_calls) so saturating
    /// forward concurrency cannot deadlock reverse callbacks. Set to `0` to
    /// disable server-initiated calls on this session.
    ///
    /// Defaults to 1024; the peers negotiate the smaller advertised value.
    #[must_use]
    pub fn reverse_max_concurrent_calls(mut self, value: usize) -> Self {
        self.limits.reverse.max_concurrent_calls = value;
        self
    }

    /// Sets the session-wide payload quota for server-initiated (reverse)
    /// calls, in bytes.
    ///
    /// Tracked independently from
    /// [`max_outstanding_payload`](Self::max_outstanding_payload) so saturating
    /// forward payload quota cannot deadlock reverse callbacks.
    ///
    /// Defaults to 16 MiB; the peers negotiate the smaller advertised value.
    #[must_use]
    pub fn reverse_max_outstanding_payload(mut self, value: usize) -> Self {
        self.limits.reverse.max_outstanding_payload = value;
        self
    }

    /// Sets the session-wide trailer credit pool for server-initiated (reverse)
    /// calls, in bytes.
    ///
    /// Tracked independently from
    /// [`trailer_session_window`](Self::trailer_session_window) so saturating
    /// forward trailer credit cannot deadlock reverse callbacks.
    ///
    /// Defaults to 16 MiB; the peers negotiate the smaller advertised value,
    /// floored at `1`.
    #[must_use]
    pub fn reverse_trailer_session_window(mut self, value: usize) -> Self {
        self.limits.reverse.trailer_session_window = value;
        self
    }

    fn app_protocol(&self) -> (&str, &[u16]) {
        (&self.name, &self.versions)
    }

    fn client_auth(&self) -> Option<Auth> {
        self.key.map(|key| key.as_client())
    }

    fn server_auth(&self) -> Option<Auth> {
        self.key.map(|key| key.as_server())
    }

    /// Negotiates a client session over a bidirectional byte stream.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Io`] on transport failure, [`Error::Auth`] if mutual
    /// key verification fails, or [`Error::Protocol`] if the peers cannot
    /// agree on framing or application protocol versions.
    pub async fn client<T>(self, stream: T) -> Result<client::Unbound, Error>
    where
        T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (sender, receiver) = transport::generic_duplex(stream);
        negotiate_client(
            transport::AnySender::Generic(sender),
            transport::AnyReceiver::Generic(receiver),
            self.limits,
            #[cfg(windows)]
            None,
            self.app_protocol(),
            self.client_auth(),
        )
        .await
    }

    /// Negotiates a client session over separate byte-stream reader and writer
    /// halves.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Io`] on transport failure, [`Error::Auth`] if mutual
    /// key verification fails, or [`Error::Protocol`] if the peers cannot
    /// agree on framing or application protocol versions.
    pub async fn client_split<R, W>(self, reader: R, writer: W) -> Result<client::Unbound, Error>
    where
        R: AsyncRead + Send + 'static,
        W: AsyncWrite + Send + 'static,
    {
        let (sender, receiver) = transport::generic(reader, writer);
        negotiate_client(
            transport::AnySender::Generic(sender),
            transport::AnyReceiver::Generic(receiver),
            self.limits,
            #[cfg(windows)]
            None,
            self.app_protocol(),
            self.client_auth(),
        )
        .await
    }

    #[cfg(unix)]
    #[cfg_attr(docsrs, doc(cfg(unix)))]
    /// Negotiates a client session over a connected Unix domain socket.
    ///
    /// Unlike [`client`](Self::client), this transport supports direct
    /// [`OsHandle`](crate::handle::OsHandle) and
    /// [`OsSocket`](crate::handle::OsSocket) attachments.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Io`] on transport setup or I/O failure,
    /// [`Error::Auth`] if mutual key verification fails, or [`Error::Protocol`]
    /// if the peers cannot agree on framing or application protocol versions.
    pub async fn client_unix(self, stream: UnixStream) -> Result<client::Unbound, Error> {
        let (sender, receiver) = transport::unix::unix(stream)?;
        negotiate_client(
            transport::AnySender::Unix(sender),
            transport::AnyReceiver::Unix(receiver),
            self.limits,
            #[cfg(windows)]
            None,
            self.app_protocol(),
            self.client_auth(),
        )
        .await
    }

    #[cfg(any(windows, docsrs))]
    #[cfg_attr(docsrs, doc(cfg(windows)))]
    #[cfg_attr(all(docsrs, not(windows)), allow(private_interfaces))]
    /// Starts a client session on the server end of a Windows named pipe.
    ///
    /// `peer_process` is retained for the lifetime of the session and must
    /// grant process-query and synchronization access. Construction fails if
    /// it does not identify the named-pipe peer.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Io`] on transport setup, peer-process validation, or
    /// I/O failure, [`Error::Auth`] if mutual key verification fails, or
    /// [`Error::Protocol`] if the peers cannot agree on framing or application
    /// protocol versions.
    ///
    /// # Safety
    ///
    /// - `pipe` must be a valid, connected server-end named-pipe handle opened
    ///   with `FILE_FLAG_OVERLAPPED` and not yet registered with an I/O
    ///   completion port (such as Tokio's reactor).
    /// - The identified peer must be trusted to send only handle values that it
    ///   created in this process with `DuplicateHandle`. A malicious peer can
    ///   otherwise cause this process to close arbitrary handles.
    pub async unsafe fn client_named_pipe_server(
        self,
        pipe: OwnedHandle,
        peer_process: OwnedHandle,
    ) -> Result<client::Unbound, Error> {
        #[cfg(windows)]
        {
            client::validate_peer_process(
                &peer_process,
                transport::windows::server_pipe_peer_pid(&pipe)?,
            )?;
            // SAFETY: caller upholds the overlapped unregistered pipe-handle invariants.
            let (sender, receiver) = unsafe { transport::windows::server_pipe(pipe, false) }?;
            negotiate_client(
                transport::AnySender::Windows(sender),
                transport::AnyReceiver::Windows(receiver),
                self.limits,
                Some(peer_process),
                self.app_protocol(),
                self.client_auth(),
            )
            .await
        }
        #[cfg(all(docsrs, not(windows)))]
        {
            let _ = (self, pipe, peer_process);
            unreachable!()
        }
    }

    #[cfg(any(windows, docsrs))]
    #[cfg_attr(docsrs, doc(cfg(windows)))]
    #[cfg_attr(all(docsrs, not(windows)), allow(private_interfaces))]
    /// Starts a client session on the client end of a Windows named pipe.
    ///
    /// `peer_process` is retained for the lifetime of the session and must
    /// grant process-query and synchronization access. Construction fails if
    /// it does not identify the named-pipe peer.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Io`] on transport setup, peer-process validation, or
    /// I/O failure, [`Error::Auth`] if mutual key verification fails, or
    /// [`Error::Protocol`] if the peers cannot agree on framing or application
    /// protocol versions.
    ///
    /// # Safety
    ///
    /// - `pipe` must be a valid, connected client-end named-pipe handle opened
    ///   with `FILE_FLAG_OVERLAPPED` and not yet registered with an I/O
    ///   completion port (such as Tokio's reactor).
    /// - The identified peer must be trusted to send only handle values that it
    ///   created in this process with `DuplicateHandle`. A malicious peer can
    ///   otherwise cause this process to close arbitrary handles.
    pub async unsafe fn client_named_pipe_client(
        self,
        pipe: OwnedHandle,
        peer_process: OwnedHandle,
    ) -> Result<client::Unbound, Error> {
        #[cfg(windows)]
        {
            client::validate_peer_process(
                &peer_process,
                transport::windows::client_pipe_peer_pid(&pipe)?,
            )?;
            // SAFETY: caller upholds the overlapped unregistered pipe-handle invariants.
            let (sender, receiver) = unsafe { transport::windows::client_pipe(pipe, false) }?;
            negotiate_client(
                transport::AnySender::Windows(sender),
                transport::AnyReceiver::Windows(receiver),
                self.limits,
                Some(peer_process),
                self.app_protocol(),
                self.client_auth(),
            )
            .await
        }
        #[cfg(all(docsrs, not(windows)))]
        {
            let _ = (self, pipe, peer_process);
            unreachable!()
        }
    }

    /// Negotiates a server session over a bidirectional byte stream.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Io`] on transport failure, [`Error::Auth`] if mutual
    /// key verification fails, or [`Error::Protocol`] if the peers cannot
    /// agree on framing or application protocol versions.
    pub async fn server<T>(self, stream: T) -> Result<server::Unbound, Error>
    where
        T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (sender, receiver) = transport::generic_duplex(stream);
        negotiate_server(
            transport::AnySender::Generic(sender),
            transport::AnyReceiver::Generic(receiver),
            self.limits,
            self.app_protocol(),
            self.server_auth(),
        )
        .await
    }

    /// Negotiates a server session over separate byte-stream reader and writer
    /// halves.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Io`] on transport failure, [`Error::Auth`] if mutual
    /// key verification fails, or [`Error::Protocol`] if the peers cannot
    /// agree on framing or application protocol versions.
    pub async fn server_split<R, W>(self, reader: R, writer: W) -> Result<server::Unbound, Error>
    where
        R: AsyncRead + Send + 'static,
        W: AsyncWrite + Send + 'static,
    {
        let (sender, receiver) = transport::generic(reader, writer);
        negotiate_server(
            transport::AnySender::Generic(sender),
            transport::AnyReceiver::Generic(receiver),
            self.limits,
            self.app_protocol(),
            self.server_auth(),
        )
        .await
    }

    #[cfg(unix)]
    #[cfg_attr(docsrs, doc(cfg(unix)))]
    /// Negotiates a server session over a connected Unix domain socket.
    ///
    /// Unlike [`server`](Self::server), this transport supports direct
    /// [`OsHandle`](crate::handle::OsHandle) and
    /// [`OsSocket`](crate::handle::OsSocket) attachments.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Io`] on transport setup or I/O failure,
    /// [`Error::Auth`] if mutual key verification fails, or [`Error::Protocol`]
    /// if the peers cannot agree on framing or application protocol versions.
    pub async fn server_unix(self, stream: UnixStream) -> Result<server::Unbound, Error> {
        let (sender, receiver) = transport::unix::unix(stream)?;
        negotiate_server(
            transport::AnySender::Unix(sender),
            transport::AnyReceiver::Unix(receiver),
            self.limits,
            self.app_protocol(),
            self.server_auth(),
        )
        .await
    }

    #[cfg(any(windows, docsrs))]
    #[cfg_attr(docsrs, doc(cfg(windows)))]
    #[cfg_attr(all(docsrs, not(windows)), allow(private_interfaces))]
    /// Creates a server on the server end of a Windows named pipe.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Io`] on transport setup or I/O failure,
    /// [`Error::Auth`] if mutual key verification fails, or [`Error::Protocol`]
    /// if the peers cannot agree on framing or application protocol versions.
    ///
    /// # Safety
    ///
    /// `pipe` must be a valid, connected server-end named-pipe handle opened
    /// with `FILE_FLAG_OVERLAPPED` and not yet registered with an I/O
    /// completion port (such as Tokio's reactor).
    pub async unsafe fn server_named_pipe_server(
        self,
        pipe: OwnedHandle,
    ) -> Result<server::Unbound, Error> {
        #[cfg(windows)]
        {
            // SAFETY: caller upholds the overlapped unregistered pipe-handle invariants.
            let (sender, receiver) = unsafe { transport::windows::server_pipe(pipe, true) }?;
            negotiate_server(
                transport::AnySender::Windows(sender),
                transport::AnyReceiver::Windows(receiver),
                self.limits,
                self.app_protocol(),
                self.server_auth(),
            )
            .await
        }
        #[cfg(all(docsrs, not(windows)))]
        {
            let _ = (self, pipe);
            unreachable!()
        }
    }

    #[cfg(any(windows, docsrs))]
    #[cfg_attr(docsrs, doc(cfg(windows)))]
    #[cfg_attr(all(docsrs, not(windows)), allow(private_interfaces))]
    /// Creates a server on the client end of a Windows named pipe.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Io`] on transport setup or I/O failure,
    /// [`Error::Auth`] if mutual key verification fails, or [`Error::Protocol`]
    /// if the peers cannot agree on framing or application protocol versions.
    ///
    /// # Safety
    ///
    /// `pipe` must be a valid, connected client-end named-pipe handle opened
    /// with `FILE_FLAG_OVERLAPPED` and not yet registered with an I/O
    /// completion port (such as Tokio's reactor).
    pub async unsafe fn server_named_pipe_client(
        self,
        pipe: OwnedHandle,
    ) -> Result<server::Unbound, Error> {
        #[cfg(windows)]
        {
            // SAFETY: caller upholds the overlapped unregistered pipe-handle invariants.
            let (sender, receiver) = unsafe { transport::windows::client_pipe(pipe, true) }?;
            negotiate_server(
                transport::AnySender::Windows(sender),
                transport::AnyReceiver::Windows(receiver),
                self.limits,
                self.app_protocol(),
                self.server_auth(),
            )
            .await
        }
        #[cfg(all(docsrs, not(windows)))]
        {
            let _ = (self, pipe);
            unreachable!()
        }
    }
}

async fn negotiate_client(
    mut sender: transport::AnySender,
    mut receiver: transport::AnyReceiver,
    limits: Limits,
    #[cfg(windows)] peer_process: Option<OwnedHandle>,
    app_protocol: (&str, &[u16]),
    auth: Option<Auth>,
) -> Result<client::Unbound, Error> {
    // The RPC framing version itself is an implementation detail,
    // uninteresting once binding to `P` — only the application-protocol
    // version negotiated below is surfaced.
    let negotiated =
        fragment::negotiate(&mut sender, &mut receiver, &limits, app_protocol, auth).await?;
    receiver.set_max_handles_per_fragment(negotiated.limits.max_handles_per_fragment);
    Ok(client::Unbound::new(
        sender,
        receiver,
        negotiated.limits,
        #[cfg(windows)]
        peer_process,
        negotiated.app_protocol,
    ))
}

async fn negotiate_server(
    mut sender: transport::AnySender,
    mut receiver: transport::AnyReceiver,
    limits: Limits,
    app_protocol: (&str, &[u16]),
    auth: Option<Auth>,
) -> Result<server::Unbound, Error> {
    // The RPC framing version itself is an implementation detail,
    // uninteresting once binding to `P` — only the application-protocol
    // version negotiated below is surfaced.
    let negotiated =
        fragment::negotiate(&mut sender, &mut receiver, &limits, app_protocol, auth).await?;
    receiver.set_max_handles_per_fragment(negotiated.limits.max_handles_per_fragment);
    Ok(server::Unbound::new(
        sender,
        receiver,
        negotiated.limits,
        negotiated.app_protocol,
    ))
}
