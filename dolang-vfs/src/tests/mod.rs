#[cfg(not(web))]
mod basic;
#[cfg(not(web))]
mod direct;
#[cfg(not(web))]
mod extension;
#[cfg(not(web))]
mod pipe;
#[cfg(unix)]
mod preserve;
#[cfg(not(web))]
mod remote;
#[cfg(not(web))]
mod stream;
#[cfg(not(web))]
mod windows;

#[cfg(not(web))]
use tokio_util::compat::{Compat, TokioAsyncReadCompatExt as _};

/// One end of [`duplex`].
#[cfg(not(web))]
pub(crate) type Duplex = Compat<tokio::io::DuplexStream>;

/// An in-memory byte stream pair, as `tokio::io::duplex` makes, seen through
/// futures-io.
#[cfg(not(web))]
pub(crate) fn duplex(max_buf_size: usize) -> (Duplex, Duplex) {
    let (a, b) = tokio::io::duplex(max_buf_size);
    (a.compat(), b.compat())
}
