//! The network route of a VFS context: where network APIs open their sockets.
//!
//! A context routes networking to its target by default, like the files and
//! programs it reroutes. No VFS forwards networking yet, so outside the host a
//! network API raises unless the code that set up the context asked for split
//! networking, which routes network APIs to the host.

use std::path::PathBuf;

use dolang::runtime::{Error, Result, Strand};
use dolang_vfs::Vfs;

use crate::global::Tag;

/// Where a VFS context sends network APIs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NetworkRoute {
    /// The context's target, the same place files and programs go.
    #[default]
    Target,
    /// The interpreter's host, whatever the context's target is.
    Host,
}

/// The effective network route of the current context; see [`network`].
#[derive(Clone)]
pub enum Network {
    /// Sockets open in the interpreter process.
    Host,
    /// Sockets would open through this VFS, which can't forward them yet.
    Target(Vfs),
}

impl Network {
    /// Raises `std.UnsupportedError` unless the route reaches the host's
    /// network.
    pub fn require_host<'v, 's>(&self, strand: &mut Strand<'v, 's>) -> Result<'v, 's, ()> {
        match self {
            Network::Host => Ok(()),
            Network::Target(_) => Err(Error::unsupported(
                strand,
                "networking through a VFS other than the host's",
            )),
        }
    }
}

/// Returns the effective network route of the strand's current context.
///
/// The route is the host's when the context is the host's own VFS, or when
/// split networking is in effect. Network APIs consult it when they connect,
/// bind, resolve or send a request, and long-lived objects consult it when
/// they're created. An object that is already open stays usable in any
/// context.
pub fn network(strand: &Strand<'_, '_>) -> Network {
    // A VM without the shell extension has no VFS contexts.
    let Some(global) = strand.try_state::<Tag>() else {
        return Network::Host;
    };
    let local = global.local.get(strand);
    let vfs = local.vfs();
    if vfs.is_direct() || local.network() == NetworkRoute::Host {
        Network::Host
    } else {
        Network::Target(vfs)
    }
}

/// [`network`], then [`Network::require_host`].
pub fn require_host_network<'v, 's>(strand: &mut Strand<'v, 's>) -> Result<'v, 's, ()> {
    network(strand).require_host(strand)
}

/// Returns the strand's current directory if it is one of the host's, which
/// it isn't in a context that reroutes files. A network API that takes the
/// path of a host object, such as a Unix socket, resolves it against this.
pub fn host_cwd(strand: &Strand<'_, '_>) -> Option<PathBuf> {
    let Some(global) = strand.try_state::<Tag>() else {
        return std::env::current_dir().ok();
    };
    let local = global.local.get(strand);
    if !local.vfs().is_direct() {
        return None;
    }
    local.cwd().to_native().ok()
}
