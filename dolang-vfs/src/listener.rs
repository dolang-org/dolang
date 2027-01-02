//! Reverse connections: a client that binds a Unix socket and waits for an
//! agent to dial in, rather than dialing an agent that is already listening.
//!
//! Binding first means the socket is connectable before the agent starts, so
//! nothing has to tell the client when the agent is ready.

use crate::{Vfs, error::Result};

#[cfg(all(unix, not(web)))]
use crate::{
    client::Client,
    error::{Error, ErrorKind},
    negotiate::first_negotiated,
    session::ListenerMarker,
};
#[cfg(all(unix, not(web)))]
use dolang_rpc::{auth::AuthKey, session::Gift};
#[cfg(all(unix, not(web)))]
use tokio::{
    net::UnixListener,
    sync::{Mutex, watch},
};

/// A Unix socket bound for a VFS agent to connect to.
///
/// Created by [`Vfs::listen_unix`]. The listener is one-shot: the first
/// connection that completes the handshake (and proves the key, when one was
/// given) becomes the session [`accept`](Self::accept) returns, and the socket
/// is unlinked. Connections that fail the handshake are dropped without using
/// up the listener.
pub struct Listener {
    inner: ListenerInner,
}

impl std::fmt::Debug for Listener {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.inner {
            #[cfg(all(unix, not(web)))]
            ListenerInner::Local(_) => f.debug_tuple("Listener::Local").finish_non_exhaustive(),
            #[cfg(not(web))]
            ListenerInner::Opaque(_) => f.debug_tuple("Listener::Opaque").finish_non_exhaustive(),
            #[cfg(web)]
            _ => f.debug_struct("Listener").finish_non_exhaustive(),
        }
    }
}

enum ListenerInner {
    /// Accepts in this process, on a socket it bound or was handed.
    #[cfg(all(unix, not(web)))]
    Local(LocalListener),
    /// Accepts in the peer of a remote session, which relays the result.
    #[cfg(not(web))]
    Opaque(crate::client::OpaqueListener),
}

impl Listener {
    #[cfg(all(unix, not(web)))]
    pub(crate) fn local(listener: UnixListener, key: Option<AuthKey>, unlink: Unlink) -> Self {
        Self {
            inner: ListenerInner::Local(LocalListener {
                key,
                listener: Mutex::new(Some(listener)),
                closed: watch::channel(false).0,
                unlink,
            }),
        }
    }

    #[cfg(not(web))]
    pub(crate) fn opaque(listener: crate::client::OpaqueListener) -> Self {
        Self {
            inner: ListenerInner::Opaque(listener),
        }
    }

    /// Whether this process accepts, rather than a remote peer.
    #[cfg(all(test, unix))]
    pub(crate) fn is_local(&self) -> bool {
        match &self.inner {
            #[cfg(all(unix, not(web)))]
            ListenerInner::Local(_) => true,
            #[cfg(not(web))]
            ListenerInner::Opaque(_) => false,
        }
    }

    /// Waits for one agent to connect and complete the handshake, and returns
    /// its session.
    ///
    /// Dropping the future abandons connections still negotiating and leaves
    /// the listener usable. Accepting on a listener that is closed, or that
    /// has already produced its session, fails with
    /// [`ErrorKind::NotConnected`](crate::error::ErrorKind::NotConnected).
    pub async fn accept(&self) -> Result<Vfs> {
        // A place, not a reference: on the web there is no variant to match.
        match self.inner {
            #[cfg(all(unix, not(web)))]
            ListenerInner::Local(ref listener) => listener.accept().await,
            #[cfg(not(web))]
            ListenerInner::Opaque(ref listener) => listener.accept().await,
        }
    }

    /// Stops listening and unlinks the socket, if it is still there.
    ///
    /// A pending [`accept`](Self::accept) fails. Closing again does nothing.
    pub async fn close(&self) -> Result<()> {
        // A place, not a reference: on the web there is no variant to match.
        match self.inner {
            #[cfg(all(unix, not(web)))]
            ListenerInner::Local(ref listener) => listener.close().await,
            #[cfg(not(web))]
            ListenerInner::Opaque(ref listener) => listener.close().await,
        }
    }
}

/// How a local listener's path goes away.
#[cfg(all(unix, not(web)))]
pub(crate) enum Unlink {
    /// This process bound the path.
    Local(std::path::PathBuf),
    /// The peer of `client` bound it and handed over the socket. The path is
    /// resolved in the peer's filesystem namespace, so only the peer can
    /// unlink it, which it does when `owner` is closed or released.
    Remote {
        client: Client,
        owner: Gift<ListenerMarker>,
    },
}

#[cfg(all(unix, not(web)))]
impl Unlink {
    async fn run(&self) -> Result<()> {
        match self {
            Self::Local(path) => match std::fs::remove_file(path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                result => Ok(result?),
            },
            Self::Remote { client, owner } => client.close_listener(owner).await,
        }
    }
}

#[cfg(all(unix, not(web)))]
pub(crate) struct LocalListener {
    key: Option<AuthKey>,
    /// The socket, until it produces a session or is closed. Held across an
    /// accept, so accepts run one at a time.
    listener: Mutex<Option<UnixListener>>,
    /// Set by [`close`](Self::close), to wake an accept holding the socket.
    closed: watch::Sender<bool>,
    unlink: Unlink,
}

#[cfg(all(unix, not(web)))]
fn closed_error() -> Error {
    Error::new(ErrorKind::NotConnected, "listener closed")
}

#[cfg(all(unix, not(web)))]
impl LocalListener {
    async fn accept(&self) -> Result<Vfs> {
        let mut closed = self.closed.subscribe();
        let mut guard = tokio::select! {
            guard = self.listener.lock() => guard,
            _ = closed.wait_for(|closed| *closed) => return Err(closed_error()),
        };
        let listener = guard.as_ref().ok_or_else(closed_error)?;
        let key = self.key;
        let negotiate =
            first_negotiated(listener, move |stream| Client::from_std_stream(stream, key));
        // Only the wait races `close`: once a session exists it is returned,
        // whatever happens to the listener afterwards.
        let client = tokio::select! {
            client = negotiate => client,
            _ = closed.wait_for(|closed| *closed) => return Err(closed_error()),
        };
        guard.take();
        drop(guard);
        // The session is established, so failing to unlink must not cost it.
        // A remote owner that could not be closed is still released when it
        // drops, and the peer unlinks then.
        let _ = self.unlink.run().await;
        Ok(Vfs::from_client(client))
    }

    async fn close(&self) -> Result<()> {
        self.closed.send_replace(true);
        let live = self.listener.lock().await.take().is_some();
        if live {
            self.unlink.run().await
        } else {
            Ok(())
        }
    }
}

#[cfg(all(unix, not(web)))]
impl Drop for LocalListener {
    fn drop(&mut self) {
        if let (Some(_), Unlink::Local(path)) = (self.listener.get_mut(), &self.unlink) {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Binds a Unix listener at `path`, giving the socket `selinux_context`
/// instead of the process's own SELinux context when one is given.
///
/// A socket's SELinux context is fixed when it is created, and it is what a
/// peer's `connectto` is checked against; relabeling the bound file does not
/// change it.
#[cfg(all(unix, not(web)))]
pub(crate) fn bind_unix(
    path: &std::path::Path,
    selinux_context: Option<&str>,
) -> std::io::Result<std::os::unix::net::UnixListener> {
    let Some(context) = selinux_context else {
        return std::os::unix::net::UnixListener::bind(path);
    };
    #[cfg(target_os = "linux")]
    {
        let _sockcreate = SockCreate::set(context)?;
        std::os::unix::net::UnixListener::bind(path)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (path, context);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "SELinux socket contexts are only supported on Linux",
        ))
    }
}

/// The calling thread's SELinux context for new sockets, reset to the
/// process's own context on drop. This is the interface libselinux's
/// `setsockcreatecon` uses.
#[cfg(target_os = "linux")]
struct SockCreate;

#[cfg(target_os = "linux")]
impl SockCreate {
    const ATTR: &str = "/proc/thread-self/attr/sockcreate";

    fn set(context: &str) -> std::io::Result<Self> {
        std::fs::write(Self::ATTR, context).map_err(|error| {
            std::io::Error::new(
                error.kind(),
                format!("cannot set SELinux socket context {context:?}: {error}"),
            )
        })?;
        Ok(Self)
    }
}

#[cfg(target_os = "linux")]
impl Drop for SockCreate {
    fn drop(&mut self) {
        // A context that begins with NUL resets it.
        let _ = std::fs::write(Self::ATTR, b"\0");
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::{SockCreate, bind_unix};

    /// Binds with the thread's own context, which policy always allows, and
    /// checks that the thread creates sockets with its own context afterwards.
    #[test]
    fn bind_unix_resets_sockcreate() {
        let selinux = std::fs::read_to_string("/sys/kernel/security/lsm")
            .is_ok_and(|lsms| lsms.trim_end().split(',').any(|lsm| lsm == "selinux"));
        if !selinux {
            return;
        }
        let current = std::fs::read_to_string("/proc/thread-self/attr/current").unwrap();
        let current = current.trim_end_matches(['\0', '\n']);
        let dir = crate::test_temp::tempdir().unwrap();
        let path = dir.path().join("socket");
        bind_unix(&path, Some(current)).unwrap();
        assert!(path.exists());
        let sockcreate = std::fs::read(SockCreate::ATTR).unwrap();
        assert!(sockcreate.iter().all(|&byte| byte == 0), "{sockcreate:?}");
    }
}
