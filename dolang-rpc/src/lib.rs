#![cfg_attr(docsrs, feature(doc_cfg))]
//! Framed, multiplexed RPC sessions over asynchronous byte streams.
//!
//! Define a [`Protocol`], negotiate a transport with [`Builder`], inspect the
//! negotiated protocol name and version on the returned unbound endpoint, and
//! bind it to that [`Protocol`] to obtain a [`Client`] or [`Server`]. Both
//! peers may issue concurrent calls and stream raw byte trailers; see
//! [`server::CallContext`] for handling incoming requests and
//! [`client::Caller`] for issuing server-initiated callbacks.
//!
//! # Modules
//!
//! - [`auth`]: optional pre-shared key authentication during negotiation.
//! - [`client`]: [`Client`], [`client::Caller`], [`client::Call`],
//!   [`client::CallResult`], [`client::PayloadCredit`], and [`client::Unbound`].
//! - [`server`]: [`Server`], [`CallContext`], [`server::RequestCancelled`],
//!   and [`server::Unbound`].
//! - [`handle`]: [`handle::OsHandle`] and [`handle::OsSocket`] attachments for
//!   Unix domain sockets and Windows named pipes.
//! - [`session`]: session-scoped opaque handles ([`session::OpaqueResource`],
//!   [`session::Gift`], [`session::Cite`], [`session::OpaqueGuard`]).
//! - [`trailer`]: streaming byte trailers ([`trailer::TrailerSend`] and
//!   [`trailer::TrailerRecv`]) with automatic or manual credit release.
//!
//! # Runtime and I/O Traits
//!
//! Generic stream constructors and trailers use
//! [`futures::io::AsyncRead`] and [`futures::io::AsyncWrite`], and platform
//! constructors take `std` types (`std::os::unix::net::UnixStream` on Unix,
//! `std::os::windows::io::OwnedHandle` on Windows). Internally this crate runs
//! on Tokio, so operations must execute within a Tokio runtime; callers with
//! `tokio::io` streams can adapt them with `tokio_util::compat`.
//!
//! # Cancellation and Callbacks
//!
//! Dropping a [`client::Call`] sends best-effort cancellation to the peer;
//! handlers can observe cancellation without being dropped via
//! [`CallContext::cancel_guard`]. Clients can accept server-initiated reverse
//! calls by binding with [`client::Unbound::bind_with_handler`].
//!
//! ```no_run
//! use dolang_rpc::{Builder, Never, Protocol};
//! use serde::{Deserialize, Serialize};
//! use tokio_util::compat::TokioAsyncReadCompatExt as _;
//!
//! #[derive(Deserialize, Serialize)]
//! enum Request { Ping }
//! #[derive(Deserialize, Serialize)]
//! enum Response { Pong }
//! struct Example;
//! impl Protocol for Example {
//!     type Request = Request;
//!     type Response = Response;
//!     type CallbackRequest = Never;
//!     type CallbackResponse = Never;
//! }
//!
//! async fn run() -> Result<(), Box<dyn std::error::Error>> {
//!     let (client_io, server_io) = tokio::io::duplex(16 * 1024);
//!     let (client, server) = tokio::try_join!(
//!         Builder::new("example", &[1]).client(client_io.compat()),
//!         Builder::new("example", &[1]).server(server_io.compat()),
//!     )?;
//!
//!     let server = async {
//!         server.bind::<Example>().serve(async |mut context, request| {
//!             context.shutdown();
//!             match request {
//!                 Request::Ping => context.respond(Response::Pong),
//!             }
//!         }).await
//!     };
//!     let client = async {
//!         let response = client.bind::<Example>().call(Request::Ping).await?.into_response();
//!         assert!(matches!(response, Response::Pong));
//!         Ok::<_, dolang_rpc::Error>(())
//!     };
//!     let (server, client) = tokio::join!(server, client);
//!     server?;
//!     client?;
//!     Ok(())
//! }
//! ```

pub mod auth;
pub mod client;
mod driver;
mod endpoint;
#[cfg(target_os = "macos")]
mod escrow;
mod fragment;
pub mod handle;
mod serde;
pub mod server;
pub mod session;
pub mod trailer;
mod transport;
mod unbound;
mod window;

use std::io;

use ::serde::{Serialize, de::DeserializeOwned};
pub use client::Client;
pub use server::{CallContext, Server};
pub use unbound::Builder;

/// Per-lane concurrency, payload-quota, and trailer-window limits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct LaneLimits {
    pub max_concurrent_calls: usize,
    pub max_outstanding_payload: usize,
    pub trailer_session_window: usize,
}

impl Default for LaneLimits {
    fn default() -> Self {
        Self {
            max_concurrent_calls: 1024,
            max_outstanding_payload: 16 * 1024 * 1024,
            trailer_session_window: 16 * 1024 * 1024,
        }
    }
}

/// Configurable size and concurrency limits for a session. Not public — set
/// via [`Builder`]'s chainable setters instead.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Limits {
    /// Maximum size of one whole wire fragment, header included. Bounds how
    /// much of a large message is written per round-robin turn; the header
    /// is subtracted from this to get the actual payload budget per write.
    pub max_fragment_size: usize,
    /// Maximum size of one complete (reassembled) message's postcard
    /// payload, excluding any trailer.
    pub max_payload_size: usize,
    /// Maximum number of native handles attached to one wire fragment.
    pub max_handles_per_fragment: usize,
    /// Maximum number of native handles carried by one message.
    pub max_handles_per_message: usize,
    /// Maximum trailer fragment payload copied immediately by the receive
    /// driver when the consumer has not yet requested that fragment. Set to
    /// zero to disable copying nonempty fragments on this path.
    pub trailer_recv_copy_threshold: usize,
    /// Maximum trailer fragment payload copied immediately by the receive
    /// driver when the consumer is already waiting for that fragment. Set to
    /// zero to disable copying nonempty fragments on this path.
    pub trailer_recv_demand_copy_threshold: usize,
    /// Maximum trailer fragment payload copied into staging by
    /// `TrailerSend::poll_write` without first waiting for a transport grant.
    /// Set to zero to disable copying nonempty fragments on this path.
    pub trailer_send_copy_threshold: usize,
    /// How much retired trailer credit this end accumulates before returning
    /// it to the peer.
    ///
    /// Purely a local coalescing knob — it is not negotiated and bounds
    /// nothing. Larger values mean fewer `Kind::Credit` fragments and a
    /// coarser feedback signal; a few fragments' worth is the useful range.
    /// Credit is always flushed regardless once the trailer ends, the pool is
    /// exhausted, or a consumer is left waiting for bytes, so no value can
    /// stall a sender — including a sender that budgets the pool across its
    /// own trailers, which this end never learns about.
    pub trailer_credit_interval: usize,
    /// Per-lane limits for client-initiated (forward) calls.
    pub forward: LaneLimits,
    /// Per-lane limits for server-initiated (reverse) calls.
    pub reverse: LaneLimits,
}

impl Limits {
    /// Returns the concurrency, payload-quota, and trailer-window limits for
    /// `lane`.
    pub(crate) fn lane(&self, lane: fragment::Lane) -> LaneLimits {
        match lane {
            fragment::Lane::Client => self.forward,
            fragment::Lane::Server => self.reverse,
        }
    }
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_fragment_size: 512 * 1024,
            max_payload_size: 2 * 1024 * 1024,
            max_handles_per_fragment: 8,
            max_handles_per_message: 8,
            trailer_recv_copy_threshold: 64 * 1024,
            trailer_recv_demand_copy_threshold: 256 * 1024,
            trailer_send_copy_threshold: 64 * 1024,
            trailer_credit_interval: 256 * 1024,
            forward: LaneLimits::default(),
            reverse: LaneLimits::default(),
        }
    }
}

/// Maximum size of a `fragment::Kind::Negotiate` fragment, tolerated by both ends of a
/// connection regardless of their configured `Limits`. Negotiation must use a
/// fixed, transport-independent bound rather than `Limits::max_fragment_size`
/// because neither side knows what the peer will actually enforce until
/// negotiation completes. Not configurable — a future refactor must not tie
/// this to `Limits`.
pub(crate) const NEGOTIATE_FRAGMENT_SIZE: usize = 1024;

/// Maximum total size of a reassembled `fragment::Kind::Negotiate` message payload,
/// across all of its fragments. Bounds how much a peer can make the
/// receiving end buffer before negotiation (and with it, the negotiated
/// `Limits`) is in force. A real handshake payload — version blobs plus an
/// application-protocol name and version list — is at most a few hundred
/// bytes; this leaves generous headroom without allowing unbounded growth.
/// Not configurable, for the same reason as `NEGOTIATE_FRAGMENT_SIZE`.
pub(crate) const NEGOTIATE_MAX_PAYLOAD_SIZE: usize = 64 * 1024;

/// Uninhabited message type for one-way [`Protocol`]s that do not support
/// server-initiated callbacks.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, ::serde::Serialize, ::serde::Deserialize)]
pub enum Never {}

/// A family of messages exchanged by one RPC session.
///
/// Implement this marker trait once for each application protocol version
/// represented by distinct Rust request and response types. Both peers must
/// bind the negotiated connection to compatible implementations.
pub trait Protocol: Send + Sync + 'static {
    /// Messages sent by [`client::Client`] calls and received by
    /// [`server::Server`] handlers.
    type Request: Serialize + DeserializeOwned + Send + 'static;
    /// Messages returned by [`server::Server`] handlers and yielded by
    /// completed [`client::Call`]s.
    type Response: Serialize + DeserializeOwned + Send + 'static;
    /// Messages sent by server-initiated callbacks and received by client
    /// callback handlers. Set to [`Never`] for one-way protocols.
    type CallbackRequest: Serialize + DeserializeOwned + Send + 'static;
    /// Messages returned by client callback handlers and yielded by completed
    /// server-initiated [`client::Call`]s. Set to [`Never`] for one-way
    /// protocols.
    type CallbackResponse: Serialize + DeserializeOwned + Send + 'static;
}

/// An error from session establishment, transport, or an individual call.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The underlying transport failed.
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    /// Serializing an outgoing request or response failed.
    #[error("serialization error: {0}")]
    Serialize(String),
    /// Deserializing an incoming request or response failed.
    #[error("deserialization error: {0}")]
    Deserialize(String),
    /// The peer sent data that violates the RPC protocol.
    #[error("protocol error: {0}")]
    Protocol(String),
    /// A pre-shared key was rejected, missing, or unexpected.
    ///
    /// Covers both a locally supplied key that cannot be used (see
    /// [`AuthKey::new`](crate::auth::AuthKey::new)) and a peer that failed the check during negotiation.
    /// The message never includes key material.
    #[error("authentication error: {0}")]
    Auth(String),
    /// The local or peer session closed before the operation completed.
    #[error("connection closed")]
    ConnectionClosed,
    /// The peer cancelled this call before it received a response.
    #[error("request cancelled")]
    Cancelled,
    /// A requested transport capability is unavailable.
    ///
    /// Returned when an [`OsHandle`](crate::handle::OsHandle) or
    /// [`OsSocket`](crate::handle::OsSocket) is serialized over a session whose
    /// transport cannot carry native attachments (a generic byte-stream
    /// transport rather than a Unix-domain socket or a Windows named pipe).
    #[error("transport does not support direct handles")]
    UnsupportedCapability,
}

impl Error {
    pub(crate) fn copy(&self) -> Self {
        match self {
            Self::Io(e) => Self::Io(io::Error::new(e.kind(), e.to_string())),
            Self::Serialize(e) => Self::Serialize(e.clone()),
            Self::Deserialize(e) => Self::Deserialize(e.clone()),
            Self::Protocol(e) => Self::Protocol(e.clone()),
            Self::Auth(e) => Self::Auth(e.clone()),
            Self::ConnectionClosed => Self::ConnectionClosed,
            Self::Cancelled => Self::Cancelled,
            Self::UnsupportedCapability => Self::UnsupportedCapability,
        }
    }
}

#[cfg(test)]
mod tests;
