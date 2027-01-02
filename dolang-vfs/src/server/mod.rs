//! VFS agent server and reverse-connection listeners.

pub use crate::listener::Listener;

#[cfg(not(web))]
mod imp;

#[cfg(not(web))]
#[cfg_attr(docsrs, doc(cfg(not(web))))]
pub use imp::Server;

#[cfg(all(unix, not(web)))]
#[cfg_attr(docsrs, doc(cfg(unix)))]
pub use imp::ServerListener;
