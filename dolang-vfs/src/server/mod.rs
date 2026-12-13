use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

#[cfg(unix)]
use std::{io, path::Path};

use std::{future::poll_fn, process::Stdio};

use bytes::{Buf, BytesMut};
#[cfg(unix)]
use dolang_rpc::auth::AuthKey;
use dolang_rpc::{
    handle::{DefaultHandle, OsHandle},
    server::CallContext,
    session::{Cite, Gift, OpaqueGuard, OpaqueResource},
};
use dolang_winterop::security::SecDesc;
use futures::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, copy_buf};
#[cfg(unix)]
use std::os::unix::io::OwnedFd;
#[cfg(windows)]
use tokio::net::windows::named_pipe::NamedPipeClient;
#[cfg(all(docsrs, not(windows)))]
struct NamedPipeClient;
use tokio::sync::{Mutex, watch};
#[cfg(unix)]
use tokio::{
    net::{UnixListener, UnixStream, unix::SocketAddr},
    task::{JoinError, JoinSet},
    time::timeout,
};

#[cfg(unix)]
use crate::negotiate::NEGOTIATE_TIMEOUT;
use crate::{
    MAX_FILE_READ, STREAM_CHUNK_SIZE, SessionMode, Vfs,
    directory::ReadDir,
    error::{Error, ErrorKind, Result},
    extension::{self, ExtContext},
    file::XattrEntry,
    file::{AccessFlags, CopyDest, CopyMode, File, FileLock, FileLockRequest, StreamEntry},
    glob,
    metadata::{FsMetadata, Metadata},
    path,
    process::{
        Child, Command, PipeRecv, PipeSend, Process, ProcessInfo, ProcessStatus, Processes, Signal,
        StartTime,
    },
    protocol::{
        AccessRequest, AclRequest, CanonicalizeRequest, ChildExit, CopyRequest, CreateDirRequest,
        CreateJunctionRequest, ExtensionRequest, ExtensionResponse, FsMetadataRequest, GlobRequest,
        HardLinkRequest, ListenUnixRequest, MetadataRequest, MoveRequest, OpenFlags, OpenHandle,
        OpenListenerHandle, OpenRequest, OpenVfsHandle, PipeResponse, ProcessPage, QueryResponse,
        ReadDirPage, ReadJunctionRequest, ReadLinkRequest, RemoveDirRequest, RemoveRequest,
        RenameRequest, Request, RequestKind, ResponseKind, SecDescRequest, SetAclRequest,
        SetJunctionRequest, SetXattrRequest, SpawnRequest, StdioRecvTarget, StdioSendTarget,
        StreamsRequest, SymlinkKind, SymlinkRequest, UnixVfsRequest, UpdateMetadataRequest,
        UpdateSecDescRequest, VfsProtocol, WellKnownPathRequest, WindowsAdminRequest,
        XattrNamespaceRequest, XattrRequest, XattrsRequest, rpc_builder,
    },
    security::{Acl, AclKind},
    session::{
        ChildMarker, FileLockMarker, FileMarker, GlobMarker, ListenerMarker, ProcessEnumMarker,
        ProcessMarker, ReadDirMarker, StdioRecvMarker, StdioSendMarker, VfsMarker,
    },
};

#[derive(Clone)]
struct Connection {
    server: Arc<ServerState>,
    mode: SessionMode,
    drain: Arc<Drain>,
}

/// Tracks outstanding stdio receivers so a stop request can drain them.
///
/// A stop request must not sever the connection while a peer is still relaying
/// from a pipe receiver it obtained from this session: a stdio relay may
/// outlive the lexical scope of the session it was created in, since pipe
/// negotiation decides which side of a cross-domain pipeline ends up owning it.
/// Instead, a stop marks the session as stopping (so no *new* endpoints can be
/// created) and waits for the receivers already handed out to be closed.
/// Senders do not delay shutdown: their destination is going away, and waiting
/// for them can cycle with a relay waiting for transport EOF before closing.
struct Drain {
    /// Outstanding endpoint count in the upper bits, stopping flag in the LSB.
    state: AtomicUsize,
    done: watch::Sender<bool>,
}

impl Drain {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: AtomicUsize::new(0),
            done: watch::channel(false).0,
        })
    }

    /// Reserves `count` endpoints, or fails if the session is stopping.
    ///
    /// The check and the increment are separate non-atomic steps, which is
    /// sound because every handler for a connection runs as a future on the
    /// single serve task: no other handler can observe or modify the state
    /// between them, since there is no await point in between. A stop landing
    /// just after a successful reservation is equivalent to one landing just
    /// before it, and either way the drain waits for those endpoints.
    fn try_acquire(&self, count: usize) -> bool {
        if self.state.load(Ordering::Acquire) & 1 != 0 {
            return false;
        }
        self.state.fetch_add(count << 1, Ordering::Relaxed);
        true
    }

    /// Returns `count` endpoints, completing the drain if it goes idle.
    fn release(&self, count: usize) {
        // The stopping flag plus exactly `count` endpoints means the drain has
        // just gone idle after a stop was requested.
        if self.state.fetch_sub(count << 1, Ordering::AcqRel) == (count << 1) | 1 {
            self.done.send_replace(true);
        }
    }

    /// Marks the session as stopping, completing the drain if it is already idle.
    fn begin_stop(&self) {
        if self.state.fetch_or(1, Ordering::AcqRel) == 0 {
            self.done.send_replace(true);
        }
    }

    /// Waits for a stop to be requested and all outstanding endpoints to close.
    async fn wait(&self) {
        let _ = self.done.subscribe().wait_for(|done| *done).await;
    }
}

/// A reserved drain slot, returned when the endpoint holding it dies.
///
/// Accounting rides the endpoint's own lifetime rather than any particular
/// message, so an endpoint reaches the drain exactly once however it ends:
/// explicitly closed, consumed by a spawn, or released because the peer
/// dropped the last opaque naming it.
struct DrainSlot(Arc<Drain>);

impl Drop for DrainSlot {
    fn drop(&mut self) {
        self.0.release(1);
    }
}

struct RetainedVfs {
    vfs: Vfs,
}

impl RetainedVfs {
    fn plain(vfs: Vfs) -> Self {
        Self { vfs }
    }
}

impl OpaqueResource for RetainedVfs {
    type Marker = VfsMarker;
}

enum RetainedListener {
    /// A listener this server accepts on, relaying the session.
    Listener(crate::Listener),
    /// The path of a socket whose descriptor went to the peer. Only the path
    /// stays here, because the peer cannot unlink it: it is resolved in this
    /// server's filesystem namespace.
    #[cfg(unix)]
    Path(BoundPath),
}

impl OpaqueResource for RetainedListener {
    type Marker = ListenerMarker;
}

impl RetainedListener {
    /// The listener this server accepts on, unless the socket went to the peer.
    fn accepting(&self) -> Result<&crate::Listener> {
        match self {
            Self::Listener(listener) => Ok(listener),
            #[cfg(unix)]
            Self::Path(_) => Err(Error::new(
                ErrorKind::InvalidInput,
                "listener was handed to the peer to accept on",
            )),
        }
    }
}

/// Unlinks a socket path once, when closed or dropped.
#[cfg(unix)]
struct BoundPath {
    path: std::path::PathBuf,
    live: std::sync::atomic::AtomicBool,
}

#[cfg(unix)]
impl BoundPath {
    fn unlink(&self) -> io::Result<()> {
        if !self.live.swap(false, Ordering::AcqRel) {
            return Ok(());
        }
        match std::fs::remove_file(&self.path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }
}

#[cfg(unix)]
impl Drop for BoundPath {
    fn drop(&mut self) {
        let _ = self.unlink();
    }
}

/// Reads the whole of `len` bytes at `offset`, or as much as exists.
///
/// Deliberately buffers the entire answer instead of streaming it: the response
/// header goes out first and is the only place a structured error can be
/// reported, so the read has to have already succeeded by the time it is sent.
/// `len` is bounded by [`MAX_FILE_READ`] at the call site, which is what makes
/// buffering it whole affordable.
///
/// One [`File::read_at`] may come up short for reasons other than the end
/// of the file — a nested remote file clamps at one chunk, and a positional read
/// is permitted to be short in general — so this loops rather than treating the
/// first short read as the end.
async fn read_file_range(file: &File, offset: u64, len: usize) -> Result<BytesMut> {
    let mut buf = BytesMut::with_capacity(len);
    while buf.len() < len {
        let at = offset + buf.len() as u64;
        if file.read_at(&mut buf, at).await? == 0 {
            break;
        }
    }
    // `read_at` fills the spare capacity, which the allocator may have rounded
    // up past `len`. Delivering those extra bytes would be a protocol violation
    // on the peer's side, so trim back to what was asked for.
    buf.truncate(len);
    Ok(buf)
}

/// Accumulates up to one chunk from `trailer`, or `None` at its end.
///
/// Bounds how much of a write is held in memory at once: the peer may submit a
/// trailer far larger than a chunk, and the positional write it feeds wants an
/// owned buffer.
async fn next_trailer_chunk(
    trailer: &mut dolang_rpc::trailer::TrailerRecv,
) -> Result<Option<BytesMut>> {
    let mut buf = BytesMut::with_capacity(STREAM_CHUNK_SIZE);
    while buf.len() < STREAM_CHUNK_SIZE {
        let want = STREAM_CHUNK_SIZE - buf.len();
        let spare = &mut buf.spare_capacity_mut()[..want];
        let read = poll_fn(|cx| trailer.poll_read_uninit(cx, spare)).await?;
        if read == 0 {
            break;
        }
        // SAFETY: the trailer initialized `read` bytes of the spare capacity.
        unsafe { buf.set_len(buf.len() + read) };
    }
    Ok((!buf.is_empty()).then_some(buf))
}

struct RetainedFile(File);

/// A lock the peer still holds, addressed by its own opaque handle.
///
/// Not wrapped in a mutex: releasing is the only thing ever done with one, and
/// that unregisters the lock first, so the releasing task has it by value and
/// no other task can still reach it.
struct RetainedFileLock(FileLock);

impl OpaqueResource for RetainedFileLock {
    type Marker = FileLockMarker;
}

struct RetainedReadDir(Mutex<ReadDir>);

impl OpaqueResource for RetainedReadDir {
    type Marker = ReadDirMarker;
}

struct RetainedGlob(Mutex<glob::Stream>);

impl OpaqueResource for RetainedGlob {
    type Marker = GlobMarker;
}

struct RetainedProcesses(Mutex<Processes>);

impl OpaqueResource for RetainedProcesses {
    type Marker = ProcessEnumMarker;
}

/// A process handle the peer still holds.
///
/// Unlike [`RetainedChild`] this needs no mutex: none of the operations on a
/// [`Process`] mutate it, so concurrent calls on the same handle are safe. That
/// matters more than it looks — a `wait` can be outstanding for the life of the
/// process, and a mutex here would make `terminate` on the same handle
/// unreachable until it returned.
struct RetainedProcess(Process);

impl OpaqueResource for RetainedProcess {
    type Marker = ProcessMarker;
}

impl OpaqueResource for RetainedFile {
    type Marker = FileMarker;
}

struct RetainedStdioSend {
    stdio: Mutex<PipeSend>,
}

impl OpaqueResource for RetainedStdioSend {
    type Marker = StdioSendMarker;
}

struct RetainedStdioRecv {
    stdio: Mutex<PipeRecv>,
    /// Returned to the drain when the endpoint dies, however it ends.
    _slot: DrainSlot,
}

impl OpaqueResource for RetainedStdioRecv {
    type Marker = StdioRecvMarker;
}

struct RetainedChild {
    child: Mutex<Child>,
    /// The files the child was given, whose final positions go back to the
    /// peer with its exit.
    files: Vec<File>,
}

/// Reports a child's exit along with where it left `files`.
fn child_exit(status: ProcessStatus, files: &[File]) -> ChildExit {
    let positions = files
        .iter()
        .map(|file| file.inner.position().load(Ordering::Relaxed))
        .collect();
    ChildExit { status, positions }
}

impl OpaqueResource for RetainedChild {
    type Marker = ChildMarker;
}

struct ServerState {
    vfs: Vfs,
    #[cfg(unix)]
    shutdown_tx: watch::Sender<()>,
}

/// Rough payload budget for one page of a glob's matches, counted in bytes
/// of path. A page is also no more than the walk finds in one stretch.
const GLOB_PAGE_BYTES: usize = 64 * 1024;

/// Rough payload budget for one page of a process enumeration.
///
/// Process records vary by more than an order of magnitude — a kernel thread
/// carries a short name and nothing else, a build tool's command line can run
/// to kilobytes — so a fixed entry count would make the page size unpredictable
/// in exactly the case that matters. Budgeting bytes instead keeps a page's
/// cost bounded regardless of what is running on the target.
const PROCESS_PAGE_BYTES: usize = 64 * 1024;

/// Hard entry cap for one page, so a table of uniformly tiny records still
/// yields to the caller at a sane interval instead of being sent whole.
const PROCESS_PAGE_ENTRIES: usize = 512;

/// Estimates a record's encoded size for [`PROCESS_PAGE_BYTES`].
///
/// Deliberately approximate: it exists to stop one page from being megabytes,
/// and paying a serialization pass per entry to find out exactly would cost
/// more than the imprecision does.
fn process_info_size(info: &ProcessInfo) -> usize {
    const FIXED: usize = 64;
    let strings = info.name().len()
        + info.exe().map_or(0, |path| path.as_str().len())
        + info.cwd().map_or(0, |path| path.as_str().len())
        + info
            .command_line()
            .map_or(0, |args| args.iter().map(|arg| arg.len() + 1).sum::<usize>())
        // On a Windows target the command line is carried twice, split and
        // whole, so it counts twice against the page budget.
        + info
            .windows_command_line()
            .ok()
            .flatten()
            .map_or(0, str::len);
    // Only one of these applies on any given target, and the accessor for the
    // other reports that rather than returning nothing to measure.
    let identity = info
        .identity()
        .ok()
        .flatten()
        .map_or(0, |identity| 16 + identity.groups().len() * 4);
    // A token carries several SIDs plus one per group, each a variable-length
    // structure; groups dominate.
    let token = info
        .token()
        .ok()
        .flatten()
        .map_or(0, |token| 128 + token.groups().len() * 48);
    FIXED + strings + identity + token
}

/// VFS agent server.
///
/// Construct a connected server with [`new`](Self::new) or
/// [`new_split`](Self::new_split) and call [`serve`](Self::serve). On Unix,
/// `bind` constructs a listener that accepts sessions until a client requests
/// shutdown.
pub struct Server {
    #[cfg(unix)]
    listener: Option<UnixListener>,
    rpc: Option<dolang_rpc::server::Server<VfsProtocol>>,
    mode: SessionMode,
    shared: Arc<ServerState>,
    /// Key each accepted connection must prove knowledge of. Held here rather
    /// than passed to [`bind`](Self::bind) because negotiation happens per
    /// connection, long after the listener exists.
    #[cfg(unix)]
    key: Option<AuthKey>,
}

impl Server {
    /// Creates an opaque-only VFS server over a bidirectional byte stream.
    pub async fn new<T>(stream: T) -> Result<Self>
    where
        T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let rpc = rpc_builder(None).server(stream).await?.bind();
        Ok(Self {
            #[cfg(unix)]
            listener: None,
            rpc: Some(rpc),
            mode: SessionMode::Remote,
            shared: Self::state()?,
            #[cfg(unix)]
            key: None,
        })
    }

    /// Creates an opaque-only VFS server on separate reader and writer streams.
    pub async fn new_split<R, W>(reader: R, writer: W) -> Result<Self>
    where
        R: AsyncRead + Send + 'static,
        W: AsyncWrite + Send + 'static,
    {
        let rpc = rpc_builder(None).server_split(reader, writer).await?.bind();
        Ok(Self {
            #[cfg(unix)]
            listener: None,
            rpc: Some(rpc),
            mode: SessionMode::Remote,
            shared: Self::state()?,
            #[cfg(unix)]
            key: None,
        })
    }

    fn state() -> Result<Arc<ServerState>> {
        #[cfg(unix)]
        let (shutdown_tx, _) = watch::channel(());
        Ok(Arc::new(ServerState {
            vfs: Vfs::direct()?,
            #[cfg(unix)]
            shutdown_tx,
        }))
    }

    /// Binds a Unix-domain listener for VFS agent connections.
    #[cfg(unix)]
    pub async fn bind(path: impl AsRef<Path>) -> Result<Self> {
        Self::from_listener(UnixListener::bind(path)?, None)
    }

    /// Binds a Unix-domain listener that requires mutual proof of a pre-shared
    /// key from every connection.
    ///
    /// The socket's permissions cannot distinguish the intended client when
    /// the peer's uid is not knowable in advance; `key` is what does. A
    /// connection that fails the check is dropped during negotiation, before
    /// it can issue any request.
    #[cfg(unix)]
    pub async fn bind_with_key(path: impl AsRef<Path>, key: Option<AuthKey>) -> Result<Self> {
        Self::from_listener(UnixListener::bind(path)?, key)
    }

    /// Create a server from an existing `UnixListener`.
    #[cfg(unix)]
    fn from_listener(listener: UnixListener, key: Option<AuthKey>) -> Result<Self> {
        Ok(Self {
            listener: Some(listener),
            rpc: None,
            mode: SessionMode::Native,
            shared: Self::state()?,
            key,
        })
    }

    /// Creates a VFS RPC server on the client end of a connected Windows named pipe.
    #[cfg(any(windows, docsrs))]
    #[cfg_attr(docsrs, doc(cfg(windows)))]
    #[cfg_attr(all(docsrs, not(windows)), allow(private_interfaces))]
    pub async fn from_named_pipe_client(pipe: NamedPipeClient) -> Result<Self> {
        #[cfg(windows)]
        {
            let rpc = rpc_builder(None)
                .server_named_pipe_client(pipe)
                .await?
                .bind();
            Ok(Self {
                #[cfg(unix)]
                listener: None,
                rpc: Some(rpc),
                mode: SessionMode::Native,
                shared: Self::state()?,
            })
        }
        #[cfg(all(docsrs, not(windows)))]
        {
            let _ = pipe;
            unreachable!()
        }
    }

    #[cfg(unix)]
    fn handle_accept(
        &self,
        res: io::Result<(UnixStream, SocketAddr)>,
        handlers: &mut JoinSet<Result<()>>,
    ) -> Result<()> {
        let (stream, _) = res?;
        let stream = stream.into_std()?;
        let connection = Arc::new(Connection {
            server: self.shared.clone(),
            mode: SessionMode::Native,
            drain: Drain::new(),
        });
        let key = self.key;
        handlers.spawn(async move {
            // Negotiation (a real handshake over the wire) happens here,
            // inside the per-connection task, so a slow or misbehaving peer
            // can't stall the accept loop from taking new connections. That
            // includes authentication: an unauthenticated peer fails here and
            // never reaches `serve_connection`.
            let rpc = rpc_builder(key).server_unix(stream).await?.bind();
            let handler = connection.clone();
            serve_connection(rpc, handler).await
        });
        Ok(())
    }

    /// Accepts connections until a client requests server shutdown.
    ///
    /// Each connection runs in an independent handler task. Routine client
    /// disconnects are ignored; unexpected handler failures are reported to
    /// standard error.
    #[cfg(unix)]
    pub async fn accept(mut self) -> Result<()> {
        let mut shutdown_rx = self.shared.shutdown_tx.subscribe();
        let mut handlers = JoinSet::new();

        loop {
            tokio::select! {
                res = self.listener.as_ref().unwrap().accept() => {
                    if let Err(error) = self.handle_accept(res, &mut handlers) {
                        eprintln!("VFS server failed to accept a connection: {error}");
                    }
                }
                result = handlers.join_next(), if !handlers.is_empty() => {
                    report_handler_exit(result.unwrap());
                }
                _ = shutdown_rx.changed() => {
                    self.listener.take();
                    break;
                }
            }
        }

        while let Some(result) = handlers.join_next().await {
            report_handler_exit(result);
        }
        Ok(())
    }

    /// Creates a VFS server on a Unix-domain stream that this process
    /// connected, proving knowledge of a pre-shared key when one is given.
    ///
    /// This is the agent's side of a reverse connection: the client binds the
    /// socket and waits, and the agent dials in. The roles in the handshake
    /// do not depend on which side connected.
    #[cfg(unix)]
    pub async fn from_unix_stream(stream: UnixStream, key: Option<AuthKey>) -> Result<Self> {
        let negotiate = rpc_builder(key).server_unix(stream.into_std()?);
        let rpc = timeout(NEGOTIATE_TIMEOUT, negotiate)
            .await
            .map_err(|_| Error::new(ErrorKind::TimedOut, "VFS negotiation timed out"))??
            .bind();
        Ok(Self {
            listener: None,
            rpc: Some(rpc),
            mode: SessionMode::Native,
            shared: Self::state()?,
            key,
        })
    }

    /// Serves one connected VFS session until it closes or fails.
    pub async fn serve(mut self) -> Result<()> {
        let connection = Arc::new(Connection {
            server: self.shared,
            mode: self.mode,
            drain: Drain::new(),
        });
        let rpc = self
            .rpc
            .take()
            .expect("server does not own a connected session");
        match serve_connection(rpc, connection).await {
            Ok(()) => Ok(()),
            Err(error) if orderly_disconnect(&error) => Ok(()),
            Err(error) => Err(error),
        }
    }
}

#[cfg(unix)]
fn report_handler_exit(result: std::result::Result<Result<()>, JoinError>) {
    match result {
        Ok(Ok(())) => {}
        Ok(Err(error)) if orderly_disconnect(&error) => {}
        Ok(Err(error)) => eprintln!("VFS connection handler failed: {error}"),
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Err(error) => eprintln!("VFS connection handler task failed: {error}"),
    }
}

fn orderly_disconnect(error: &Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::UnexpectedEof
            | ErrorKind::BrokenPipe
            | ErrorKind::ConnectionReset
            | ErrorKind::NotConnected
    )
}

async fn serve_connection(
    rpc: dolang_rpc::server::Server<VfsProtocol>,
    connection: Arc<Connection>,
) -> Result<()> {
    rpc.serve(async move |mut context, Request { vfs, kind }| {
        let response = if matches!(kind, RequestKind::Stop) {
            connection.handle_stop(&mut context, vfs).await
        } else if let Err(error) = connection.select(&context, vfs.clone()) {
            Err(error)
        } else {
            let connection = connection.select(&context, vfs).unwrap();
            match kind {
                RequestKind::Spawn(request) => {
                    connection.handle_spawn_rpc(&mut context, request).await
                }
                RequestKind::ChildWait { child } => {
                    connection.handle_child_wait(&mut context, child).await
                }
                RequestKind::ChildTerminate { child } => {
                    connection.handle_child_terminate(&context, child).await
                }
                RequestKind::ChildClose { child } => connection.handle_child_close(&context, child),
                RequestKind::FileRead { file, offset, len } => {
                    connection
                        .handle_file_read(context, file, offset, len)
                        .await;
                    return;
                }
                RequestKind::StdioRecvRead { stdio, len } => {
                    connection.handle_stdio_recv_read(context, stdio, len).await;
                    return;
                }
                RequestKind::Stop => unreachable!(),
                request => connection.handle(&mut context, request).await,
            }
        };
        context.respond(response);
    })
    .await?;
    Ok(())
}

impl Connection {
    fn select(
        &self,
        context: &CallContext<VfsProtocol>,
        vfs: Option<Cite<VfsMarker>>,
    ) -> Result<Self> {
        let Some(vfs) = vfs else {
            return Ok(self.clone());
        };
        let selected = context
            .acquire::<RetainedVfs>(vfs.clone())
            .map_err(|_| Self::invalid_opaque("VFS"))?;
        Ok(Self {
            server: Arc::new(ServerState {
                vfs: selected.vfs.clone(),
                #[cfg(unix)]
                shutdown_tx: self.server.shutdown_tx.clone(),
            }),
            mode: self.mode,
            drain: self.drain.clone(),
        })
    }

    async fn handle_stop(
        &self,
        context: &mut CallContext<VfsProtocol>,
        vfs: Option<Cite<VfsMarker>>,
    ) -> Result<ResponseKind> {
        let Some(vfs) = vfs else {
            // Stop accepting immediately. Existing sessions have their own
            // connection tasks and continue draining independently.
            #[cfg(unix)]
            let _ = self.server.shutdown_tx.send(());
            // Reject new stdio endpoints, then keep serving reads, writes and
            // closes on the ones already handed out until they are all closed.
            // The rpc serve loop polls request handlers on the same task as it
            // reads frames, so awaiting here does not stall the connection.
            self.drain.begin_stop();
            self.drain.wait().await;
            context.shutdown();
            return Ok(ResponseKind::Stop);
        };
        let retained = match context.unregister::<RetainedVfs>(vfs) {
            Ok(Some(retained)) => retained,
            Ok(None) => {
                return Err(Error::new(ErrorKind::ResourceBusy, "opaque VFS is in use"));
            }
            Err(_) => return Err(Self::invalid_opaque("VFS")),
        };
        match retained.vfs.stop().await {
            Ok(()) => Ok(ResponseKind::Stop),
            Err(error) => Err(error),
        }
    }

    fn unsupported(operation: &str) -> Error {
        Error::new(
            ErrorKind::Unsupported,
            format!("{operation} is not supported by a remote VFS session"),
        )
    }

    fn invalid_opaque(kind: &str) -> Error {
        Error::new(ErrorKind::InvalidInput, format!("invalid opaque {kind}"))
    }

    async fn handle(
        &self,
        context: &mut CallContext<VfsProtocol>,
        kind: RequestKind,
    ) -> Result<ResponseKind> {
        match kind {
            RequestKind::Query => self.handle_query().await,
            RequestKind::UserName { uid } => Ok(ResponseKind::UserName(
                self.server.vfs.user_name(uid).await?,
            )),
            RequestKind::UserId { name } => {
                Ok(ResponseKind::UserId(self.server.vfs.user_id(&name).await?))
            }
            RequestKind::GroupName { gid } => Ok(ResponseKind::GroupName(
                self.server.vfs.group_name(gid).await?,
            )),
            RequestKind::GroupId { name } => Ok(ResponseKind::GroupId(
                self.server.vfs.group_id(&name).await?,
            )),
            RequestKind::SidName { sid } => {
                Ok(ResponseKind::SidName(self.server.vfs.sid_name(&sid).await?))
            }
            RequestKind::AccountName { name } => Ok(ResponseKind::AccountName(
                self.server.vfs.account_name(&name).await?,
            )),
            RequestKind::ResolvePrincipalId { input, want } => {
                Ok(ResponseKind::ResolvePrincipalId(
                    self.server.vfs.resolve_principal_id(input, want).await?,
                ))
            }
            RequestKind::Which { program, path, cwd } => {
                self.handle_which(program, path, cwd).await
            }
            RequestKind::WellKnownPath(request) => self.handle_well_known_path(request).await,
            RequestKind::Stop
            | RequestKind::Spawn(_)
            | RequestKind::ChildWait { .. }
            | RequestKind::ChildTerminate { .. }
            | RequestKind::ChildClose { .. } => unreachable!(),
            RequestKind::ClearCache => {
                self.server.vfs.clear_cache().await?;
                Ok(ResponseKind::ClearCache)
            }
            RequestKind::Pipe { buf_size } => Ok(ResponseKind::Pipe(
                self.handle_pipe(context, buf_size).await?,
            )),
            RequestKind::Open(request) => self.handle_open(context, request).await,
            RequestKind::FileRead { .. } => unreachable!(),
            RequestKind::FileWrite { file, offset } => Ok(ResponseKind::FileWrite(
                self.handle_file_write(context, file, offset).await?,
            )),
            RequestKind::FileAppend { file } => Ok(ResponseKind::FileAppend(
                self.handle_file_append(context, file).await?,
            )),
            RequestKind::FileSize { file } => Ok(ResponseKind::FileSize(
                self.handle_file_size(context, file).await?,
            )),
            RequestKind::FileSetSize { file, size } => {
                self.handle_file_set_size(context, file, size).await?;
                Ok(ResponseKind::FileSetSize)
            }
            RequestKind::FileSync { file, data } => {
                self.handle_file_sync(context, file, data).await?;
                Ok(ResponseKind::FileSync)
            }
            RequestKind::FileCopyData {
                src,
                dst,
                src_offset,
                target,
                len,
                mode,
            } => Ok(ResponseKind::FileCopyData(
                self.handle_file_copy_data(context, src, dst, src_offset, target, len, mode)
                    .await?,
            )),
            RequestKind::FileLock { file, request } => {
                self.handle_file_lock(context, file, request).await
            }
            RequestKind::FileUnlock { lock } => self.handle_file_unlock(context, lock).await,
            RequestKind::StdioSendClose { stdio } => {
                self.close_stdio_send(context, stdio)?;
                Ok(ResponseKind::StdioSendClose)
            }
            RequestKind::StdioSendWrite { stdio } => Ok(ResponseKind::StdioSendWrite(
                self.handle_stdio_send_write(context, stdio).await?,
            )),
            RequestKind::StdioSendClone { stdio } => Ok(ResponseKind::StdioSendClone(
                self.handle_stdio_send_clone(context, stdio).await?,
            )),
            RequestKind::StdioRecvClose { stdio } => {
                self.close_stdio_recv(context, stdio)?;
                Ok(ResponseKind::StdioRecvClose)
            }
            RequestKind::StdioRecvRead { .. } => unreachable!(),
            RequestKind::StdioRecvClone { stdio } => Ok(ResponseKind::StdioRecvClone(
                self.handle_stdio_recv_clone(context, stdio).await?,
            )),
            RequestKind::FileMetadata { file } => Ok(ResponseKind::FileMetadata(
                self.handle_file_metadata(context, file).await?,
            )),
            RequestKind::FileFsMetadata { file } => Ok(ResponseKind::FileFsMetadata(
                self.handle_file_fs_metadata(context, file).await?,
            )),
            RequestKind::FileAcl {
                file,
                kind,
                default,
            } => Ok(ResponseKind::FileAcl(
                self.handle_file_acl(context, file, kind, default).await?,
            )),
            RequestKind::FileSetAcl {
                file,
                kind,
                acl,
                default,
            } => {
                self.handle_file_set_acl(context, file, kind, acl, default)
                    .await?;
                Ok(ResponseKind::FileSetAcl)
            }
            RequestKind::FileSecDesc { file, mask } => Ok(ResponseKind::FileSecDesc(
                self.handle_file_sec_desc(context, file, mask).await?,
            )),
            RequestKind::FileUpdateSecDesc { file, sec_desc } => {
                self.handle_file_update_sec_desc(context, file, sec_desc)
                    .await?;
                Ok(ResponseKind::FileUpdateSecDesc)
            }
            RequestKind::FileXattrs { file, namespace } => Ok(ResponseKind::FileXattrs(
                self.handle_file_xattrs(context, file, namespace).await?,
            )),
            RequestKind::FileXattr {
                file,
                name,
                namespace,
            } => Ok(ResponseKind::FileXattr(
                self.handle_file_xattr(context, file, name, namespace)
                    .await?,
            )),
            RequestKind::FileStreams { file } => Ok(ResponseKind::FileStreams(
                self.handle_file_streams(context, file).await?,
            )),
            RequestKind::FileReadJunction { file } => {
                let file = self.retained_file(context, file)?;
                Ok(ResponseKind::FileReadJunction(
                    file.0.read_junction().await?,
                ))
            }
            RequestKind::FileSetJunction { file, target } => {
                let file = self.retained_file(context, file)?;
                file.0.set_junction(target.as_ref().map(Into::into)).await?;
                Ok(ResponseKind::FileSetJunction)
            }
            RequestKind::FileSetXattr {
                file,
                name,
                namespace,
                value,
            } => {
                self.handle_file_set_xattr(context, file, name, namespace, value)
                    .await?;
                Ok(ResponseKind::FileSetXattr)
            }
            RequestKind::FileRemoveXattr {
                file,
                name,
                namespace,
            } => {
                self.handle_file_remove_xattr(context, file, name, namespace)
                    .await?;
                Ok(ResponseKind::FileRemoveXattr)
            }
            RequestKind::FileClose { file } => self.handle_file_close(context, file).await,
            RequestKind::UnixVfs(request) => self.handle_unix_vfs(context, request).await,
            RequestKind::WindowsAdmin(request) => self.handle_windows_admin(context, request).await,
            RequestKind::ReadDir { path } => self.handle_read_dir(context, path).await,
            RequestKind::ReadDirNext { read_dir } => {
                self.handle_read_dir_next(context, read_dir).await
            }
            RequestKind::ReadDirClose { read_dir } => self.handle_read_dir_close(context, read_dir),
            RequestKind::ProcessEnumerate => self.handle_process_enumerate(context).await,
            RequestKind::ProcessEnumerateNext { processes } => {
                self.handle_process_enumerate_next(context, processes).await
            }
            RequestKind::ProcessEnumerateClose { processes } => {
                self.handle_process_enumerate_close(context, processes)
            }
            RequestKind::ProcessDescribe { pid } => self.handle_process_describe(pid).await,
            RequestKind::ProcessOpen { pid, start } => {
                self.handle_process_open(context, pid, start).await
            }
            RequestKind::ProcessInfo { process } => {
                self.handle_process_info(context, process).await
            }
            RequestKind::ProcessSignal { process, signal } => {
                self.handle_process_signal(context, process, signal).await
            }
            RequestKind::ProcessTerminate { process } => {
                self.handle_process_terminate(context, process).await
            }
            RequestKind::ProcessKill { process } => {
                self.handle_process_kill(context, process).await
            }
            RequestKind::ProcessWait { process } => {
                self.handle_process_wait(context, process).await
            }
            RequestKind::ProcessClose { process } => self.handle_process_close(context, process),
            RequestKind::Remove(request) => self.handle_remove(request).await,
            RequestKind::Metadata(request) => self.handle_metadata(request).await,
            RequestKind::FsMetadata(request) => self.handle_fs_metadata(request).await,
            RequestKind::Acl(request) => self.handle_acl(request).await,
            RequestKind::SetAcl(request) => self.handle_set_acl(request).await,
            RequestKind::SecDesc(request) => self.handle_sec_desc(request).await,
            RequestKind::UpdateSecDesc(request) => self.handle_update_sec_desc(request).await,
            RequestKind::CreateDir(request) => self.handle_create_dir(request).await,
            RequestKind::RemoveDir(request) => self.handle_remove_dir(request).await,
            RequestKind::Copy(request) => self.handle_copy(request).await,
            RequestKind::Rename(request) => self.handle_rename(request).await,
            RequestKind::Move(request) => self.handle_move(request).await,
            RequestKind::Symlink(request) => self.handle_symlink(request).await,
            RequestKind::HardLink(request) => self.handle_hard_link(request).await,
            RequestKind::SymlinkMetadata(request) => self.handle_symlink_metadata(request).await,
            RequestKind::UpdateMetadata(request) => self.handle_update_metadata(request).await,
            RequestKind::Canonicalize(request) => self.handle_canonicalize(request).await,
            RequestKind::ReadLink(request) => self.handle_read_link(request).await,
            RequestKind::ReadJunction(request) => self.handle_read_junction(request).await,
            RequestKind::SetJunction(request) => self.handle_set_junction(request).await,
            RequestKind::CreateJunction(request) => self.handle_create_junction(request).await,
            RequestKind::Access(request) => self.handle_access(request).await,
            RequestKind::GlobOpen(request) => self.handle_glob_open(context, request).await,
            RequestKind::GlobNext { glob } => self.handle_glob_next(context, glob).await,
            RequestKind::GlobClose { glob } => self.handle_glob_close(context, glob),
            RequestKind::Xattrs(request) => self.handle_xattrs(request).await,
            RequestKind::Xattr(request) => self.handle_xattr(request).await,
            RequestKind::SetXattr(request) => self.handle_set_xattr(request).await,
            RequestKind::RemoveXattr(request) => self.handle_remove_xattr(request).await,
            RequestKind::Streams(request) => self.handle_streams(request).await,
            RequestKind::Extension(request) => self.handle_extension(context, request).await,
            RequestKind::ListenUnix(request) => self.handle_listen_unix(context, request).await,
            RequestKind::ListenerAccept { listener } => {
                self.handle_listener_accept(context, listener).await
            }
            RequestKind::ListenerClose { listener } => {
                self.handle_listener_close(context, listener).await
            }
        }
    }

    async fn handle_extension(
        &self,
        context: &mut CallContext<VfsProtocol>,
        request: ExtensionRequest,
    ) -> Result<ResponseKind> {
        let ExtensionRequest {
            name,
            version,
            payload,
        } = request;
        let Some(ext) = extension::lookup(&name, version).filter(|extension| extension.available())
        else {
            return Err(Self::unsupported(&format!(
                "VFS extension {name} v{version}"
            )));
        };
        let mut ctx = ExtContext::remote(context, self.mode == SessionMode::Native);
        let payload = ext.dispatch(&mut ctx, payload).await;
        Ok(ResponseKind::Extension(ExtensionResponse {
            name,
            version,
            payload,
        }))
    }

    async fn handle_which(
        &self,
        program: path::PathBuf,
        path: Option<String>,
        cwd: Option<path::PathBuf>,
    ) -> Result<ResponseKind> {
        let resolved = self
            .server
            .vfs
            .which(
                Into::into(&program),
                path.as_deref(),
                cwd.as_ref().map(Into::into),
            )
            .await?;
        Ok(ResponseKind::Which(resolved))
    }

    async fn handle_well_known_path(&self, req: WellKnownPathRequest) -> Result<ResponseKind> {
        let path = self
            .server
            .vfs
            .well_known_path(req.key, req.app.as_deref(), &req.env)
            .await?;
        Ok(ResponseKind::WellKnownPath(path))
    }

    async fn handle_spawn_rpc(
        &self,
        context: &mut CallContext<VfsProtocol>,
        req: SpawnRequest,
    ) -> Result<ResponseKind> {
        let mut cmd = self.server.vfs.command(Into::into(&req.program));
        for arg in &req.args {
            cmd.arg(arg);
        }

        if let Some(cwd) = &req.cwd {
            cmd.current_dir(Into::into(cwd));
        }

        for (k, v) in &req.env {
            match v {
                Some(val) => {
                    cmd.env(k, val);
                }
                None => {
                    cmd.env_remove(k);
                }
            };
        }
        cmd.process_control(req.process_control);
        cmd.termination_policy(req.termination_policy);

        let files = self
            .configure_spawn_stdio(context, &mut cmd, req.stdin, req.stdout, req.stderr)
            .await?;

        let child = cmd.spawn().await?;
        Ok(ResponseKind::Spawn(context.register(RetainedChild {
            child: Mutex::new(child),
            files,
        })))
    }

    fn spawn_stdio_recv(
        &self,
        context: &CallContext<VfsProtocol>,
        target: StdioRecvTarget,
    ) -> Result<Option<SpawnStdio<PipeRecv>>> {
        match target {
            StdioRecvTarget::Null => Ok(None),
            StdioRecvTarget::Native(handle) => {
                if self.mode == SessionMode::Remote {
                    return Err(Self::unsupported("native process stdio"));
                }
                Ok(Some(SpawnStdio::Native(std::fs::File::from(
                    handle.into_inner(),
                ))))
            }
            StdioRecvTarget::Opaque(stdio) => {
                // Consuming the receiver releases its drain slot: once a child
                // owns it, the peer is no longer relaying through it.
                let stdio = context
                    .unregister::<RetainedStdioRecv>(stdio)
                    .map_err(|_| Self::invalid_opaque("stdio receive"))?;
                let Some(stdio) = stdio else {
                    return Err(Error::new(
                        ErrorKind::ResourceBusy,
                        "opaque stdio receive is in use",
                    ));
                };
                Ok(Some(SpawnStdio::Pipe(stdio.stdio.into_inner())))
            }
            StdioRecvTarget::File { file, pos } => self.spawn_stdio_file(context, file, pos),
        }
    }

    /// Positions a retained file at `pos`, the peer's cursor, for a child.
    fn spawn_stdio_file<P>(
        &self,
        context: &CallContext<VfsProtocol>,
        file: Cite<FileMarker>,
        pos: u64,
    ) -> Result<Option<SpawnStdio<P>>> {
        let file = self.retained_file(context, file)?.0.clone();
        file.inner.position().store(pos, Ordering::Relaxed);
        Ok(Some(SpawnStdio::File(file)))
    }

    fn spawn_stdio_send(
        &self,
        context: &CallContext<VfsProtocol>,
        target: StdioSendTarget,
    ) -> Result<Option<SpawnStdio<PipeSend>>> {
        match target {
            StdioSendTarget::Null | StdioSendTarget::Stdout => Ok(None),
            StdioSendTarget::Native(handle) => {
                if self.mode == SessionMode::Remote {
                    return Err(Self::unsupported("native process stdio"));
                }
                Ok(Some(SpawnStdio::Native(std::fs::File::from(
                    handle.into_inner(),
                ))))
            }
            StdioSendTarget::Opaque(stdio) => {
                let stdio = context
                    .unregister::<RetainedStdioSend>(stdio)
                    .map_err(|_| Self::invalid_opaque("stdio send"))?;
                let Some(stdio) = stdio else {
                    return Err(Error::new(
                        ErrorKind::ResourceBusy,
                        "opaque stdio send is in use",
                    ));
                };
                Ok(Some(SpawnStdio::Pipe(stdio.stdio.into_inner())))
            }
            StdioSendTarget::File { file, pos } => self.spawn_stdio_file(context, file, pos),
        }
    }

    /// Configures the child's standard streams, returning the files among
    /// them in stdin, stdout, stderr order.
    async fn configure_spawn_stdio(
        &self,
        context: &CallContext<VfsProtocol>,
        command: &mut Command<'_>,
        stdin: StdioRecvTarget,
        stdout: StdioSendTarget,
        stderr: StdioSendTarget,
    ) -> Result<Vec<File>> {
        let stdin = self.spawn_stdio_recv(context, stdin);
        let stdout = self.spawn_stdio_send(context, stdout);
        let mut stderr_to_stdout = matches!(stderr, StdioSendTarget::Stdout);
        let stderr = self.spawn_stdio_send(context, stderr);
        let (stdin, stdout, mut stderr) = (stdin?, stdout?, stderr?);
        // A native stdout is used as is, so merging gives stderr a duplicate of
        // it, rather than leaving the command to use the server's own stdout.
        if stderr_to_stdout && let Some(SpawnStdio::Native(file)) = &stdout {
            stderr = Some(SpawnStdio::Native(file.try_clone()?));
            stderr_to_stdout = false;
        }

        let mut files = Vec::new();
        match stdin {
            Some(SpawnStdio::Pipe(pipe)) => command.stdin(pipe)?,
            Some(SpawnStdio::Native(file)) => command.stdin_native(Stdio::from(file))?,
            Some(SpawnStdio::File(file)) => {
                files.push(file.clone());
                command.stdin(file)?
            }
            None => command.stdin_null(),
        };
        match stdout {
            Some(SpawnStdio::Pipe(pipe)) => command.stdout(pipe)?,
            Some(SpawnStdio::Native(file)) => command.stdout_native(Stdio::from(file))?,
            Some(SpawnStdio::File(file)) => {
                files.push(file.clone());
                command.stdout(file)?
            }
            None => command.stdout_null(),
        };
        if stderr_to_stdout {
            command.stderr_to_stdout()?;
        } else {
            match stderr {
                Some(SpawnStdio::Pipe(pipe)) => command.stderr(pipe)?,
                Some(SpawnStdio::Native(file)) => command.stderr_native(Stdio::from(file))?,
                Some(SpawnStdio::File(file)) => {
                    files.push(file.clone());
                    command.stderr(file)?
                }
                None => command.stderr_null(),
            };
        }
        Ok(files)
    }

    fn take_child(
        &self,
        context: &CallContext<VfsProtocol>,
        child: Cite<ChildMarker>,
    ) -> Result<RetainedChild> {
        context
            .unregister::<RetainedChild>(child)
            .map_err(|_| Error::new(ErrorKind::InvalidInput, "invalid opaque child"))?
            .ok_or_else(|| Error::new(ErrorKind::ResourceBusy, "opaque child is in use"))
    }

    async fn handle_child_wait(
        &self,
        context: &mut CallContext<VfsProtocol>,
        child: Cite<ChildMarker>,
    ) -> Result<ResponseKind> {
        let RetainedChild { child, files } = self.take_child(context, child)?;
        let mut child = child.into_inner();
        let status = match context.cancel_guard(async |_| child.wait().await).await {
            Ok(result) => result?,
            Err(_) => child
                .terminate()
                .await?
                .ok_or_else(|| Error::other("process was orphaned during cancelled wait"))?,
        };
        Ok(ResponseKind::ChildWait(child_exit(status, &files)))
    }

    async fn handle_child_terminate(
        &self,
        context: &CallContext<VfsProtocol>,
        child: Cite<ChildMarker>,
    ) -> Result<ResponseKind> {
        let RetainedChild { child, files } = self.take_child(context, child)?;
        let status = child.into_inner().terminate().await?;
        Ok(ResponseKind::ChildTerminate(
            status.map(|status| child_exit(status, &files)),
        ))
    }

    fn handle_child_close(
        &self,
        context: &CallContext<VfsProtocol>,
        child: Cite<ChildMarker>,
    ) -> Result<ResponseKind> {
        context
            .unregister::<RetainedChild>(child)
            .map_err(|_| Error::new(ErrorKind::InvalidInput, "invalid opaque child"))?;
        Ok(ResponseKind::ChildClose)
    }

    async fn handle_query(&self) -> Result<ResponseKind> {
        let vfs = &self.server.vfs;
        Ok(ResponseKind::Query(QueryResponse {
            session: vfs.session(),
            pid: vfs.pid(),
            env: vfs.env().collect(),
            cwd: vfs.cwd().into(),
            current_exe: vfs.current_exe().into(),
            target: vfs.target().clone(),
            security: vfs.security().clone(),
            extensions: vfs.extensions().clone(),
            umask: vfs.umask().map(|mask| mask.bits()),
        }))
    }

    /// Gates endpoint creation, reserving a drain slot only for receivers.
    ///
    /// Only endpoint creation is gated this way. `Spawn` and `Open` stay
    /// available while stopping: they create no stdio endpoint of their own,
    /// and refusing a spawn could break the very in-flight pipeline stage the
    /// drain exists to protect.
    fn reserve_stdio(&self, receiver: bool) -> Result<()> {
        if self.drain.try_acquire(usize::from(receiver)) {
            Ok(())
        } else {
            Err(Error::new(
                ErrorKind::NotConnected,
                "VFS session is stopping",
            ))
        }
    }

    async fn handle_pipe(
        &self,
        context: &CallContext<VfsProtocol>,
        buf_size: Option<usize>,
    ) -> Result<PipeResponse> {
        let (send, recv) = self.server.vfs.pipe(buf_size).await?;
        self.reserve_stdio(true)?;
        let recv_slot = DrainSlot(self.drain.clone());
        Ok(PipeResponse {
            send: context.register(RetainedStdioSend {
                stdio: Mutex::new(send),
            }),
            recv: context.register(RetainedStdioRecv {
                stdio: Mutex::new(recv),
                _slot: recv_slot,
            }),
        })
    }

    fn retained_stdio_send(
        &self,
        context: &CallContext<VfsProtocol>,
        stdio: Cite<StdioSendMarker>,
    ) -> Result<OpaqueGuard<RetainedStdioSend>> {
        context
            .acquire::<RetainedStdioSend>(stdio)
            .map_err(|_| Self::invalid_opaque("stdio send"))
    }

    fn retained_stdio_recv(
        &self,
        context: &CallContext<VfsProtocol>,
        stdio: Cite<StdioRecvMarker>,
    ) -> Result<OpaqueGuard<RetainedStdioRecv>> {
        context
            .acquire::<RetainedStdioRecv>(stdio)
            .map_err(|_| Self::invalid_opaque("stdio receive"))
    }

    /// Empties an endpoint's contents, without waiting for the peer to stop
    /// naming it.
    ///
    /// A close that races the endpoint's own read or write leaves the contents
    /// alive until that operation finishes, and the registration alive until
    /// the peer drops its last reference. Neither is worth reporting: a peer
    /// closing while its own I/O is in flight has no flush guarantee to lose,
    /// and a receiver's drain slot is returned when it actually dies rather
    /// than when this request happens to be served.
    fn close_stdio_send(
        &self,
        context: &CallContext<VfsProtocol>,
        stdio: Cite<StdioSendMarker>,
    ) -> Result<()> {
        context
            .unregister::<RetainedStdioSend>(stdio)
            .map_err(|_| Self::invalid_opaque("stdio send"))?;
        Ok(())
    }

    fn close_stdio_recv(
        &self,
        context: &CallContext<VfsProtocol>,
        stdio: Cite<StdioRecvMarker>,
    ) -> Result<()> {
        context
            .unregister::<RetainedStdioRecv>(stdio)
            .map_err(|_| Self::invalid_opaque("stdio receive"))?;
        Ok(())
    }

    async fn handle_stdio_send_write(
        &self,
        context: &mut CallContext<VfsProtocol>,
        stdio: Cite<StdioSendMarker>,
    ) -> Result<usize> {
        let stdio = self.retained_stdio_send(context, stdio)?;
        let trailer = context.trailer().ok_or_else(|| {
            Error::new(
                ErrorKind::InvalidInput,
                "stdio write request is missing its data trailer",
            )
        })?;
        let mut trailer = BufReader::with_capacity(STREAM_CHUNK_SIZE, trailer);
        let len = copy_buf(&mut trailer, &mut *stdio.stdio.lock().await).await?;
        usize::try_from(len).map_err(|_| {
            Error::new(
                ErrorKind::InvalidData,
                "stdio trailer length does not fit in usize",
            )
        })
    }

    async fn handle_stdio_send_clone(
        &self,
        context: &CallContext<VfsProtocol>,
        stdio: Cite<StdioSendMarker>,
    ) -> Result<Gift<StdioSendMarker>> {
        let stdio = self.retained_stdio_send(context, stdio)?;
        let clone = stdio.stdio.lock().await.try_clone().await?;
        self.reserve_stdio(false)?;
        Ok(context.register(RetainedStdioSend {
            stdio: Mutex::new(clone),
        }))
    }

    async fn handle_stdio_recv_read(
        &self,
        context: CallContext<VfsProtocol>,
        stdio: Cite<StdioRecvMarker>,
        len: usize,
    ) {
        let stdio = match self.retained_stdio_recv(&context, stdio) {
            Ok(stdio) => stdio,
            Err(error) => {
                context.respond(Err(error));
                return;
            }
        };
        // Unlike `handle_file_read`, this streams: the source is a pipe of
        // unknown length, so there is nothing to hold and the answer cannot be
        // known before responding. A failure part way through therefore has to
        // report itself by abandoning the trailer, which for a byte stream is
        // the right shape anyway — it is a teardown, not an operation that
        // failed with a particular errno the peer could act on.
        let mut send = context.respond_with_trailer(Ok(ResponseKind::StdioRecvRead));
        let copied = {
            let mut guard = stdio.stdio.lock().await;
            let mut source = BufReader::with_capacity(
                len.clamp(1, STREAM_CHUNK_SIZE),
                (&mut *guard).take(len as u64),
            );
            copy_buf(&mut source, &mut send).await.is_ok()
        };
        // Released before the terminal fragment: the peer may hand the endpoint
        // to a child or close it as soon as the trailer ends, and both consume
        // the endpoint.
        drop(stdio);
        if copied {
            send.finish();
        }
    }

    async fn handle_stdio_recv_clone(
        &self,
        context: &CallContext<VfsProtocol>,
        stdio: Cite<StdioRecvMarker>,
    ) -> Result<Gift<StdioRecvMarker>> {
        let stdio = self.retained_stdio_recv(context, stdio)?;
        let clone = stdio.stdio.lock().await.try_clone().await?;
        self.reserve_stdio(true)?;
        let slot = DrainSlot(self.drain.clone());
        Ok(context.register(RetainedStdioRecv {
            stdio: Mutex::new(clone),
            _slot: slot,
        }))
    }

    async fn handle_open(
        &self,
        context: &CallContext<VfsProtocol>,
        req: OpenRequest,
    ) -> Result<ResponseKind> {
        let mut opts = self.server.vfs.open_options();
        opts.read(req.flags.contains(OpenFlags::READ))
            .write(req.flags.contains(OpenFlags::WRITE))
            .append(req.flags.contains(OpenFlags::APPEND))
            .create(req.flags.contains(OpenFlags::CREATE))
            .create_new(req.flags.contains(OpenFlags::CREATE_NEW))
            .truncate(req.flags.contains(OpenFlags::TRUNCATE))
            .resolve(req.resolve)
            .set_extra(req.extra);

        let file = opts.open(Into::into(&req.path)).await?;
        let handle = if self.mode == SessionMode::Remote {
            OpenHandle::Opaque(context.register(RetainedFile(file)))
        } else {
            let handle: DefaultHandle = file.try_into_std().await.unwrap().into();
            OpenHandle::Native(OsHandle::new(handle))
        };
        Ok(ResponseKind::Open(handle))
    }

    fn retained_file(
        &self,
        context: &CallContext<VfsProtocol>,
        file: Cite<FileMarker>,
    ) -> Result<OpaqueGuard<RetainedFile>> {
        context
            .acquire::<RetainedFile>(file)
            .map_err(|_| Error::new(ErrorKind::InvalidInput, "invalid opaque file"))
    }

    async fn handle_file_read(
        &self,
        context: CallContext<VfsProtocol>,
        file: Cite<FileMarker>,
        offset: u64,
        len: usize,
    ) {
        let file = match self.retained_file(&context, file) {
            Ok(file) => file,
            Err(error) => {
                context.respond(Err(error));
                return;
            }
        };
        // Read before responding. Once the response header is out the only way
        // left to report a failure is to abandon the trailer, which reaches the
        // peer as a bare `BrokenPipe` abort with the real error discarded — so
        // the read has to have already succeeded or failed by then. Clamping is
        // what makes holding the whole answer affordable, and it also stops the
        // peer from choosing the size of this allocation.
        let data = read_file_range(&file.0, offset, len.min(MAX_FILE_READ)).await;
        // Release the file before anything at all goes back. The peer is
        // entitled to close the file the moment it sees this read conclude, and
        // a reference still held here would make its `FileClose` fail as in
        // use. Buffering the answer first is what lets the guard be dropped
        // this early — earlier than when the read was streamed, where it had to
        // live until the last fragment.
        drop(file);
        let data = match data {
            Ok(data) => data,
            Err(error) => {
                context.respond(Err(error));
                return;
            }
        };
        let mut send = context.respond_with_trailer(Ok(ResponseKind::FileRead));
        if send.write_all(&data).await.is_ok() {
            send.finish();
        }
    }

    async fn handle_file_write(
        &self,
        context: &mut CallContext<VfsProtocol>,
        file: Cite<FileMarker>,
        offset: u64,
    ) -> Result<usize> {
        let file = self.retained_file(context, file)?;
        let mut trailer = Self::write_trailer(context)?;
        let mut written = 0usize;
        while let Some(chunk) = next_trailer_chunk(&mut trailer).await? {
            let mut chunk = chunk.freeze();
            while !chunk.is_empty() {
                let n = file
                    .0
                    .write_at(chunk.clone(), offset + written as u64)
                    .await?;
                if n == 0 {
                    return Err(Error::new(
                        ErrorKind::WriteZero,
                        "file write made no progress",
                    ));
                }
                chunk.advance(n);
                written += n;
            }
        }
        Ok(written)
    }

    async fn handle_file_append(
        &self,
        context: &mut CallContext<VfsProtocol>,
        file: Cite<FileMarker>,
    ) -> Result<(usize, u64)> {
        let file = self.retained_file(context, file)?;
        let mut trailer = Self::write_trailer(context)?;
        // The offset of an append is the description's business, not ours. The
        // peer cannot know where the data landed either, so report the
        // resulting position along with the count.
        let mut written = 0usize;
        let mut end = file.0.metadata().await?.len;
        while let Some(chunk) = next_trailer_chunk(&mut trailer).await? {
            let mut chunk = chunk.freeze();
            while !chunk.is_empty() {
                let (n, position) = file.0.append(chunk.clone()).await?;
                if n == 0 {
                    return Err(Error::new(
                        ErrorKind::WriteZero,
                        "file append made no progress",
                    ));
                }
                chunk.advance(n);
                written += n;
                end = position;
            }
        }
        Ok((written, end))
    }

    fn write_trailer(
        context: &mut CallContext<VfsProtocol>,
    ) -> Result<dolang_rpc::trailer::TrailerRecv> {
        context.trailer().ok_or_else(|| {
            Error::new(
                ErrorKind::InvalidInput,
                "file write request is missing its data trailer",
            )
        })
    }

    async fn handle_file_size(
        &self,
        context: &CallContext<VfsProtocol>,
        file: Cite<FileMarker>,
    ) -> Result<u64> {
        let file = self.retained_file(context, file)?;
        Ok(file.0.metadata().await?.len)
    }

    async fn handle_file_set_size(
        &self,
        context: &CallContext<VfsProtocol>,
        file: Cite<FileMarker>,
        size: u64,
    ) -> Result<()> {
        let file = self.retained_file(context, file)?;
        file.0.set_size(size).await
    }

    /// Copies bytes between two of this session's files.
    ///
    /// The only handler that holds two citations at once. Both are acquired
    /// for the duration, so a concurrent close of either endpoint reports the
    /// file as busy rather than pulling it out from under the bounded copy.
    /// Source
    /// first, always, so which citation a failure names does not depend on
    /// timing.
    ///
    /// Overlap and identity are not re-checked here: `File::copy_data` does
    /// that, and routing through it is what makes a remote copy behave
    /// identically to a local one. Cancellation needs no guard either — the
    /// serve loop drops this future, and the copy loop's every transfer is a
    /// drop point.
    #[allow(clippy::too_many_arguments)]
    async fn handle_file_copy_data(
        &self,
        context: &CallContext<VfsProtocol>,
        src: Cite<FileMarker>,
        dst: Cite<FileMarker>,
        src_offset: u64,
        target: CopyDest,
        len: Option<u64>,
        mode: CopyMode,
    ) -> Result<crate::file::CopyDataResult> {
        let src = self.retained_file(context, src)?;
        let dst = self.retained_file(context, dst)?;
        src.0.copy_data(&dst.0, src_offset, target, len, mode).await
    }

    async fn handle_file_sync(
        &self,
        context: &CallContext<VfsProtocol>,
        file: Cite<FileMarker>,
        data: bool,
    ) -> Result<()> {
        let file = self.retained_file(context, file)?;
        file.0.sync(data).await
    }

    async fn handle_file_metadata(
        &self,
        context: &CallContext<VfsProtocol>,
        file: Cite<FileMarker>,
    ) -> Result<Metadata> {
        let file = self.retained_file(context, file)?;
        file.0.metadata().await
    }

    async fn handle_file_fs_metadata(
        &self,
        context: &CallContext<VfsProtocol>,
        file: Cite<FileMarker>,
    ) -> Result<FsMetadata> {
        let file = self.retained_file(context, file)?;
        file.0.fs_metadata().await
    }

    async fn handle_file_sec_desc(
        &self,
        context: &CallContext<VfsProtocol>,
        file: Cite<FileMarker>,
        mask: dolang_winterop::security::SecInfo,
    ) -> Result<SecDesc> {
        let file = self.retained_file(context, file)?;
        file.0.sec_desc(mask).await
    }

    async fn handle_file_acl(
        &self,
        context: &CallContext<VfsProtocol>,
        file: Cite<FileMarker>,
        kind: AclKind,
        default: bool,
    ) -> Result<Option<Acl>> {
        let file = self.retained_file(context, file)?;
        file.0.acl(kind, default).await
    }

    async fn handle_file_set_acl(
        &self,
        context: &CallContext<VfsProtocol>,
        file: Cite<FileMarker>,
        kind: AclKind,
        acl: Option<Acl>,
        default: bool,
    ) -> Result<()> {
        let file = self.retained_file(context, file)?;
        file.0.set_acl(kind, acl.as_ref(), default).await
    }

    async fn handle_file_update_sec_desc(
        &self,
        context: &CallContext<VfsProtocol>,
        file: Cite<FileMarker>,
        sec_desc: SecDesc,
    ) -> Result<()> {
        let file = self.retained_file(context, file)?;
        file.0.update_sec_desc(&sec_desc).await
    }

    async fn handle_file_xattrs(
        &self,
        context: &CallContext<VfsProtocol>,
        file: Cite<FileMarker>,
        namespace: XattrNamespaceRequest,
    ) -> Result<Vec<XattrEntry>> {
        let file = self.retained_file(context, file)?;
        file.0.xattrs(namespace.as_borrowed()).await
    }

    async fn handle_file_xattr(
        &self,
        context: &CallContext<VfsProtocol>,
        file: Cite<FileMarker>,
        name: String,
        namespace: Option<String>,
    ) -> Result<Vec<u8>> {
        let file = self.retained_file(context, file)?;
        file.0.xattr(&name, namespace.as_deref()).await
    }

    async fn handle_file_streams(
        &self,
        context: &CallContext<VfsProtocol>,
        file: Cite<FileMarker>,
    ) -> Result<Vec<StreamEntry>> {
        let file = self.retained_file(context, file)?;
        file.0.streams().await
    }

    async fn handle_file_set_xattr(
        &self,
        context: &CallContext<VfsProtocol>,
        file: Cite<FileMarker>,
        name: String,
        namespace: Option<String>,
        value: Vec<u8>,
    ) -> Result<()> {
        let file = self.retained_file(context, file)?;
        file.0.set_xattr(&name, namespace.as_deref(), &value).await
    }

    async fn handle_file_remove_xattr(
        &self,
        context: &CallContext<VfsProtocol>,
        file: Cite<FileMarker>,
        name: String,
        namespace: Option<String>,
    ) -> Result<()> {
        let file = self.retained_file(context, file)?;
        file.0.remove_xattr(&name, namespace.as_deref()).await
    }

    async fn handle_file_lock(
        &self,
        context: &mut CallContext<VfsProtocol>,
        file: Cite<FileMarker>,
        request: FileLockRequest,
    ) -> Result<ResponseKind> {
        let retained = self.retained_file(context, file)?;
        let acquired = context
            .cancel_guard(async |_context| {
                retained
                    .0
                    .lock(request.range, request.mode, request.behavior)
                    .await
            })
            .await;
        let acquired = acquired.map_err(|_| {
            Error::new(
                ErrorKind::Interrupted,
                "file lock acquisition was cancelled",
            )
        })??;
        drop(retained);
        // The lock gets an opaque handle of its own rather than an id in a
        // table hanging off the file. Nothing needs it to be reachable from the
        // file: closing a file releases every lock held on it in band, and a
        // lock dropped without an explicit release still releases itself.
        Ok(ResponseKind::FileLock(
            acquired.map(|lock| context.register(RetainedFileLock(lock))),
        ))
    }

    async fn handle_file_unlock(
        &self,
        context: &CallContext<VfsProtocol>,
        lock: Cite<FileLockMarker>,
    ) -> Result<ResponseKind> {
        // Releasing consumes the lock, so a handle that is unknown or already
        // released is a no-op rather than an error, as it was when the peer
        // named locks by id.
        let Ok(Some(mut lock)) = context.unregister::<RetainedFileLock>(lock) else {
            return Ok(ResponseKind::FileUnlock);
        };
        lock.0.release().await?;
        Ok(ResponseKind::FileUnlock)
    }

    async fn handle_file_close(
        &self,
        context: &CallContext<VfsProtocol>,
        file: Cite<FileMarker>,
    ) -> Result<ResponseKind> {
        // A clone closes the file for every operation still holding the
        // registration, so the registration can simply go.
        let retained = self.retained_file(context, file.clone())?.0.clone();
        let _ = context.unregister::<RetainedFile>(file);
        // `close` releases every lock still held on the file in band, so there
        // is nothing to unwind here first.
        retained.close().await?;
        Ok(ResponseKind::FileClose)
    }

    async fn handle_read_dir(
        &self,
        context: &CallContext<VfsProtocol>,
        path: path::PathBuf,
    ) -> Result<ResponseKind> {
        let read_dir = self.server.vfs.read_dir(Into::into(&path)).await?;
        Ok(ResponseKind::ReadDir(
            context.register(RetainedReadDir(Mutex::new(read_dir))),
        ))
    }

    async fn handle_read_dir_next(
        &self,
        context: &CallContext<VfsProtocol>,
        read_dir: Cite<ReadDirMarker>,
    ) -> Result<ResponseKind> {
        let retained = context
            .acquire::<RetainedReadDir>(read_dir.clone())
            .map_err(|_| Error::new(ErrorKind::InvalidInput, "invalid opaque directory"))?;
        let mut read_dir_guard = retained.0.lock().await;
        let mut entries = Vec::with_capacity(64);
        let mut done = false;
        while entries.len() < 64 {
            match read_dir_guard.next_entry().await? {
                Some(entry) => entries.push(entry),
                None => {
                    done = true;
                    break;
                }
            }
        }
        drop(read_dir_guard);
        drop(retained);
        if done {
            let _ = context.unregister::<RetainedReadDir>(read_dir);
        }
        Ok(ResponseKind::ReadDirNext(ReadDirPage { entries, done }))
    }

    fn handle_read_dir_close(
        &self,
        context: &CallContext<VfsProtocol>,
        read_dir: Cite<ReadDirMarker>,
    ) -> Result<ResponseKind> {
        context
            .unregister::<RetainedReadDir>(read_dir)
            .map_err(|_| Self::invalid_opaque("directory"))?;
        Ok(ResponseKind::ReadDirClose)
    }

    async fn handle_process_enumerate(
        &self,
        context: &CallContext<VfsProtocol>,
    ) -> Result<ResponseKind> {
        let processes = self.server.vfs.processes().await?;
        Ok(ResponseKind::ProcessEnumerate(
            context.register(RetainedProcesses(Mutex::new(processes))),
        ))
    }

    async fn handle_process_enumerate_next(
        &self,
        context: &CallContext<VfsProtocol>,
        processes: Cite<ProcessEnumMarker>,
    ) -> Result<ResponseKind> {
        let retained = context
            .acquire::<RetainedProcesses>(processes.clone())
            .map_err(|_| Self::invalid_opaque("process enumeration"))?;
        let mut guard = retained.0.lock().await;
        let mut entries: Vec<ProcessInfo> = Vec::new();
        let mut budget = PROCESS_PAGE_BYTES;
        let mut done = false;
        while budget > 0 && entries.len() < PROCESS_PAGE_ENTRIES {
            match guard.next_entry().await? {
                Some(entry) => {
                    budget = budget.saturating_sub(process_info_size(&entry));
                    entries.push(entry);
                }
                None => {
                    done = true;
                    break;
                }
            }
        }
        drop(guard);
        drop(retained);
        if done {
            let _ = context.unregister::<RetainedProcesses>(processes);
        }
        Ok(ResponseKind::ProcessEnumerateNext(ProcessPage {
            entries,
            done,
        }))
    }

    fn handle_process_enumerate_close(
        &self,
        context: &CallContext<VfsProtocol>,
        processes: Cite<ProcessEnumMarker>,
    ) -> Result<ResponseKind> {
        context
            .unregister::<RetainedProcesses>(processes)
            .map_err(|_| Self::invalid_opaque("process enumeration"))?;
        Ok(ResponseKind::ProcessEnumerateClose)
    }

    async fn handle_process_describe(&self, pid: u32) -> Result<ResponseKind> {
        Ok(ResponseKind::ProcessDescribe(
            self.server.vfs.describe_process(pid).await?,
        ))
    }

    async fn handle_process_open(
        &self,
        context: &CallContext<VfsProtocol>,
        pid: u32,
        start: Option<StartTime>,
    ) -> Result<ResponseKind> {
        let process = self.server.vfs.open_process_raw(pid, start).await?;
        Ok(ResponseKind::ProcessOpen(
            context.register(RetainedProcess(process)),
        ))
    }

    async fn handle_process_info(
        &self,
        context: &CallContext<VfsProtocol>,
        process: Cite<ProcessMarker>,
    ) -> Result<ResponseKind> {
        let retained = context
            .acquire::<RetainedProcess>(process)
            .map_err(|_| Self::invalid_opaque("process"))?;
        Ok(ResponseKind::ProcessInfo(retained.0.info().await?))
    }

    async fn handle_process_signal(
        &self,
        context: &CallContext<VfsProtocol>,
        process: Cite<ProcessMarker>,
        signal: Signal,
    ) -> Result<ResponseKind> {
        let retained = context
            .acquire::<RetainedProcess>(process)
            .map_err(|_| Self::invalid_opaque("process"))?;
        retained.0.signal(signal).await?;
        Ok(ResponseKind::ProcessSignal)
    }

    async fn handle_process_terminate(
        &self,
        context: &CallContext<VfsProtocol>,
        process: Cite<ProcessMarker>,
    ) -> Result<ResponseKind> {
        let retained = context
            .acquire::<RetainedProcess>(process)
            .map_err(|_| Self::invalid_opaque("process"))?;
        retained.0.terminate().await?;
        Ok(ResponseKind::ProcessTerminate)
    }

    async fn handle_process_kill(
        &self,
        context: &CallContext<VfsProtocol>,
        process: Cite<ProcessMarker>,
    ) -> Result<ResponseKind> {
        let retained = context
            .acquire::<RetainedProcess>(process)
            .map_err(|_| Self::invalid_opaque("process"))?;
        retained.0.kill().await?;
        Ok(ResponseKind::ProcessKill)
    }

    async fn handle_process_wait(
        &self,
        context: &CallContext<VfsProtocol>,
        process: Cite<ProcessMarker>,
    ) -> Result<ResponseKind> {
        let retained = context
            .acquire::<RetainedProcess>(process)
            .map_err(|_| Self::invalid_opaque("process"))?;
        Ok(ResponseKind::ProcessWait(retained.0.wait().await?))
    }

    fn handle_process_close(
        &self,
        context: &CallContext<VfsProtocol>,
        process: Cite<ProcessMarker>,
    ) -> Result<ResponseKind> {
        context
            .unregister::<RetainedProcess>(process)
            .map_err(|_| Self::invalid_opaque("process"))?;
        Ok(ResponseKind::ProcessClose)
    }

    async fn handle_unix_vfs(
        &self,
        context: &CallContext<VfsProtocol>,
        req: UnixVfsRequest,
    ) -> Result<ResponseKind> {
        #[cfg(unix)]
        if self.mode == SessionMode::Native && self.server.vfs.is_direct() {
            let handle: OwnedFd = async {
                let path = req.path.to_native()?;
                let stream = UnixStream::connect(path).await?;
                Ok::<OwnedFd, Error>(stream.into_std()?.into())
            }
            .await?;
            return Ok(ResponseKind::UnixVfs(OpenVfsHandle::Native(OsHandle::new(
                handle,
            ))));
        }

        let vfs = self
            .server
            .vfs
            .unix_socket(Into::into(&req.path), req.key.as_deref())
            .await?;
        Ok(ResponseKind::UnixVfs(OpenVfsHandle::Opaque(
            context.register(RetainedVfs::plain(vfs)),
        )))
    }

    async fn handle_listen_unix(
        &self,
        context: &CallContext<VfsProtocol>,
        req: ListenUnixRequest,
    ) -> Result<ResponseKind> {
        // Hand over the socket when the peer can take it, as `handle_unix_vfs`
        // hands over a connection: the peer then accepts and authenticates
        // itself, and ends up with a session of its own instead of one relayed
        // through this one.
        #[cfg(unix)]
        if self.mode == SessionMode::Native && self.server.vfs.is_direct() {
            let path = req.path.to_native()?;
            let listener = crate::listener::bind_unix(&path, req.selinux_context.as_deref())?;
            let owner = context.register(RetainedListener::Path(BoundPath {
                path,
                live: true.into(),
            }));
            return Ok(ResponseKind::ListenUnix(OpenListenerHandle::Native {
                owner,
                socket: OsHandle::new(OwnedFd::from(listener)),
            }));
        }

        let listener = self
            .server
            .vfs
            .listen_unix(
                Into::into(&req.path),
                req.key.as_deref(),
                req.selinux_context.as_deref(),
            )
            .await?;
        Ok(ResponseKind::ListenUnix(OpenListenerHandle::Opaque(
            context.register(RetainedListener::Listener(listener)),
        )))
    }

    async fn handle_listener_accept(
        &self,
        context: &CallContext<VfsProtocol>,
        listener: Cite<ListenerMarker>,
    ) -> Result<ResponseKind> {
        // Acquired rather than taken: an accept that fails or is cancelled
        // leaves the listener for the next attempt.
        let retained = context
            .acquire::<RetainedListener>(listener)
            .map_err(|_| Self::invalid_opaque("listener"))?;
        let vfs = retained.accepting()?.accept().await?;
        Ok(ResponseKind::ListenerAccept(
            context.register(RetainedVfs::plain(vfs)),
        ))
    }

    async fn handle_listener_close(
        &self,
        context: &CallContext<VfsProtocol>,
        listener: Cite<ListenerMarker>,
    ) -> Result<ResponseKind> {
        // Closed in place before unregistering, so the path is gone by the
        // time the peer hears back, even if a cancelled accept still holds a
        // guard and would otherwise delay the drop.
        let retained = context
            .acquire::<RetainedListener>(listener.clone())
            .map_err(|_| Self::invalid_opaque("listener"))?;
        match &*retained {
            RetainedListener::Listener(listener) => listener.close().await?,
            #[cfg(unix)]
            RetainedListener::Path(path) => path.unlink()?,
        }
        drop(retained);
        let _ = context.unregister::<RetainedListener>(listener);
        Ok(ResponseKind::ListenerClose)
    }

    async fn handle_windows_admin(
        &self,
        context: &CallContext<VfsProtocol>,
        req: WindowsAdminRequest,
    ) -> Result<ResponseKind> {
        let vfs = self
            .server
            .vfs
            .windows_admin(Into::into(&req.cwd), req.env, req.elevate)
            .await?;
        Ok(ResponseKind::WindowsAdmin(
            context.register(RetainedVfs::plain(vfs)),
        ))
    }

    async fn handle_remove(&self, req: RemoveRequest) -> Result<ResponseKind> {
        self.server
            .vfs
            .remove(Into::into(&req.path), req.all, req.ignore, req.stop)
            .await?;
        Ok(ResponseKind::Remove)
    }

    async fn handle_metadata(&self, req: MetadataRequest) -> Result<ResponseKind> {
        let metadata = self
            .server
            .vfs
            .metadata_resolved(Into::into(&req.path), req.resolve)
            .await?;
        Ok(ResponseKind::Metadata(metadata))
    }

    async fn handle_fs_metadata(&self, req: FsMetadataRequest) -> Result<ResponseKind> {
        let metadata = self
            .server
            .vfs
            .fs_metadata(Into::into(&req.path), req.resolve)
            .await?;
        Ok(ResponseKind::FsMetadata(metadata))
    }

    async fn handle_sec_desc(&self, req: SecDescRequest) -> Result<ResponseKind> {
        let sec_desc = self
            .server
            .vfs
            .sec_desc(Into::into(&req.path), req.mask, req.resolve)
            .await?;
        Ok(ResponseKind::SecDesc(sec_desc))
    }

    async fn handle_acl(&self, req: AclRequest) -> Result<ResponseKind> {
        let acl = self
            .server
            .vfs
            .acl(Into::into(&req.path), req.kind, req.default, req.resolve)
            .await?;
        Ok(ResponseKind::Acl(acl))
    }

    async fn handle_set_acl(&self, req: SetAclRequest) -> Result<ResponseKind> {
        self.server
            .vfs
            .set_acl(
                Into::into(&req.path),
                req.kind,
                req.acl.as_ref(),
                req.default,
                req.resolve,
            )
            .await?;
        Ok(ResponseKind::SetAcl)
    }

    async fn handle_update_sec_desc(&self, req: UpdateSecDescRequest) -> Result<ResponseKind> {
        self.server
            .vfs
            .update_sec_desc(Into::into(&req.path), &req.sec_desc, req.resolve)
            .await?;
        Ok(ResponseKind::UpdateSecDesc)
    }

    async fn handle_create_dir(&self, req: CreateDirRequest) -> Result<ResponseKind> {
        self.server
            .vfs
            .create_dir(Into::into(&req.path), req.all)
            .await?;
        Ok(ResponseKind::CreateDir)
    }

    async fn handle_remove_dir(&self, req: RemoveDirRequest) -> Result<ResponseKind> {
        self.server
            .vfs
            .remove_dir(Into::into(&req.path), req.all, req.ignore)
            .await?;
        Ok(ResponseKind::RemoveDir)
    }

    async fn handle_copy(&self, req: CopyRequest) -> Result<ResponseKind> {
        self.server
            .vfs
            .copy(
                Into::into(&req.from),
                Into::into(&req.to),
                req.all,
                req.stop,
                req.follow,
                req.merge,
            )
            .await?;
        Ok(ResponseKind::Copy)
    }

    async fn handle_rename(&self, req: RenameRequest) -> Result<ResponseKind> {
        self.server
            .vfs
            .rename(Into::into(&req.from), Into::into(&req.to), req.replace)
            .await?;
        Ok(ResponseKind::Rename)
    }

    async fn handle_move(&self, req: MoveRequest) -> Result<ResponseKind> {
        self.server
            .vfs
            .move_(
                Into::into(&req.from),
                Into::into(&req.to),
                req.all,
                req.stop,
                req.merge,
            )
            .await?;
        Ok(ResponseKind::Move)
    }

    async fn handle_symlink(&self, req: SymlinkRequest) -> Result<ResponseKind> {
        match req.kind {
            SymlinkKind::Infer => {
                self.server
                    .vfs
                    .symlink(
                        Into::into(&req.cwd),
                        Into::into(&req.src),
                        Into::into(&req.dst),
                    )
                    .await
            }
            SymlinkKind::Dir => {
                self.server
                    .vfs
                    .symlink_dir(Into::into(&req.src), Into::into(&req.dst))
                    .await
            }
            SymlinkKind::File => {
                self.server
                    .vfs
                    .symlink_file(Into::into(&req.src), Into::into(&req.dst))
                    .await
            }
        }?;
        Ok(ResponseKind::Symlink)
    }

    async fn handle_hard_link(&self, req: HardLinkRequest) -> Result<ResponseKind> {
        self.server
            .vfs
            .hard_link(Into::into(&req.src), Into::into(&req.dst))
            .await?;
        Ok(ResponseKind::HardLink)
    }

    async fn handle_symlink_metadata(&self, req: MetadataRequest) -> Result<ResponseKind> {
        let metadata = self
            .server
            .vfs
            .symlink_metadata(Into::into(&req.path))
            .await?;
        Ok(ResponseKind::SymlinkMetadata(metadata))
    }

    async fn handle_update_metadata(&self, req: UpdateMetadataRequest) -> Result<ResponseKind> {
        let paths: Vec<_> = req
            .paths
            .iter()
            .map(|path| path::Path::from(path).to_path_buf())
            .collect();
        self.server.vfs.update_metadata(&paths, req.patch).await?;
        Ok(ResponseKind::UpdateMetadata)
    }

    async fn handle_canonicalize(&self, req: CanonicalizeRequest) -> Result<ResponseKind> {
        let path = self.server.vfs.canonicalize(Into::into(&req.path)).await?;
        Ok(ResponseKind::Canonicalize(path))
    }

    async fn handle_read_link(&self, req: ReadLinkRequest) -> Result<ResponseKind> {
        let path = self.server.vfs.read_link(Into::into(&req.path)).await?;
        Ok(ResponseKind::ReadLink(path))
    }

    async fn handle_read_junction(&self, req: ReadJunctionRequest) -> Result<ResponseKind> {
        let path = self.server.vfs.read_junction(Into::into(&req.path)).await?;
        Ok(ResponseKind::ReadJunction(path))
    }

    async fn handle_set_junction(&self, req: SetJunctionRequest) -> Result<ResponseKind> {
        let target = req.target.as_ref().map(Into::into);
        self.server
            .vfs
            .set_junction(Into::into(&req.path), target)
            .await?;
        Ok(ResponseKind::SetJunction)
    }

    async fn handle_create_junction(&self, req: CreateJunctionRequest) -> Result<ResponseKind> {
        self.server
            .vfs
            .create_junction(Into::into(&req.path), Into::into(&req.target))
            .await?;
        Ok(ResponseKind::CreateJunction)
    }

    async fn handle_access(&self, req: AccessRequest) -> Result<ResponseKind> {
        let mode = AccessFlags::from_bits(req.mode).unwrap_or(AccessFlags::empty());
        self.server.vfs.access(Into::into(&req.path), mode).await?;
        Ok(ResponseKind::Access)
    }

    async fn handle_glob_open(
        &self,
        context: &CallContext<VfsProtocol>,
        req: GlobRequest,
    ) -> Result<ResponseKind> {
        let mut stream = self
            .server
            .vfs
            .glob_open(req.patterns, Into::into(&req.root), req.options, req.eager)
            .await?;
        let page = stream.page(GLOB_PAGE_BYTES).await?;
        // A walk that fits one page is never retained
        let glob = (!page.done).then(|| context.register(RetainedGlob(Mutex::new(stream))));
        Ok(ResponseKind::GlobOpen { glob, page })
    }

    async fn handle_glob_next(
        &self,
        context: &CallContext<VfsProtocol>,
        glob: Cite<GlobMarker>,
    ) -> Result<ResponseKind> {
        let retained = context
            .acquire::<RetainedGlob>(glob.clone())
            .map_err(|_| Self::invalid_opaque("glob"))?;
        let page = retained.0.lock().await.page(GLOB_PAGE_BYTES).await;
        drop(retained);
        // An error ends the walk as the last page does
        if page.as_ref().map_or(true, |page| page.done) {
            let _ = context.unregister::<RetainedGlob>(glob);
        }
        Ok(ResponseKind::GlobNext(page?))
    }

    fn handle_glob_close(
        &self,
        context: &CallContext<VfsProtocol>,
        glob: Cite<GlobMarker>,
    ) -> Result<ResponseKind> {
        context
            .unregister::<RetainedGlob>(glob)
            .map_err(|_| Self::invalid_opaque("glob"))?;
        Ok(ResponseKind::GlobClose)
    }

    async fn handle_xattrs(&self, req: XattrsRequest) -> Result<ResponseKind> {
        let xattrs = self
            .server
            .vfs
            .xattrs(
                Into::into(&req.path),
                req.namespace.as_borrowed(),
                req.resolve,
            )
            .await?;
        Ok(ResponseKind::Xattrs(xattrs))
    }

    async fn handle_xattr(&self, req: XattrRequest) -> Result<ResponseKind> {
        let xattr = self
            .server
            .vfs
            .xattr(
                Into::into(&req.path),
                &req.name,
                req.namespace.as_deref(),
                req.resolve,
            )
            .await?;
        Ok(ResponseKind::Xattr(xattr))
    }

    async fn handle_set_xattr(&self, req: SetXattrRequest) -> Result<ResponseKind> {
        self.server
            .vfs
            .set_xattr(
                Into::into(&req.path),
                &req.name,
                req.namespace.as_deref(),
                &req.value,
                req.resolve,
            )
            .await?;
        Ok(ResponseKind::SetXattr)
    }

    async fn handle_remove_xattr(&self, req: XattrRequest) -> Result<ResponseKind> {
        self.server
            .vfs
            .remove_xattr(
                Into::into(&req.path),
                &req.name,
                req.namespace.as_deref(),
                req.resolve,
            )
            .await?;
        Ok(ResponseKind::RemoveXattr)
    }

    async fn handle_streams(&self, req: StreamsRequest) -> Result<ResponseKind> {
        Ok(ResponseKind::Streams(
            self.server
                .vfs
                .streams(Into::into(&req.path), req.resolve)
                .await?,
        ))
    }
}

/// A child's standard stream as the peer named it.
enum SpawnStdio<P> {
    /// A pipe end the peer retained here.
    Pipe(P),
    /// A native handle the peer passed along, used as is.
    Native(std::fs::File),
    /// A file the peer retained here.
    File(File),
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::report_handler_exit;
    use super::{Server, orderly_disconnect};
    use crate::{
        error::{Error, ErrorKind},
        path,
        protocol::{
            self, OpenFlags, OpenHandle, OpenRequest, Request, RequestKind, ResponseKind,
            VfsProtocol,
        },
    };

    fn request(kind: RequestKind) -> Request {
        Request { vfs: None, kind }
    }

    #[tokio::test]
    #[cfg(unix)]
    #[should_panic(expected = "connection handler panic")]
    async fn connection_handler_panics_are_propagated() {
        let mut handlers = tokio::task::JoinSet::new();
        handlers.spawn(async {
            panic!("connection handler panic");
            #[allow(unreachable_code)]
            Ok::<(), Error>(())
        });
        report_handler_exit(handlers.join_next().await.unwrap());
    }

    #[test]
    fn orderly_connection_close_is_expected() {
        assert!(orderly_disconnect(&Error::new(
            ErrorKind::ConnectionReset,
            "closed"
        )));
        assert!(orderly_disconnect(&Error::new(
            ErrorKind::BrokenPipe,
            "closed"
        )));
        assert!(!orderly_disconnect(&Error::new(
            ErrorKind::InvalidData,
            "bad frame"
        )));
    }

    #[tokio::test]
    async fn remote_server_replies_without_serializing_a_handle() {
        let (client_stream, server_stream) = crate::tests::duplex(4096);
        let server =
            tokio::spawn(async move { Server::new(server_stream).await.unwrap().serve().await });
        let client = protocol::rpc_builder(None)
            .client(client_stream)
            .await
            .unwrap()
            .bind::<VfsProtocol>();

        let temp = crate::test_temp::tempdir().unwrap();
        let file_path = temp.path().join("file");
        std::fs::write(&file_path, []).unwrap();
        let response = client
            .call(request(RequestKind::Open(OpenRequest {
                path: path::PathBuf::from_native(file_path)
                    .unwrap()
                    .to_path()
                    .into(),
                flags: OpenFlags::READ,
                resolve: crate::metadata::Resolve::Target,
                extra: Default::default(),
            })))
            .await
            .unwrap()
            .into_response()
            .unwrap();
        let ResponseKind::Open(OpenHandle::Opaque(file)) = response else {
            panic!("remote open did not return an opaque file");
        };
        let ResponseKind::FileClose = client
            .call(request(RequestKind::FileClose { file: file.cite() }))
            .await
            .unwrap()
            .into_response()
            .unwrap()
        else {
            panic!("file close returned the wrong response");
        };
        let error = client
            .call(request(RequestKind::FileClose { file: file.cite() }))
            .await
            .unwrap()
            .into_response()
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);

        let _ = client.call(request(RequestKind::Stop)).await.unwrap();
        client.close().await;
        server.await.unwrap().unwrap();
    }
}
