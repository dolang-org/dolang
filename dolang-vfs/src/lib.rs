#![cfg_attr(docsrs, feature(doc_cfg))]
// The web backend opens nothing yet, so much of the shared machinery is never
// constructed there.
#![cfg_attr(web, allow(dead_code))]
//! Asynchronous filesystem and process operations over either a local or remote
//! target.
//!
//! [`Vfs`] performs operations in either the current process's environment or
//! through a remote `dolang-vfs` agent connected over a byte stream, Unix
//! domain socket, or Windows named pipe.
//!
//! Paths passed through [`Vfs`] are [`path::Path`] values. Their syntax belongs
//! to the target VFS rather than necessarily to the host running this code,
//! which lets a Unix host describe Windows paths and vice versa.
//!
//! # Module Overview
//!
//! - [`directory`] — asynchronous directory iteration.
//! - [`error`] — portable error kinds and native OS error codes.
//! - [`extension`](mod@extension) — typed, versioned VFS extensions (off-web).
//! - [`file`](mod@file) — open files, locks, extended attributes, and streams.
//! - [`glob`] — glob pattern compilation and tree walking.
//! - [`metadata`] — file and filesystem metadata and patches.
//! - [`path`] — target-syntax paths and alternate data stream specifiers.
//! - [`process`] — spawning, stdio pipes, termination policies, and process
//!   inspection.
//! - [`security`] — ownership identities, ACLs, and Windows security
//!   descriptors.
//! - [`server`] — RPC server sessions, Unix listeners, and reverse-connection
//!   [`server::Listener`].
//! - [`target`] — target operating-system and architecture descriptions.

#[cfg(all(test, not(web)))]
mod test_temp;

mod auth;
#[cfg(windows)]
use std::os::windows::io::OwnedHandle;
#[cfg(all(docsrs, not(windows)))]
struct OwnedHandle;
use dolang_winterop::security::{SecDesc, Sid};
#[cfg(not(web))]
use extension::Extension;
use futures::io::{AsyncRead, AsyncWrite};
use std::collections::HashMap;
/// Remote VFS client implementation.
#[cfg(not(web))]
mod client;
/// Uninhabited stand-ins for the remote client, which a web build has no
/// transport for, so the dispatch sites compile unchanged.
#[cfg(web)]
#[path = "client/stub.rs"]
mod client;
/// Local-process VFS implementation.
mod direct;
pub mod directory;
pub mod error;
pub mod extension;
pub mod file;
pub mod glob;
mod listener;
mod macos_acl;
pub mod metadata;
#[cfg(all(unix, not(web)))]
mod negotiate;
mod nfs4_acl;
pub mod path;
mod posix_acl;
pub mod process;
#[cfg(not(web))]
mod protocol;
pub mod security;
pub mod server;
mod session;
pub mod target;
#[cfg(windows)]
mod windows;

pub use auth::AuthKey;

/// The process's file mode creation mask, as [`init_umask`] read it.
#[cfg(unix)]
static UMASK: std::sync::OnceLock<metadata::Mode> = std::sync::OnceLock::new();

/// Records the process's file mode creation mask, for
/// [`Vfs::umask`] to report. Later calls do nothing. On targets without a
/// umask it does nothing.
///
/// The umask can only be read by setting it, so this sets it to 0 and back.
///
/// # Safety
///
/// No other thread may be running while this runs: one that creates a file
/// meanwhile would get it with the wrong permissions. As with
/// [`std::env::set_var`], call it at the start of `main`. The program must
/// also leave the umask alone afterward, or the recorded value goes stale.
pub unsafe fn init_umask() {
    #[cfg(unix)]
    UMASK.get_or_init(|| {
        // SAFETY: `umask` can't fail, and the caller guarantees that no other
        // thread observes the temporary value.
        let mask = unsafe {
            let mask = libc::umask(0);
            libc::umask(mask);
            mask
        };
        #[allow(clippy::useless_conversion, reason = "`mode_t` is `u16` on macOS")]
        let mask = u32::from(mask);
        metadata::Mode::from_bits_retain(mask)
    });
}

/// The umask [`init_umask`] recorded in this process.
#[cfg_attr(web, expect(dead_code))]
fn local_umask() -> Option<metadata::Mode> {
    #[cfg(unix)]
    return UMASK.get().copied();
    #[cfg(not(unix))]
    None
}

/// Options for [`Vfs::remove`].
///
/// Always carries a [`metadata::Stop`] boundary (defaulting to
/// [`metadata::Stop::Cross`]) so recursive removal cannot traverse mount or
/// reparse points unboundedly.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RemoveOptions {
    all: bool,
    ignore: bool,
    stop: metadata::Stop,
}

impl Default for RemoveOptions {
    fn default() -> Self {
        Self::new()
    }
}

impl RemoveOptions {
    /// Creates default removal options (non-recursive, errors on missing path,
    /// stops at [`metadata::Stop::Cross`]).
    #[must_use]
    pub const fn new() -> Self {
        Self {
            all: false,
            ignore: false,
            stop: metadata::Stop::Cross,
        }
    }

    /// Removes a directory and everything below it when `true`.
    #[must_use]
    pub const fn with_all(mut self, all: bool) -> Self {
        self.all = all;
        self
    }

    /// Ignores missing-path errors when `true`.
    #[must_use]
    pub const fn with_ignore(mut self, ignore: bool) -> Self {
        self.ignore = ignore;
        self
    }

    /// Sets where recursive removal stops descending.
    #[must_use]
    pub const fn with_stop(mut self, stop: metadata::Stop) -> Self {
        self.stop = stop;
        self
    }

    /// Returns whether removal is recursive.
    pub const fn all(self) -> bool {
        self.all
    }

    /// Returns whether missing-path errors are ignored.
    pub const fn ignore(self) -> bool {
        self.ignore
    }

    /// Returns where recursive removal stops descending.
    pub const fn stop(self) -> metadata::Stop {
        self.stop
    }
}

/// Options for [`Vfs::remove_dir`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct RemoveDirOptions {
    all: bool,
    ignore: bool,
}

impl RemoveDirOptions {
    /// Creates default directory-removal options.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            all: false,
            ignore: false,
        }
    }

    /// Removes empty parent directories as well when `true`.
    #[must_use]
    pub const fn with_all(mut self, all: bool) -> Self {
        self.all = all;
        self
    }

    /// Ignores missing-directory errors when `true`.
    #[must_use]
    pub const fn with_ignore(mut self, ignore: bool) -> Self {
        self.ignore = ignore;
        self
    }

    /// Returns whether empty parent directories are removed.
    pub const fn all(self) -> bool {
        self.all
    }

    /// Returns whether missing-directory errors are ignored.
    pub const fn ignore(self) -> bool {
        self.ignore
    }
}

/// Options for [`Vfs::copy`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct CopyOptions {
    all: bool,
    stop: Option<metadata::Stop>,
    follow: bool,
    merge: bool,
}

impl CopyOptions {
    /// Creates default copy options.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            all: false,
            stop: None,
            follow: false,
            merge: false,
        }
    }

    /// Copies a directory and everything below it when `true`.
    #[must_use]
    pub const fn with_all(mut self, all: bool) -> Self {
        self.all = all;
        self
    }

    /// Sets the crossing points recursion stops at, or `None` to descend into
    /// all of them.
    #[must_use]
    pub const fn with_stop(mut self, stop: Option<metadata::Stop>) -> Self {
        self.stop = stop;
        self
    }

    /// Follows symbolic links instead of copying them as links when `true`.
    #[must_use]
    pub const fn with_follow(mut self, follow: bool) -> Self {
        self.follow = follow;
        self
    }

    /// Merges directories into existing destination directories when `true`.
    #[must_use]
    pub const fn with_merge(mut self, merge: bool) -> Self {
        self.merge = merge;
        self
    }

    /// Returns whether copying is recursive.
    pub const fn all(self) -> bool {
        self.all
    }

    /// Returns the crossing points recursion stops at, if any.
    pub const fn stop(self) -> Option<metadata::Stop> {
        self.stop
    }

    /// Returns whether symbolic links are followed.
    pub const fn follow(self) -> bool {
        self.follow
    }

    /// Returns whether directories are merged into existing destinations.
    pub const fn merge(self) -> bool {
        self.merge
    }
}

/// Options for [`Vfs::move_path`].
///
/// Always carries a [`metadata::Stop`] boundary (defaulting to
/// [`metadata::Stop::Cross`]) for cross-device copy-and-remove, so removal
/// cannot traverse mount or reparse points unboundedly.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MoveOptions {
    all: bool,
    stop: metadata::Stop,
    merge: bool,
}

impl Default for MoveOptions {
    fn default() -> Self {
        Self::new()
    }
}

impl MoveOptions {
    /// Creates default move options (non-recursive, stops at
    /// [`metadata::Stop::Cross`], no merge).
    #[must_use]
    pub const fn new() -> Self {
        Self {
            all: false,
            stop: metadata::Stop::Cross,
            merge: false,
        }
    }

    /// Moves a directory and everything below it when `true`.
    #[must_use]
    pub const fn with_all(mut self, all: bool) -> Self {
        self.all = all;
        self
    }

    /// Sets where cross-device removal stops descending.
    #[must_use]
    pub const fn with_stop(mut self, stop: metadata::Stop) -> Self {
        self.stop = stop;
        self
    }

    /// Merges directories into existing destination directories when `true`.
    #[must_use]
    pub const fn with_merge(mut self, merge: bool) -> Self {
        self.merge = merge;
        self
    }

    /// Returns whether moving is recursive.
    pub const fn all(self) -> bool {
        self.all
    }

    /// Returns where cross-device removal stops descending.
    pub const fn stop(self) -> metadata::Stop {
        self.stop
    }

    /// Returns whether directories are merged into existing destinations.
    pub const fn merge(self) -> bool {
        self.merge
    }
}

/// Buffer size used when pumping bulk byte streams (stdio relays, file and
/// stdio trailer transfers).
///
/// Each remote read or write turns into one round trip, so the buffer size
/// sets how much data one round trip carries. A plain `copy`'s built-in 8 KiB
/// buffer makes that ratio disastrous for streaming; the copies here use
/// `copy_buf` over a buffer of this size instead. It matches the default
/// `dolang-rpc` maximum fragment size and the runtime's
/// `BYTE_STREAM_CHUNK_SIZE`, so a full buffer maps onto a single wire
/// fragment, and it also amortizes syscalls on purely local transfers.
const STREAM_CHUNK_SIZE: usize = 512 * 1024;

/// Largest range one `FileRead` request may ask for.
///
/// The server reads the whole requested range into memory *before* it responds,
/// so that a filesystem error becomes a structured failure in the response
/// rather than an aborted trailer with the `ErrorKind` lost. That makes the
/// requested length an allocation the peer controls, so it has to be bounded.
/// One chunk keeps a full reply inside a single wire fragment, matching what
/// the trailer pool already budgets per transfer.
///
/// Reads larger than this are not an error: both the request length and the
/// reply are clamped, and the caller sees an ordinary short read. Callers that
/// must have every byte loop, exactly as they already must around a short read
/// at any other layer.
const MAX_FILE_READ: usize = STREAM_CHUNK_SIZE;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SessionMode {
    Native,
    Remote,
}

#[derive(Clone)]
enum VfsInner {
    Client(client::Client),
    Direct(direct::Direct),
}

/// A filesystem and process-execution backend backed by either a remote client
/// or the local process.
///
/// Path arguments always use the target's syntax; consult [`Vfs::target`] when
/// selecting one for a remote VFS.
#[derive(Clone)]
pub struct Vfs {
    inner: VfsInner,
}

impl std::fmt::Debug for Vfs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Vfs")
            .field("direct", &self.is_direct())
            .field("session", &self.session())
            .field("os", &self.target().os())
            .finish_non_exhaustive()
    }
}

/// Compares by identity: two values are equal when they are clones of one
/// another, so they name the same session and share its state.
///
/// Remote backends are equal when they use the same connection and select the
/// same VFS through it; a nested VFS differs from the one whose connection it
/// rides. Two direct backends created apart are unequal even though both
/// reach the local process.
impl PartialEq for Vfs {
    fn eq(&self, other: &Self) -> bool {
        match (&self.inner, &other.inner) {
            (VfsInner::Client(a), VfsInner::Client(b)) => a.is_same_vfs(b),
            (VfsInner::Direct(a), VfsInner::Direct(b)) => a.is_same(b),
            _ => false,
        }
    }
}

impl Eq for Vfs {}

impl Vfs {
    fn from_client(client: client::Client) -> Self {
        Self {
            inner: VfsInner::Client(client),
        }
    }

    fn from_direct(direct: direct::Direct) -> Self {
        Self {
            inner: VfsInner::Direct(direct),
        }
    }

    /// Creates a VFS that accesses the local process directly.
    pub fn direct() -> error::Result<Self> {
        direct::Direct::new().map(Self::from_direct)
    }

    /// Starts an opaque-only VFS over a bidirectional byte stream.
    ///
    /// This transport cannot transfer native handles, so files, subprocesses,
    /// and stdio endpoints are represented by remote references and relays.
    pub async fn new<T>(stream: T) -> error::Result<Self>
    where
        T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        client::Client::new(stream).await.map(Self::from_client)
    }

    /// Starts an opaque-only VFS on separate reader and writer streams.
    ///
    /// This has the same opaque-only behavior as [`new`](Self::new).
    pub async fn new_split<R, W>(reader: R, writer: W) -> error::Result<Self>
    where
        R: AsyncRead + Send + 'static,
        W: AsyncWrite + Send + 'static,
    {
        client::Client::new_split(reader, writer)
            .await
            .map(Self::from_client)
    }

    /// Connects to an agent daemon at a Unix-domain socket path.
    ///
    /// This transport supports native file-descriptor transfer.
    #[cfg(unix)]
    #[cfg_attr(docsrs, doc(cfg(unix)))]
    pub async fn connect(path: impl AsRef<std::path::Path>) -> error::Result<Self> {
        client::Client::connect(path).await.map(Self::from_client)
    }

    /// Connects to an agent daemon at a Unix-domain socket path, proving
    /// knowledge of a pre-shared key.
    ///
    /// A socket that must be world-connectable cannot identify its peer from
    /// credentials alone, so `key` distinguishes the intended agent and
    /// client. Both ends must agree on the key.
    #[cfg(unix)]
    #[cfg_attr(docsrs, doc(cfg(unix)))]
    pub async fn connect_with_key(
        path: impl AsRef<std::path::Path>,
        key: Option<&AuthKey>,
    ) -> error::Result<Self> {
        client::Client::connect_with_key(path, key.map(AuthKey::rpc_key))
            .await
            .map(Self::from_client)
    }

    /// Connects using an existing Unix-domain stream.
    ///
    /// This transport supports native file-descriptor transfer.
    #[cfg(unix)]
    #[cfg_attr(docsrs, doc(cfg(unix)))]
    pub async fn from_stream(stream: tokio::net::UnixStream) -> error::Result<Self> {
        client::Client::from_stream(stream)
            .await
            .map(Self::from_client)
    }

    /// Starts a VFS on an already-connected Unix-domain socket file
    /// descriptor.
    ///
    /// This transport supports native file-descriptor transfer.
    #[cfg(unix)]
    #[cfg_attr(docsrs, doc(cfg(unix)))]
    pub async fn from_owned_fd(value: std::os::fd::OwnedFd) -> error::Result<Self> {
        client::Client::from_owned_fd(value)
            .await
            .map(Self::from_client)
    }

    /// Starts a VFS on an already-connected Unix-domain socket file
    /// descriptor, proving knowledge of a pre-shared key.
    #[cfg(unix)]
    #[cfg_attr(docsrs, doc(cfg(unix)))]
    pub async fn from_owned_fd_with_key(
        value: std::os::fd::OwnedFd,
        key: Option<&AuthKey>,
    ) -> error::Result<Self> {
        client::Client::from_owned_fd_with_key(value, key.map(AuthKey::rpc_key))
            .await
            .map(Self::from_client)
    }

    /// Starts a VFS on the server end of a connected Windows named pipe.
    ///
    /// # Safety
    ///
    /// - `pipe` must be a valid, connected server-end named-pipe handle opened
    ///   with `FILE_FLAG_OVERLAPPED` and not yet registered with an I/O
    ///   completion port (such as Tokio's reactor).
    /// - `server_process` must identify the trusted process at the other end of
    ///   the pipe. That process can transfer handles which this process adopts.
    #[cfg(any(windows, docsrs))]
    #[cfg_attr(docsrs, doc(cfg(windows)))]
    #[cfg_attr(all(docsrs, not(windows)), allow(private_interfaces))]
    pub async unsafe fn from_named_pipe_server(
        pipe: OwnedHandle,
        server_process: OwnedHandle,
    ) -> error::Result<Self> {
        #[cfg(windows)]
        {
            unsafe { client::Client::from_named_pipe_server(pipe, server_process) }
                .await
                .map(Self::from_client)
        }
        #[cfg(all(docsrs, not(windows)))]
        {
            let _ = (pipe, server_process);
            unreachable!()
        }
    }

    /// Returns whether this VFS accesses the local process directly.
    pub fn is_direct(&self) -> bool {
        matches!(&self.inner, VfsInner::Direct(_))
    }

    /// Stops a remote backend and ends the connection to it. Direct backends
    /// require no shutdown.
    ///
    /// The peer finishes shutting down once its incoming transport ends, so
    /// this consumes the VFS and closes the connection itself; a bare request
    /// would leave the peer waiting on a client with nothing left to say.
    /// When the request fails the connection is aborted instead, since a peer
    /// that could not answer may never close its own output. Nested sessions
    /// stop the whole chain: the peer closes its connection to the far end as
    /// it services the request.
    ///
    /// Clones share one session, so any that outlive this call can no longer
    /// issue requests.
    pub async fn stop(self) -> error::Result<()> {
        match self.inner {
            VfsInner::Client(client) => client.stop().await,
            VfsInner::Direct(_) => Ok(()),
        }
    }

    /// Gracefully closes a remote backend. Direct backends require no shutdown.
    ///
    /// This waits for the peer to close its outgoing transport and has no
    /// built-in timeout. Windows named pipes instead close the shared pipe
    /// after outgoing writes drain because they cannot half-close. Use
    /// [`Vfs::abort`] when the peer is uncooperative.
    pub async fn close(self) {
        match self.inner {
            VfsInner::Client(client) => client.close().await,
            VfsInner::Direct(_) => {}
        }
    }

    /// Abruptly closes a remote backend. Direct backends require no shutdown.
    pub async fn abort(self) {
        match self.inner {
            VfsInner::Client(client) => client.abort().await,
            VfsInner::Direct(_) => {}
        }
    }

    /// Calls a registered VFS extension, dispatching directly in-process or
    /// over RPC depending on which backend this `Vfs` wraps.
    #[cfg(not(web))]
    #[cfg_attr(docsrs, doc(cfg(not(web))))]
    pub async fn call_extension<T: Extension>(
        &self,
        request: T::Request,
    ) -> error::Result<T::Response> {
        match &self.inner {
            VfsInner::Client(client) => client.call_extension::<T>(request).await,
            VfsInner::Direct(direct) => direct.call_extension::<T>(request).await,
        }
    }

    /// Iterates the target's initial process environment.
    pub fn env(&self) -> Box<dyn Iterator<Item = (String, String)> + '_> {
        match &self.inner {
            VfsInner::Client(client) => client.env(),
            VfsInner::Direct(direct) => direct.env(),
        }
    }

    /// Returns the target's initial working directory.
    pub fn cwd(&self) -> path::Path<'_> {
        match &self.inner {
            VfsInner::Client(vfs) => vfs.cwd(),
            VfsInner::Direct(vfs) => vfs.cwd(),
        }
    }

    /// Returns the target process executable.
    pub fn current_exe(&self) -> path::Path<'_> {
        match &self.inner {
            VfsInner::Client(vfs) => vfs.current_exe(),
            VfsInner::Direct(vfs) => vfs.current_exe(),
        }
    }

    /// Returns target platform information.
    pub fn target(&self) -> &target::TargetInfo {
        match &self.inner {
            VfsInner::Client(vfs) => vfs.target(),
            VfsInner::Direct(vfs) => vfs.target(),
        }
    }

    /// Returns the target's initial security context.
    pub fn security(&self) -> &security::SecurityInfo {
        match &self.inner {
            VfsInner::Client(vfs) => vfs.security(),
            VfsInner::Direct(vfs) => vfs.security(),
        }
    }

    /// Returns the identity of this target session.
    ///
    /// Generated when the target's context was captured, so it distinguishes
    /// this session from any other — including an earlier session against the
    /// same machine. Values that are only meaningful against one target, such
    /// as [`process::ProcessInfo`], carry it so they cannot be quietly
    /// interpreted against a different one.
    pub fn session(&self) -> uuid::Uuid {
        match &self.inner {
            VfsInner::Client(vfs) => vfs.session(),
            VfsInner::Direct(vfs) => vfs.session(),
        }
    }

    /// Returns the process ID of the target process itself.
    ///
    /// The process serving this VFS — the local process for a direct
    /// target, the remote agent for a client — and for a chained target, the
    /// one at the far end that actually performs the work. Like any other PID
    /// from this target, it is only meaningful against
    /// [`session`](Self::session).
    pub fn pid(&self) -> u32 {
        match &self.inner {
            VfsInner::Client(vfs) => vfs.pid(),
            VfsInner::Direct(vfs) => vfs.pid(),
        }
    }

    /// Returns the target's file mode creation mask, or `None` where there is
    /// none or it is unknown.
    ///
    /// The mask is the one [`init_umask`] recorded in the process that serves
    /// the target, when the VFS was set up: this one for a direct VFS, or the
    /// agent's for a client. A process that never called it reports `None`.
    pub fn umask(&self) -> Option<metadata::Mode> {
        match &self.inner {
            VfsInner::Client(vfs) => vfs.umask(),
            VfsInner::Direct(vfs) => vfs.umask(),
        }
    }

    /// Enumerates the target's process table.
    ///
    /// Entries are produced lazily, and a process that exits partway through is
    /// skipped rather than reported. A record carries everything the target
    /// would report about that process — the same record
    /// [`describe_process`](Self::describe_process) would produce for it.
    pub async fn processes(&self) -> error::Result<process::Processes> {
        match &self.inner {
            VfsInner::Client(client) => client.processes().await,
            VfsInner::Direct(direct) => direct.processes().await,
        }
    }

    /// Describes the process that currently owns `pid`.
    ///
    /// The same record [`processes`](Self::processes) would produce for it,
    /// without enumerating the table to reach it and without holding the
    /// process open. Nothing pins the PID, so the record describes whatever
    /// owned it at the moment it was read — for an identity that can be
    /// checked, open a handle instead.
    ///
    /// Unlike [`open_process`](Self::open_process), this needs no rights over
    /// the process: on a Windows target the kernel's own processes cannot be
    /// opened by anyone, and this is the only route to what is known about
    /// them.
    pub async fn describe_process(&self, pid: u32) -> error::Result<process::ProcessInfo> {
        match &self.inner {
            VfsInner::Client(client) => client.describe_process(pid).await,
            VfsInner::Direct(direct) => direct.describe_process(pid).await,
        }
    }

    /// Opens a handle to the process a snapshot describes.
    ///
    /// Fails if the PID has been recycled since the snapshot was taken, or if
    /// the snapshot came from a different target session.
    pub async fn open_process_info(
        &self,
        info: &process::ProcessInfo,
    ) -> error::Result<process::Process> {
        if info.session() != self.session() {
            return Err(error::Error::new(
                error::ErrorKind::InvalidInput,
                "process record was captured from a different target",
            ));
        }
        self.open_process_raw(info.pid(), Some(info.start_time()))
            .await
    }

    /// Opens a handle to whatever process currently owns `pid`.
    ///
    /// The escape hatch for a PID that did not come from
    /// [`processes`](Self::processes) — read out of a pidfile, say. Nothing
    /// here can tell whether the PID still names what the caller meant; prefer
    /// [`open_process_info`](Self::open_process_info) when a snapshot is
    /// available.
    pub async fn open_process(&self, pid: u32) -> error::Result<process::Process> {
        self.open_process_raw(pid, None).await
    }

    pub(crate) async fn open_process_raw(
        &self,
        pid: u32,
        start: Option<process::StartTime>,
    ) -> error::Result<process::Process> {
        match &self.inner {
            VfsInner::Client(client) => client.open_process(pid, start).await,
            VfsInner::Direct(direct) => direct.open_process(pid, start).await,
        }
    }

    /// Returns supported VFS extension protocol versions.
    pub fn extensions(&self) -> &extension::ExtensionSet {
        match &self.inner {
            VfsInner::Client(vfs) => vfs.extensions(),
            VfsInner::Direct(vfs) => vfs.extensions(),
        }
    }

    /// Creates a file-open options builder.
    pub fn open_options(&self) -> file::OpenOptions<'_> {
        match &self.inner {
            VfsInner::Client(client) => file::OpenOptions::client(client.open_options()),
            VfsInner::Direct(direct) => file::OpenOptions::direct(direct.open_options()),
        }
    }

    /// Creates a command builder for `program`.
    pub fn command(&self, program: path::Path<'_>) -> process::Command<'_> {
        process::Command::new(self, program)
    }

    /// Connects to a VFS agent over a Unix-domain socket.
    ///
    /// `key` is an optional pre-shared key that both ends must prove knowledge
    /// of during negotiation. It is what identifies the intended agent when
    /// the socket's permissions cannot; the concrete client accepts the same
    /// key when connecting.
    pub async fn unix_socket(
        &self,
        path: path::Path<'_>,
        key: Option<&AuthKey>,
    ) -> error::Result<Vfs> {
        let key = key.map(AuthKey::as_bytes);
        match &self.inner {
            VfsInner::Client(client) => client.unix_socket(path, key).await,
            VfsInner::Direct(direct) => direct
                .unix_socket(path, key)
                .await
                .map_err(|error| error.with_path(path)),
        }
    }

    /// Binds a Unix-domain socket for a VFS agent to connect to.
    ///
    /// This reverses [`unix_socket`](Self::unix_socket): the socket exists and
    /// is connectable when this returns, before any agent starts, so the agent
    /// can be launched with `--connect` and needs to report nothing back. The
    /// path is resolved in this VFS; an existing file there is an error. `key`
    /// is the pre-shared key the agent must prove, as for `unix_socket`.
    ///
    /// `selinux_context` is the SELinux context to create the socket with,
    /// instead of the binding process's own. An agent's `connectto` is checked
    /// against the socket's context, not its file's, so this is how an agent in
    /// a confined domain, such as a container's, is allowed to connect.
    pub async fn listen_unix(
        &self,
        path: path::Path<'_>,
        key: Option<&AuthKey>,
        selinux_context: Option<&str>,
    ) -> error::Result<server::Listener> {
        let key = key.map(AuthKey::as_bytes);
        match &self.inner {
            VfsInner::Client(client) => client.listen_unix(path, key, selinux_context).await,
            VfsInner::Direct(direct) => direct
                .listen_unix(path, key, selinux_context)
                .await
                .map_err(|error| error.with_path(path)),
        }
    }

    /// Starts a Windows administrative VFS session.
    pub async fn windows_admin(
        &self,
        cwd: path::Path<'_>,
        env: HashMap<String, Option<String>>,
        elevate: bool,
    ) -> error::Result<Vfs> {
        match &self.inner {
            VfsInner::Client(client) => client.windows_admin(cwd, env, elevate).await,
            VfsInner::Direct(direct) => direct.windows_admin(cwd, env, elevate).await,
        }
    }

    /// Creates a connected writable and readable pipe endpoint.
    ///
    /// `buf_size` is a best-effort kernel buffer size hint. Backends that
    /// cannot honor the hint use their default buffer size.
    pub async fn pipe(
        &self,
        buf_size: Option<usize>,
    ) -> error::Result<(process::PipeSend, process::PipeRecv)> {
        match &self.inner {
            VfsInner::Client(client) => client.pipe(buf_size).await,
            VfsInner::Direct(direct) => direct.pipe(buf_size).await,
        }
    }

    /// Resolves a Unix user ID to a name.
    pub async fn user_name(&self, uid: u32) -> error::Result<String> {
        match &self.inner {
            VfsInner::Client(client) => client.user_name(uid).await,
            VfsInner::Direct(direct) => direct.user_name(uid).await,
        }
    }

    /// Resolves a Unix user name to an ID.
    pub async fn user_id(&self, name: &str) -> error::Result<u32> {
        match &self.inner {
            VfsInner::Client(client) => client.user_id(name).await,
            VfsInner::Direct(direct) => direct.user_id(name).await,
        }
    }

    /// Resolves a Unix group ID to a name.
    pub async fn group_name(&self, gid: u32) -> error::Result<String> {
        match &self.inner {
            VfsInner::Client(client) => client.group_name(gid).await,
            VfsInner::Direct(direct) => direct.group_name(gid).await,
        }
    }

    /// Resolves a Unix group name to an ID.
    pub async fn group_id(&self, name: &str) -> error::Result<u32> {
        match &self.inner {
            VfsInner::Client(client) => client.group_id(name).await,
            VfsInner::Direct(direct) => direct.group_id(name).await,
        }
    }

    /// Resolves a Windows SID to its account name.
    pub async fn sid_name(&self, sid: &Sid) -> error::Result<security::SidName> {
        match &self.inner {
            VfsInner::Client(client) => client.sid_name(sid).await,
            VfsInner::Direct(direct) => direct.sid_name(sid).await,
        }
    }

    /// Resolves a Windows account name to its SID.
    pub async fn account_name(&self, name: &str) -> error::Result<security::SidName> {
        match &self.inner {
            VfsInner::Client(client) => client.account_name(name).await,
            VfsInner::Direct(direct) => direct.account_name(name).await,
        }
    }

    /// Converts a principal ID from one representation to another (e.g. a
    /// Unix uid/gid to/from a macOS principal UUID).
    pub async fn resolve_principal_id(
        &self,
        input: security::PrincipalId,
        want: security::PrincipalIdKind,
    ) -> error::Result<security::PrincipalId> {
        match &self.inner {
            VfsInner::Client(client) => client.resolve_principal_id(input, want).await,
            VfsInner::Direct(direct) => direct.resolve_principal_id(input, want).await,
        }
    }

    /// Opens a directory iterator.
    pub async fn read_dir(&self, path: path::Path<'_>) -> error::Result<directory::ReadDir> {
        match &self.inner {
            VfsInner::Client(client) => client.read_dir(path).await,
            VfsInner::Direct(direct) => direct
                .read_dir(path)
                .await
                .map_err(|error| error.with_path(path)),
        }
    }

    /// Finds an executable using a target search path.
    pub async fn which(
        &self,
        program: path::Path<'_>,
        path: Option<&str>,
        cwd: Option<path::Path<'_>>,
    ) -> error::Result<Option<path::PathBuf>> {
        match &self.inner {
            VfsInner::Client(client) => client.which(program, path, cwd).await,
            VfsInner::Direct(direct) => direct.which(program, path, cwd).await,
        }
    }

    /// Resolves a target-specific well-known path.
    ///
    /// Returns `None` for a state directory on platforms without one. Other
    /// directory kinds return `Some` or an error.
    pub async fn well_known_path(
        &self,
        key: path::WellKnownPath,
        app: Option<&str>,
        env: &HashMap<String, Option<String>>,
    ) -> error::Result<Option<path::PathBuf>> {
        match &self.inner {
            VfsInner::Client(client) => client.well_known_path(key, app, env).await,
            VfsInner::Direct(direct) => direct.well_known_path(key, app, env).await,
        }
    }

    /// Clears target-side cached state.
    pub async fn clear_cache(&self) -> error::Result<()> {
        match &self.inner {
            VfsInner::Client(client) => client.clear_cache().await,
            VfsInner::Direct(direct) => direct.clear_cache().await,
        }
    }

    /// Lists extended attributes for a path.
    pub async fn xattrs(
        &self,
        path: path::Path<'_>,
        namespace: file::XattrNamespace<'_>,
        resolve: metadata::Resolve,
    ) -> error::Result<Vec<file::XattrEntry>> {
        match &self.inner {
            VfsInner::Client(client) => client.xattrs(path, namespace, resolve).await,
            VfsInner::Direct(direct) => direct
                .xattrs(path, namespace, resolve)
                .await
                .map_err(|error| error.with_path(path)),
        }
    }

    /// Lists alternate data streams for a path.
    pub async fn streams(
        &self,
        path: path::Path<'_>,
        resolve: metadata::Resolve,
    ) -> error::Result<Vec<file::StreamEntry>> {
        match &self.inner {
            VfsInner::Client(client) => client.streams(path, resolve).await,
            VfsInner::Direct(direct) => direct
                .streams(path, resolve)
                .await
                .map_err(|error| error.with_path(path)),
        }
    }

    /// Reads an extended attribute for a path.
    pub async fn xattr(
        &self,
        path: path::Path<'_>,
        name: &str,
        namespace: Option<&str>,
        resolve: metadata::Resolve,
    ) -> error::Result<Vec<u8>> {
        match &self.inner {
            VfsInner::Client(client) => client.xattr(path, name, namespace, resolve).await,
            VfsInner::Direct(direct) => direct
                .xattr(path, name, namespace, resolve)
                .await
                .map_err(|error| error.with_path(path)),
        }
    }

    /// Creates or replaces an extended attribute for a path.
    pub async fn set_xattr(
        &self,
        path: path::Path<'_>,
        name: &str,
        namespace: Option<&str>,
        value: &[u8],
        resolve: metadata::Resolve,
    ) -> error::Result<()> {
        match &self.inner {
            VfsInner::Client(client) => {
                client
                    .set_xattr(path, name, namespace, value, resolve)
                    .await
            }
            VfsInner::Direct(direct) => direct
                .set_xattr(path, name, namespace, value, resolve)
                .await
                .map_err(|error| error.with_path(path)),
        }
    }

    /// Removes an extended attribute from a path.
    pub async fn remove_xattr(
        &self,
        path: path::Path<'_>,
        name: &str,
        namespace: Option<&str>,
        resolve: metadata::Resolve,
    ) -> error::Result<()> {
        match &self.inner {
            VfsInner::Client(client) => client.remove_xattr(path, name, namespace, resolve).await,
            VfsInner::Direct(direct) => direct
                .remove_xattr(path, name, namespace, resolve)
                .await
                .map_err(|error| error.with_path(path)),
        }
    }

    /// Removes a file or link, or with [`RemoveOptions::all`], a directory and
    /// everything below it. Recursion stops at [`RemoveOptions::stop`]: an
    /// entry there is removed as itself, without descending into it. Removal
    /// never follows symbolic links.
    pub async fn remove(&self, path: path::Path<'_>, options: RemoveOptions) -> error::Result<()> {
        match &self.inner {
            VfsInner::Client(client) => {
                client
                    .remove(path, options.all, options.ignore, options.stop)
                    .await
            }
            VfsInner::Direct(direct) => direct
                .remove(path, options.all, options.ignore, options.stop)
                .await
                .map_err(|error| error.with_path(path)),
        }
    }

    /// Returns metadata, following every link.
    pub async fn metadata(&self, path: path::Path<'_>) -> error::Result<metadata::Metadata> {
        self.metadata_resolved(path, metadata::Resolve::Target)
            .await
    }

    /// Returns metadata, resolving the final component as `resolve` says.
    pub async fn metadata_resolved(
        &self,
        path: path::Path<'_>,
        resolve: metadata::Resolve,
    ) -> error::Result<metadata::Metadata> {
        match &self.inner {
            VfsInner::Client(client) => client.metadata(path, resolve).await,
            VfsInner::Direct(direct) => direct
                .metadata(path, resolve)
                .await
                .map_err(|error| error.with_path(path)),
        }
    }

    /// Returns filesystem metadata for a path.
    pub async fn fs_metadata(
        &self,
        path: path::Path<'_>,
        resolve: metadata::Resolve,
    ) -> error::Result<metadata::FsMetadata> {
        match &self.inner {
            VfsInner::Client(client) => client.fs_metadata(path, resolve).await,
            VfsInner::Direct(direct) => direct
                .fs_metadata(path, resolve)
                .await
                .map_err(|error| error.with_path(path)),
        }
    }

    /// Returns the ACL of the requested `kind` for a path. See
    /// [`file::File::acl`] for `default`'s meaning.
    pub async fn acl(
        &self,
        path: path::Path<'_>,
        kind: security::AclKind,
        default: bool,
        resolve: metadata::Resolve,
    ) -> error::Result<Option<security::Acl>> {
        match &self.inner {
            VfsInner::Client(client) => client.acl(path, kind, default, resolve).await,
            VfsInner::Direct(direct) => direct
                .acl(path, kind, default, resolve)
                .await
                .map_err(|error| error.with_path(path)),
        }
    }

    /// Sets or removes the ACL for a path. See [`file::File::set_acl`] for
    /// `default`'s meaning.
    pub async fn set_acl(
        &self,
        path: path::Path<'_>,
        kind: security::AclKind,
        acl: Option<&security::Acl>,
        default: bool,
        resolve: metadata::Resolve,
    ) -> error::Result<()> {
        match &self.inner {
            VfsInner::Client(client) => client.set_acl(path, kind, acl, default, resolve).await,
            VfsInner::Direct(direct) => direct
                .set_acl(path, kind, acl, default, resolve)
                .await
                .map_err(|error| error.with_path(path)),
        }
    }

    /// Returns the Windows security descriptor for a path.
    pub async fn sec_desc(
        &self,
        path: path::Path<'_>,
        mask: dolang_winterop::security::SecInfo,
        resolve: metadata::Resolve,
    ) -> error::Result<SecDesc> {
        match &self.inner {
            VfsInner::Client(client) => client.sec_desc(path, mask, resolve).await,
            VfsInner::Direct(direct) => direct
                .sec_desc(path, mask, resolve)
                .await
                .map_err(|error| error.with_path(path)),
        }
    }

    /// Replaces the Windows security descriptor for a path.
    pub async fn update_sec_desc(
        &self,
        path: path::Path<'_>,
        sec_desc: &SecDesc,
        resolve: metadata::Resolve,
    ) -> error::Result<()> {
        match &self.inner {
            VfsInner::Client(client) => client.update_sec_desc(path, sec_desc, resolve).await,
            VfsInner::Direct(direct) => direct
                .update_sec_desc(path, sec_desc, resolve)
                .await
                .map_err(|error| error.with_path(path)),
        }
    }

    /// Creates a directory, optionally including missing parents and setting
    /// the Unix creation mode.
    pub async fn create_dir(
        &self,
        path: path::Path<'_>,
        all: bool,
        mode: Option<metadata::Mode>,
    ) -> error::Result<()> {
        match &self.inner {
            VfsInner::Client(client) => client.create_dir(path, all, mode).await,
            VfsInner::Direct(direct) => direct
                .create_dir(path, all, mode)
                .await
                .map_err(|error| error.with_path(path)),
        }
    }

    /// Removes a directory.
    pub async fn remove_dir(
        &self,
        path: path::Path<'_>,
        options: RemoveDirOptions,
    ) -> error::Result<()> {
        match &self.inner {
            VfsInner::Client(client) => client.remove_dir(path, options.all, options.ignore).await,
            VfsInner::Direct(direct) => direct
                .remove_dir(path, options.all, options.ignore)
                .await
                .map_err(|error| error.with_path(path)),
        }
    }

    /// Copies a path, or with [`CopyOptions::all`], a directory and everything
    /// below it. Recursion stops at [`CopyOptions::stop`], or at nothing when
    /// it is `None`: an entry there is copied as itself. Symbolic links are
    /// copied as links, unless [`CopyOptions::follow`] is set: then links,
    /// `from` included, are followed, and what they lead to is copied.
    ///
    /// The copy keeps metadata as `cp -a` does, skipping what it can't keep:
    /// on Unix the mode, owner, times, xattrs and ACLs, but not the SELinux
    /// label; on Windows the attributes, streams, EAs, times, owner, DACL and,
    /// with privilege, SACL. Files linked to each other within the tree are
    /// linked to each other in the copy. FIFOs, sockets and device nodes are
    /// made anew; a device node needs privilege, and fails without it.
    ///
    /// With [`CopyOptions::merge`], a directory the copy would make that
    /// exists is copied into and given the source's metadata. Anything else in
    /// the way is removed first. A directory and a non-directory in the same
    /// place fail, and so does a symbolic link where the source has a
    /// directory: links in the destination are never followed.
    pub async fn copy(
        &self,
        from: path::Path<'_>,
        to: path::Path<'_>,
        options: CopyOptions,
    ) -> error::Result<()> {
        match &self.inner {
            VfsInner::Client(client) => {
                client
                    .copy(
                        from,
                        to,
                        options.all,
                        options.stop,
                        options.follow,
                        options.merge,
                    )
                    .await
            }
            VfsInner::Direct(direct) => direct
                .copy(
                    from,
                    to,
                    options.all,
                    options.stop,
                    options.follow,
                    options.merge,
                )
                .await
                .map_err(|error| error.with_paths(from, to)),
        }
    }

    /// Renames a path.
    pub async fn rename(
        &self,
        from: path::Path<'_>,
        to: path::Path<'_>,
        replace: bool,
    ) -> error::Result<()> {
        match &self.inner {
            VfsInner::Client(client) => client.rename(from, to, replace).await,
            VfsInner::Direct(direct) => direct
                .rename(from, to, replace)
                .await
                .map_err(|error| error.with_paths(from, to)),
        }
    }

    /// Moves a path, or with [`MoveOptions::all`], a directory and everything
    /// below it. A rename moves anything; across devices, the move copies and
    /// then removes, stopping at [`MoveOptions::stop`] as
    /// [`remove`](Self::remove) does, and checks first that the removal can
    /// succeed. The copy keeps metadata and links as [`copy`](Self::copy) does.
    ///
    /// With [`MoveOptions::merge`], a directory moved onto a directory merges
    /// into it as [`copy`](Self::copy) does, renaming each entry into place
    /// where it can.
    pub async fn move_path(
        &self,
        from: path::Path<'_>,
        to: path::Path<'_>,
        options: MoveOptions,
    ) -> error::Result<()> {
        match &self.inner {
            VfsInner::Client(client) => {
                client
                    .move_(from, to, options.all, options.stop, options.merge)
                    .await
            }
            VfsInner::Direct(direct) => direct
                .move_(from, to, options.all, options.stop, options.merge)
                .await
                .map_err(|error| error.with_paths(from, to)),
        }
    }

    /// Creates a symbolic link using `cwd` to interpret relative source paths.
    pub async fn symlink(
        &self,
        cwd: path::Path<'_>,
        src: path::Path<'_>,
        dst: path::Path<'_>,
    ) -> error::Result<()> {
        match &self.inner {
            VfsInner::Client(client) => client.symlink(cwd, src, dst).await,
            VfsInner::Direct(direct) => direct
                .symlink(cwd, src, dst)
                .await
                .map_err(|error| error.with_paths(src, dst)),
        }
    }

    /// Creates a hard link.
    pub async fn hard_link(&self, src: path::Path<'_>, dst: path::Path<'_>) -> error::Result<()> {
        match &self.inner {
            VfsInner::Client(client) => client.hard_link(src, dst).await,
            VfsInner::Direct(direct) => direct
                .hard_link(src, dst)
                .await
                .map_err(|error| error.with_paths(src, dst)),
        }
    }

    /// Creates a symbolic link to a directory.
    pub async fn symlink_dir(&self, src: path::Path<'_>, dst: path::Path<'_>) -> error::Result<()> {
        match &self.inner {
            VfsInner::Client(client) => client.symlink_dir(src, dst).await,
            VfsInner::Direct(direct) => direct
                .symlink_dir(src, dst)
                .await
                .map_err(|error| error.with_paths(src, dst)),
        }
    }

    /// Creates a symbolic link to a file.
    pub async fn symlink_file(
        &self,
        src: path::Path<'_>,
        dst: path::Path<'_>,
    ) -> error::Result<()> {
        match &self.inner {
            VfsInner::Client(client) => client.symlink_file(src, dst).await,
            VfsInner::Direct(direct) => direct
                .symlink_file(src, dst)
                .await
                .map_err(|error| error.with_paths(src, dst)),
        }
    }

    /// Returns metadata without following a final symbolic link.
    pub async fn symlink_metadata(
        &self,
        path: path::Path<'_>,
    ) -> error::Result<metadata::Metadata> {
        self.metadata_resolved(path, metadata::Resolve::Link).await
    }

    /// Applies a metadata patch to every path.
    pub async fn update_metadata(
        &self,
        paths: &[path::Path<'_>],
        patch: metadata::MetadataPatch,
    ) -> error::Result<()> {
        match &self.inner {
            VfsInner::Client(client) => client.update_metadata(paths, patch).await,
            VfsInner::Direct(direct) => direct.update_metadata(paths, patch).await,
        }
    }

    /// Resolves a path to its canonical absolute form.
    pub async fn canonicalize(&self, path: path::Path<'_>) -> error::Result<path::PathBuf> {
        match &self.inner {
            VfsInner::Client(client) => client.canonicalize(path).await,
            VfsInner::Direct(direct) => direct
                .canonicalize(path)
                .await
                .map_err(|error| error.with_path(path)),
        }
    }

    /// Returns the destination of a symbolic link.
    ///
    /// On Windows this reads only symbolic links, not junctions. A WSL
    /// symbolic link's destination is a Unix path.
    pub async fn read_link(&self, path: path::Path<'_>) -> error::Result<path::PathBuf> {
        match &self.inner {
            VfsInner::Client(client) => client.read_link(path).await,
            VfsInner::Direct(direct) => direct
                .read_link(path)
                .await
                .map_err(|error| error.with_path(path)),
        }
    }

    /// Returns the directory a Windows junction leads to.
    pub async fn read_junction(&self, path: path::Path<'_>) -> error::Result<path::PathBuf> {
        match &self.inner {
            VfsInner::Client(client) => client.read_junction(path).await,
            VfsInner::Direct(direct) => direct
                .read_junction(path)
                .await
                .map_err(|error| error.with_path(path)),
        }
    }

    /// Makes the empty directory `path` a Windows junction to the absolute
    /// path `target`, or with no target, removes its junction and leaves the
    /// directory. Removing does nothing to a directory that isn't a reparse
    /// point.
    pub async fn set_junction(
        &self,
        path: path::Path<'_>,
        target: Option<path::Path<'_>>,
    ) -> error::Result<()> {
        match &self.inner {
            VfsInner::Client(client) => client.set_junction(path, target).await,
            VfsInner::Direct(direct) => direct
                .set_junction(path, target)
                .await
                .map_err(|error| error.with_path(path)),
        }
    }

    /// Creates the directory `path` as a Windows junction to the absolute
    /// path `target`. This isn't atomic: the directory is created first, and
    /// removed again if it can't be made a junction.
    pub async fn create_junction(
        &self,
        path: path::Path<'_>,
        target: path::Path<'_>,
    ) -> error::Result<()> {
        match &self.inner {
            VfsInner::Client(client) => client.create_junction(path, target).await,
            VfsInner::Direct(direct) => direct
                .create_junction(path, target)
                .await
                .map_err(|error| error.with_paths(path, target)),
        }
    }

    /// Checks whether the process can access a path with the requested permissions.
    pub async fn access(&self, path: path::Path<'_>, mode: file::AccessFlags) -> error::Result<()> {
        match &self.inner {
            VfsInner::Client(client) => client.access(path, mode).await,
            VfsInner::Direct(direct) => direct
                .access(path, mode)
                .await
                .map_err(|error| error.with_path(path)),
        }
    }

    /// Expands glob patterns beneath `root`, or from the root of the
    /// filesystem for a pattern that starts with `/`. The syntax is that of
    /// [`glob`]. Matches are relative to `root`, sorted, and include `root`
    /// itself, as an empty path, when a pattern matches it. A path that
    /// several patterns match is returned once.
    ///
    /// Patterns that start from different places, a drive, the root of the
    /// filesystem or `root`, are walked one place after another, in that
    /// order. The matches from each place are sorted, unless
    /// [`glob::WalkOptions::unordered`] is set.
    ///
    /// The walk reads several directories at once, unless the matches are
    /// to be sorted and [`glob::WalkOptions::limit`] is set.
    ///
    /// What [`Patterns::exclude`](glob::Patterns::exclude) matches is left
    /// out, and a directory it matches isn't read.
    ///
    /// `root`, and what the pattern's leading literal components name, are
    /// followed when they are links and are never stopped at. Below them the
    /// walk follows [`glob::WalkOptions`].
    ///
    /// A directory that is missing, or isn't one, holds nothing. Other
    /// errors reading the tree fail, unless [`glob::WalkOptions::ignore`] is
    /// set.
    pub async fn glob(
        &self,
        patterns: impl Into<glob::Patterns>,
        root: path::Path<'_>,
        options: glob::WalkOptions,
    ) -> error::Result<Vec<path::PathBuf>> {
        let patterns = patterns.into();

        match &self.inner {
            VfsInner::Client(client) => client.glob(patterns, root, options).await,
            VfsInner::Direct(direct) => direct
                .glob(patterns, root, options)
                .await
                .map_err(|error| error.with_path(root)),
        }
    }

    /// As [`glob`](Self::glob), but the tree is walked as matches are taken
    /// from the result, so a caller that stops early doesn't pay for the
    /// rest of the walk. The walk can be some way ahead of the matches
    /// taken. It reads one directory at a time, unless
    /// [`glob::WalkOptions::unordered`] is set. An invalid pattern is an error
    /// here; an error reading the
    /// tree comes from the stream. A remote target sends the matches a page
    /// at a time and keeps the walk until the stream is closed or dropped.
    pub async fn glob_stream(
        &self,
        patterns: impl Into<glob::Patterns>,
        root: path::Path<'_>,
        options: glob::WalkOptions,
    ) -> error::Result<glob::Stream> {
        self.glob_open(patterns.into(), root, options, false).await
    }

    /// Opens a glob. `eager` says that every match is wanted before any is
    /// used, as [`glob`](Self::glob) wants them: the walk can then leave
    /// sorting to the end.
    pub(crate) async fn glob_open(
        &self,
        patterns: glob::Patterns,
        root: path::Path<'_>,
        options: glob::WalkOptions,
        eager: bool,
    ) -> error::Result<glob::Stream> {
        match &self.inner {
            VfsInner::Client(client) => client
                .glob_stream(patterns, root, options, eager)
                .await
                .map(glob::Stream::client),
            VfsInner::Direct(direct) => direct
                .glob_stream(&patterns, root, options, eager)
                .map(glob::Stream::direct)
                .map_err(|error| error.with_path(root)),
        }
    }
}

#[cfg(test)]
mod tests;
