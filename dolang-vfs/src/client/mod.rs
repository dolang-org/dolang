use std::{
    collections::{HashMap, VecDeque},
    fmt,
    future::{Future, poll_fn},
    io::{self, IsTerminal},
    mem,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll, ready},
};

#[cfg(unix)]
use std::os::unix::{
    io::{AsFd, OwnedFd},
    net::UnixStream as StdUnixStream,
};
#[cfg(windows)]
use std::os::windows::io::{AsHandle, OwnedHandle};
#[cfg(all(docsrs, not(windows)))]
struct OwnedHandle;

use bytes::{Bytes, BytesMut};
#[cfg(unix)]
use dolang_rpc::auth::AuthKey;
use dolang_rpc::{
    client::Call,
    handle::{DefaultHandle, OsHandle},
    session::{Cite, Gift},
    trailer::{TrailerRecv, TrailerSend},
};
use dolang_winterop::security::{SecDesc, Sid};
use futures::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
#[cfg(unix)]
use tokio::net::UnixStream;
use tokio::task::JoinHandle;
use tokio_util::compat::{TokioAsyncReadCompatExt as _, TokioAsyncWriteCompatExt as _};

use crate::Listener;
use crate::{
    GlobOptions, MAX_FILE_READ, STREAM_CHUNK_SIZE, SessionMode, Vfs, client, direct,
    directory::{self, DirEntry},
    error::{Error, ErrorKind, Result},
    extension::Extension,
    extension::ExtensionSet,
    file::{
        self, AccessFlags, CopyDest, CopyMode, File as VfsFile, FileInner, FileLockRequest,
        OpenCaps, OpenExtra, StreamEntry,
    },
    file::{XattrEntry, XattrNamespace},
    metadata::{FsMetadata, Metadata, MetadataPatch, Mode, Resolve, Stop},
    path::{self, WellKnownPath},
    process::{
        self, PipeRecv, PipeRecvInner, PipeSend, PipeSendInner, ProcessControl, ProcessExit,
        ProcessInfo, ProcessStatus, SpawnIn, SpawnOut, StartTime, TerminationPolicy,
    },
    protocol::{
        AccessRequest, AclRequest, CanonicalizeRequest, ChildExit, CopyRequest, CreateDirRequest,
        CreateJunctionRequest, ExtensionRequest, ExtensionResponse, FsMetadataRequest, GlobPage,
        GlobRequest, HardLinkRequest, ListenUnixRequest, MetadataRequest, MoveRequest, OpenFlags,
        OpenHandle, OpenListenerHandle, OpenRequest, OpenVfsHandle, ProcessPage, QueryResponse,
        ReadJunctionRequest, ReadLinkRequest, RemoveDirRequest, RemoveRequest, RenameRequest,
        Request, RequestKind, ResponseKind, SecDescRequest, SetAclRequest, SetJunctionRequest,
        SetXattrRequest, SpawnRequest, StdioRecvTarget, StdioSendTarget, StreamsRequest,
        SymlinkKind, SymlinkRequest, UnixVfsRequest, UpdateMetadataRequest, UpdateSecDescRequest,
        VfsProtocol, VfsResponse, WellKnownPathRequest, WindowsAdminRequest, XattrNamespaceRequest,
        XattrRequest, XattrsRequest, rpc_builder,
    },
    security::{Acl, AclKind, PrincipalId, PrincipalIdKind, SecurityInfo, SidName},
    session::{
        ChildMarker, FileLockMarker, FileMarker, GlobMarker, ListenerMarker, ProcessEnumMarker,
        ProcessMarker, Query, ReadDirMarker, StdioRecvMarker, StdioSendMarker, VfsMarker,
    },
    target::TargetInfo,
};

/// Client for a VFS agent session.
///
/// Clones share one RPC connection. Generic-stream constructors create an
/// opaque-only session; Unix-socket and Windows named-pipe constructors can
/// use native handles when the peer supports them. Prefer the [`Vfs`]
/// trait when code should work with local and remote backends alike.
#[derive(Clone)]
pub struct Client {
    shared: Arc<ClientShared>,
    vfs: Option<Gift<VfsMarker>>,
    #[cfg(windows)]
    pub(crate) process: Option<Arc<crate::windows::OwnedProcess>>,
}

struct ClientShared {
    rpc: dolang_rpc::client::Client<VfsProtocol>,
    mode: SessionMode,
    query: Query,
}

/// A listener held by the peer, which accepts on our behalf and relays the
/// session through this connection.
pub(crate) struct OpaqueListener {
    client: Client,
    /// The reference, until the listener is closed.
    listener: Mutex<Option<Gift<ListenerMarker>>>,
}

impl OpaqueListener {
    fn closed() -> Error {
        Error::new(ErrorKind::NotConnected, "listener closed")
    }

    pub(crate) async fn accept(&self) -> Result<Vfs> {
        let listener = self
            .listener
            .lock()
            .unwrap()
            .as_ref()
            .map(Gift::cite)
            .ok_or_else(Self::closed)?;
        match self
            .client
            .request(RequestKind::ListenerAccept { listener })
            .await?
        {
            ResponseKind::ListenerAccept(vfs) => Ok(Vfs::from_client(
                Client::initialize(
                    self.client.shared.rpc.clone(),
                    self.client.shared.mode,
                    Some(vfs),
                )
                .await?,
            )),
            response => Err(unexpected(response).into()),
        }
    }

    pub(crate) async fn close(&self) -> Result<()> {
        let Some(listener) = self.listener.lock().unwrap().take() else {
            return Ok(());
        };
        self.client.close_listener(&listener).await
    }
}

/// A file handle returned by a [`Client`] operation.
///
/// Holds an opaque remote file reference, shared by every clone.
#[derive(Clone)]
pub struct File {
    client: Client,
    append: bool,
    shared: Arc<FileShared>,
}

struct FileShared {
    /// The reference, until the file is closed. Requests cite it under the
    /// lock and need it no longer.
    file: Mutex<Option<Gift<FileMarker>>>,
    pos: AtomicU64,
}

pub(crate) struct ReadDir {
    client: Client,
    handle: Option<Gift<ReadDirMarker>>,
    entries: VecDeque<DirEntry>,
}

impl fmt::Debug for ReadDir {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReadDir")
            .field("handle", &self.handle)
            .field("buffered", &self.entries.len())
            .finish()
    }
}

impl ReadDir {
    fn new(client: Client, handle: Gift<ReadDirMarker>) -> Self {
        Self {
            client,
            handle: Some(handle),
            entries: VecDeque::new(),
        }
    }

    pub(crate) async fn next_entry(&mut self) -> Result<Option<DirEntry>> {
        if let Some(entry) = self.entries.pop_front() {
            return Ok(Some(entry));
        }
        let Some(handle) = self.handle.as_ref().map(Gift::cite) else {
            return Ok(None);
        };
        match self
            .client
            .request(RequestKind::ReadDirNext { read_dir: handle })
            .await?
        {
            ResponseKind::ReadDirNext(page) => {
                if page.done {
                    self.handle = None;
                }
                self.entries = page.entries.into();
                Ok(self.entries.pop_front())
            }
            _ => Err(Error::new(
                ErrorKind::Other,
                "unexpected response for ReadDirNext",
            )),
        }
    }
}

impl Drop for ReadDir {
    fn drop(&mut self) {
        let Some(read_dir) = self.handle.take() else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let client = self.client.clone();
        runtime.spawn(async move {
            let _ = client
                .request(RequestKind::ReadDirClose {
                    read_dir: read_dir.cite(),
                })
                .await;
        });
    }
}

/// Client half of [`crate::glob::Stream`]. Buffers a page at a time.
pub(crate) struct GlobStream {
    client: Client,
    /// The peer's walk, until its last page or an error.
    handle: Option<Gift<GlobMarker>>,
    found: VecDeque<path::PathBuf>,
}

impl fmt::Debug for GlobStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GlobStream")
            .field("handle", &self.handle)
            .field("buffered", &self.found.len())
            .finish()
    }
}

impl GlobStream {
    pub(crate) async fn next(&mut self) -> Result<Option<path::PathBuf>> {
        loop {
            if let Some(path) = self.found.pop_front() {
                return Ok(Some(path));
            }
            let Some(glob) = self.handle.as_ref().map(Gift::cite) else {
                return Ok(None);
            };
            match self.client.request(RequestKind::GlobNext { glob }).await {
                Ok(ResponseKind::GlobNext(GlobPage { paths, done })) => {
                    if done {
                        self.handle = None;
                    }
                    self.found = paths.into();
                }
                Ok(response) => return Err(unexpected(response).into()),
                Err(error) => {
                    // The peer has let go of a walk that failed
                    self.handle = None;
                    return Err(error);
                }
            }
        }
    }

    /// Ends the walk and has the peer release it.
    pub(crate) async fn close(&mut self) {
        self.found.clear();
        if let Some(glob) = self.handle.take() {
            let _ = self
                .client
                .request(RequestKind::GlobClose { glob: glob.cite() })
                .await;
        }
    }

    /// Returns a match that takes no request to get.
    pub(crate) fn ready(&mut self) -> Option<path::PathBuf> {
        self.found.pop_front()
    }

    /// Whether `next` has nothing left to return.
    pub(crate) fn finished(&self) -> bool {
        self.handle.is_none() && self.found.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn cite(&self) -> Option<Cite<GlobMarker>> {
        self.handle.as_ref().map(Gift::cite)
    }
}

impl Drop for GlobStream {
    fn drop(&mut self) {
        let Some(glob) = self.handle.take() else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let client = self.client.clone();
        runtime.spawn(async move {
            let _ = client
                .request(RequestKind::GlobClose { glob: glob.cite() })
                .await;
        });
    }
}

/// Client half of [`crate::process::Processes`].
///
/// Buffers a page at a time, same as [`ReadDir`]: the peer decides how much to
/// send, and everything until the page is drained is answered locally.
pub(crate) struct Processes {
    client: Client,
    handle: Option<Gift<ProcessEnumMarker>>,
    entries: VecDeque<ProcessInfo>,
}

impl Processes {
    fn new(client: Client, handle: Gift<ProcessEnumMarker>) -> Self {
        Self {
            client,
            handle: Some(handle),
            entries: VecDeque::new(),
        }
    }

    pub(crate) async fn next_entry(&mut self) -> Result<Option<ProcessInfo>> {
        loop {
            if let Some(entry) = self.entries.pop_front() {
                return Ok(Some(entry));
            }
            let Some(handle) = self.handle.as_ref().map(Gift::cite) else {
                return Ok(None);
            };
            match self
                .client
                .request(RequestKind::ProcessEnumerateNext { processes: handle })
                .await?
            {
                ResponseKind::ProcessEnumerateNext(ProcessPage { entries, done }) => {
                    if done {
                        self.handle = None;
                    }
                    // A page can come back empty without being the last one:
                    // the peer stops filling it when its payload budget is
                    // spent, and entries that vanished mid-enumeration are
                    // dropped rather than counted, so an unlucky page can lose
                    // every candidate it looked at.
                    self.entries = entries.into();
                }
                response => return Err(unexpected(response).into()),
            }
        }
    }
}

impl Drop for Processes {
    fn drop(&mut self) {
        let Some(processes) = self.handle.take() else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let client = self.client.clone();
        runtime.spawn(async move {
            let _ = client
                .request(RequestKind::ProcessEnumerateClose {
                    processes: processes.cite(),
                })
                .await;
        });
    }
}

/// Client half of [`crate::process::Process`].
pub(crate) struct Process {
    client: Client,
    handle: Option<Gift<ProcessMarker>>,
}

impl Process {
    fn new(client: Client, handle: Gift<ProcessMarker>) -> Self {
        Self {
            client,
            handle: Some(handle),
        }
    }

    /// Cites the peer's handle, or reports that this one has been closed.
    ///
    /// Only [`Process::close`] can produce the closed state, and it consumes
    /// the value, so this fails for exactly one caller: a `close` that raced
    /// with an operation started before it.
    fn cite(&self) -> Result<Cite<ProcessMarker>> {
        self.handle
            .as_ref()
            .map(Gift::cite)
            .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "process handle is closed"))
    }

    pub(crate) async fn info(&self) -> Result<ProcessInfo> {
        match self
            .client
            .request(RequestKind::ProcessInfo {
                process: self.cite()?,
            })
            .await?
        {
            ResponseKind::ProcessInfo(info) => Ok(info),
            response => Err(unexpected(response).into()),
        }
    }

    pub(crate) async fn signal(&self, signal: process::Signal) -> Result<()> {
        match self
            .client
            .request(RequestKind::ProcessSignal {
                process: self.cite()?,
                signal,
            })
            .await?
        {
            ResponseKind::ProcessSignal => Ok(()),
            response => Err(unexpected(response).into()),
        }
    }

    pub(crate) async fn terminate(&self) -> Result<()> {
        match self
            .client
            .request(RequestKind::ProcessTerminate {
                process: self.cite()?,
            })
            .await?
        {
            ResponseKind::ProcessTerminate => Ok(()),
            response => Err(unexpected(response).into()),
        }
    }

    pub(crate) async fn kill(&self) -> Result<()> {
        match self
            .client
            .request(RequestKind::ProcessKill {
                process: self.cite()?,
            })
            .await?
        {
            ResponseKind::ProcessKill => Ok(()),
            response => Err(unexpected(response).into()),
        }
    }

    pub(crate) async fn wait(&self) -> Result<ProcessExit> {
        match self
            .client
            .request(RequestKind::ProcessWait {
                process: self.cite()?,
            })
            .await?
        {
            ResponseKind::ProcessWait(exit) => Ok(exit),
            response => Err(unexpected(response).into()),
        }
    }

    pub(crate) async fn close(mut self) -> Result<()> {
        let process = self.cite()?;
        self.handle = None;
        match self
            .client
            .request(RequestKind::ProcessClose { process })
            .await?
        {
            ResponseKind::ProcessClose => Ok(()),
            response => Err(unexpected(response).into()),
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let Some(process) = self.handle.take() else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let client = self.client.clone();
        runtime.spawn(async move {
            let _ = client
                .request(RequestKind::ProcessClose {
                    process: process.cite(),
                })
                .await;
        });
    }
}

pub(crate) struct FileLock {
    client: Client,
    /// The peer's handle for the held lock, taken once it is released.
    ///
    /// It names the lock directly, so releasing needs nothing from the file the
    /// lock was taken on — including the file still being open.
    lock: Option<Gift<FileLockMarker>>,
}

impl FileLock {
    pub(crate) async fn release(&mut self) -> Result<()> {
        let Some(lock) = self.lock.as_ref() else {
            return Ok(());
        };
        match self
            .client
            .request(RequestKind::FileUnlock { lock: lock.cite() })
            .await?
        {
            ResponseKind::FileUnlock => {
                self.lock = None;
                Ok(())
            }
            response => Err(unexpected(response).into()),
        }
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let Some(lock) = self.lock.take() else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let client = self.client.clone();
        runtime.spawn(async move {
            let _ = client
                .request(RequestKind::FileUnlock { lock: lock.cite() })
                .await;
        });
    }
}

impl fmt::Debug for File {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientFile")
            .field("file", &self.shared.file.lock().unwrap())
            .finish_non_exhaustive()
    }
}

/// A cursor read, until the peer answers with the data trailer.
pub(crate) struct ReadOp {
    call: Call<VfsResponse>,
    len: usize,
}

impl ReadOp {
    pub(crate) async fn cancel(mut self) {
        self.call.cancel();
        let _ = self.call.await;
    }
}

impl Future for ReadOp {
    type Output = io::Result<Body>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let result = ready!(Pin::new(&mut self.call).poll(cx));
        let (response, trailer) = result.map_err(Error::from)?.into_response_trailer();
        match response.map_err(io::Error::from)? {
            ResponseKind::FileRead => {}
            response => return Poll::Ready(Err(unexpected(response))),
        }
        let Some(recv) = trailer else {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "file read response is missing its data trailer",
            )));
        };
        Poll::Ready(Ok(Body {
            recv,
            remaining: self.len,
        }))
    }
}

/// The data trailer of a cursor read.
///
/// This reads the trailer straight into the caller's buffer, which for the
/// Do-side `fs.File` is arena memory the collector adopts without a copy. Do
/// not "simplify" the cursor path by delegating to a positional `read_at`:
/// that would land the data in an owned `BytesMut` first and cost a
/// chunk-sized copy per read, with nothing failing to say so.
pub(crate) struct Body {
    recv: TrailerRecv,
    remaining: usize,
}

impl Body {
    /// Reads the next bytes into `buf`, returning how many. Zero means the
    /// trailer is exhausted.
    pub(crate) fn poll_read_uninit(
        &mut self,
        cx: &mut Context<'_>,
        buf: &mut [mem::MaybeUninit<u8>],
    ) -> Poll<io::Result<usize>> {
        let read = ready!(self.recv.poll_read_uninit(cx, buf))?;
        if read > self.remaining {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "file read response exceeds requested length",
            )));
        }
        self.remaining -= read;
        Poll::Ready(Ok(read))
    }
}

/// A cursor write, streamed into the request's data trailer.
pub(crate) struct WriteOp {
    send: Option<TrailerSend<Call<VfsResponse>>>,
    call: Option<Call<VfsResponse>>,
    offset: u64,
    sent: usize,
}

impl WriteOp {
    /// Dropping the sender aborts a trailer still being sent; a committed one
    /// has to be cancelled and waited for.
    pub(crate) async fn cancel(mut self) {
        if let Some(mut call) = self.call.take() {
            call.cancel();
            let _ = call.await;
        }
    }
}

impl file::WriteOp for WriteOp {
    fn poll_send(&mut self, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let send = self
            .send
            .as_mut()
            .expect("file write trailer already committed");
        let sent = ready!(Pin::new(send).poll_write(cx, buf))?;
        self.sent += sent;
        Poll::Ready(Ok(sent))
    }

    fn poll_finish(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<(usize, u64)>> {
        if self.call.is_none() {
            let send = self.send.take().expect("file write already finished");
            self.call = Some(send.finish());
        }
        let call = self.call.as_mut().unwrap();
        let result = ready!(Pin::new(call).poll(cx));
        self.call = None;
        let response = result
            .map_err(Error::from)?
            .into_response()
            .map_err(io::Error::from)?;
        // A positional write lands exactly where it was aimed. An append write
        // does not: the offset it used is the peer's business, so the reply
        // carries the resulting position.
        let (written, end) = match response {
            ResponseKind::FileWrite(written) => (written, self.offset + written as u64),
            ResponseKind::FileAppend(result) => result,
            response => return Poll::Ready(Err(unexpected(response))),
        };
        if written != self.sent {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "file write response does not acknowledge the submitted trailer",
            )));
        }
        Poll::Ready(Ok((written, end)))
    }
}

/// An end-relative seek asking the peer for the file's length.
pub(crate) struct SizeOp(Call<VfsResponse>);

impl SizeOp {
    pub(crate) async fn cancel(mut self) {
        self.0.cancel();
        let _ = self.0.await;
    }
}

impl Future for SizeOp {
    type Output = io::Result<u64>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let result = ready!(Pin::new(&mut self.0).poll(cx));
        match result
            .map_err(Error::from)?
            .into_response()
            .map_err(io::Error::from)?
        {
            ResponseKind::FileSize(len) => Poll::Ready(Ok(len)),
            response => Poll::Ready(Err(unexpected(response))),
        }
    }
}

impl File {
    fn new(client: Client, file: Gift<FileMarker>, append: bool) -> Self {
        Self {
            client,
            append,
            shared: Arc::new(FileShared {
                file: Mutex::new(Some(file)),
                pos: AtomicU64::new(0),
            }),
        }
    }

    /// The cursor position, shared by every clone.
    pub(crate) fn position(&self) -> &AtomicU64 {
        &self.shared.pos
    }

    /// The client the file was opened through.
    pub(crate) fn client(&self) -> &Client {
        &self.client
    }

    /// Starts a cursor read of up to `len` bytes at `offset`.
    pub(crate) fn start_read(&self, offset: u64, len: usize) -> Result<ReadOp> {
        // A short read is always legal for `AsyncRead`, so a request for more
        // than one chunk simply comes back in several; the peer has to have
        // the whole reply in hand before it can answer at all, which is what
        // bounds this.
        let len = len.min(MAX_FILE_READ);
        let call = self.client.call(RequestKind::FileRead {
            file: self.cite()?,
            offset,
            len,
        });
        Ok(ReadOp { call, len })
    }

    /// Starts a cursor write at `offset`. Append writes have to use
    /// [`RequestKind::FileAppend`], since the offset on a positional write is
    /// ignored on an append-mode description.
    pub(crate) fn start_write(&self, offset: u64) -> Result<WriteOp> {
        let file = self.cite()?;
        let request = if self.append {
            RequestKind::FileAppend { file }
        } else {
            RequestKind::FileWrite { file, offset }
        };
        Ok(WriteOp {
            send: Some(self.client.call_with_trailer(request)),
            call: None,
            offset,
            sent: 0,
        })
    }

    /// Starts asking the peer for the file's length.
    pub(crate) fn start_size(&self) -> Result<SizeOp> {
        Ok(SizeOp(
            self.client
                .call(RequestKind::FileSize { file: self.cite()? }),
        ))
    }

    /// Cites the file, unless it has been closed.
    fn cite(&self) -> Result<Cite<FileMarker>> {
        self.shared
            .file
            .lock()
            .unwrap()
            .as_ref()
            .map(Gift::cite)
            .ok_or_else(|| Error::new(ErrorKind::Closed, "file is closed"))
    }

    /// Reads at `offset` over the wire, appending into `buf`'s spare capacity.
    ///
    /// Detached from the handle: it takes a citation and its own clone of the
    /// client, so several may be outstanding at once. Positional operations
    /// and the cursor share nothing but the file.
    pub(crate) fn read_at<'b>(
        &self,
        buf: &'b mut BytesMut,
        offset: u64,
    ) -> impl Future<Output = Result<usize>> + Send + use<'b> {
        let client = self.client.clone();
        let file = self.cite();
        async move {
            let file = file?;
            // Taken for the duration and put back below, matching the direct
            // backend's contract rather than having two: a cancelled read
            // leaves the buffer empty on either route.
            let mut taken = mem::take(buf);
            let before = taken.len();
            // The transfer runs against the taken buffer; the buffer goes back
            // to the caller afterwards whether or not it succeeded, since a
            // failed read spoils nothing about the allocation.
            let dst = &mut taken;
            let result = async move {
                // Clamped, not looped: this is the low-level positional read,
                // and a short return is part of its contract. Looping belongs
                // to the callers that need every byte.
                let len = dst.spare_capacity_mut().len().min(MAX_FILE_READ);
                if len == 0 {
                    return Ok(());
                }
                let mut trailer = Self::begin_read(client, file, offset, len).await?;
                let mut remaining = len;
                while remaining > 0 {
                    // The loop condition keeps the spare capacity from running
                    // out, so the transfer stays inside what was asked for.
                    let spare = &mut dst.spare_capacity_mut()[..remaining];
                    let read = poll_fn(|cx| trailer.poll_read_uninit(cx, spare)).await?;
                    if read == 0 {
                        return Ok(());
                    }
                    // SAFETY: the trailer initialized `read` bytes of the
                    // spare capacity.
                    unsafe { dst.set_len(dst.len() + read) };
                    remaining -= read;
                }
                Self::finish_read(&mut trailer).await
            }
            .await;
            let read = taken.len() - before;
            *buf = taken;
            Ok(result.map(|()| read)?)
        }
    }

    /// Writes `data` at `offset` over the wire, returning the byte count.
    pub(crate) fn write_at(
        &self,
        data: Bytes,
        offset: u64,
    ) -> impl Future<Output = Result<usize>> + Send + use<> {
        let client = self.client.clone();
        let file = self.cite();
        let append = self.append;
        async move {
            let file = file?;
            if append {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "cannot write at an offset on a file opened for append",
                ));
            }
            match Self::send_write(client, RequestKind::FileWrite { file, offset }, &data).await? {
                ResponseKind::FileWrite(result) => Ok(result),
                response => Err(unexpected(response).into()),
            }
        }
    }

    /// Reads into the uninitialized `buf` starting at `offset`, returning how
    /// many bytes at its front were filled.
    ///
    /// The reply trailer lands directly in `buf`, which is the point: this
    /// route exists so a caller whose destination is not a [`BytesMut`] does
    /// not pay a copy out of one. There is no intermediate storage, so nothing
    /// is lost by cancelling and nothing has to be handed back.
    pub(crate) fn read_at_into<'b>(
        &self,
        buf: &'b mut [mem::MaybeUninit<u8>],
        offset: u64,
    ) -> impl Future<Output = Result<usize>> + Send + use<'b> {
        let client = self.client.clone();
        let file = self.cite();
        async move {
            let file = file?;
            let len = buf.len().min(MAX_FILE_READ);
            if len == 0 {
                return Ok(0);
            }
            let mut trailer = Self::begin_read(client, file, offset, len).await?;
            let mut filled = 0;
            while filled < len {
                let read =
                    poll_fn(|cx| trailer.poll_read_uninit(cx, &mut buf[filled..len])).await?;
                if read == 0 {
                    // End of the reply, short of what was asked for.
                    return Ok(filled);
                }
                filled += read;
            }
            Self::finish_read(&mut trailer).await?;
            Ok(filled)
        }
    }

    /// Writes `data` at `offset` over the wire from borrowed storage.
    pub(crate) fn write_at_from<'b>(
        &self,
        data: &'b [u8],
        offset: u64,
    ) -> impl Future<Output = Result<usize>> + Send + use<'b> {
        let client = self.client.clone();
        let file = self.cite();
        let append = self.append;
        async move {
            let file = file?;
            if append {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "cannot write at an offset on a file opened for append",
                ));
            }
            // Into the trailer straight from the caller's storage: `send_write`
            // only ever wanted a slice, so borrowing costs this path nothing
            // that owning it gained.
            match Self::send_write(client, RequestKind::FileWrite { file, offset }, data).await? {
                ResponseKind::FileWrite(result) => Ok(result),
                response => Err(unexpected(response).into()),
            }
        }
    }

    /// Appends `data` over the wire, returning the byte count and the position
    /// just past what was written.
    pub(crate) fn append(
        &self,
        data: Bytes,
    ) -> impl Future<Output = Result<(usize, u64)>> + Send + use<> {
        let client = self.client.clone();
        let file = self.cite();
        async move {
            let file = file?;
            match Self::send_write(client, RequestKind::FileAppend { file }, &data).await? {
                ResponseKind::FileAppend(result) => Ok(result),
                response => Err(unexpected(response).into()),
            }
        }
    }

    /// Issues the read and hands back the trailer its bytes arrive on.
    async fn begin_read(
        client: Client,
        file: Cite<FileMarker>,
        offset: u64,
        len: usize,
    ) -> Result<TrailerRecv> {
        let (response, trailer) = client
            .call(RequestKind::FileRead { file, offset, len })
            .await?
            .into_response_trailer();
        match response? {
            ResponseKind::FileRead => (),
            response => return Err(unexpected(response).into()),
        }
        trailer.ok_or_else(|| {
            Error::new(
                ErrorKind::InvalidData,
                "file read response is missing its data trailer",
            )
        })
    }

    /// Observes the end of a fully-consumed read trailer.
    ///
    /// The peer holds the file until the trailer's terminal fragment commits,
    /// so having taken every byte is not the end of the read. Observing the end
    /// here rather than dropping mid-stream also catches a byte past the
    /// requested length as the protocol violation it is.
    async fn finish_read(trailer: &mut TrailerRecv) -> io::Result<()> {
        let mut past_the_end = [0u8; 1];
        if trailer.read(&mut past_the_end).await? != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "file read response exceeds requested length",
            ));
        }
        Ok(())
    }

    async fn send_write(client: Client, request: RequestKind, data: &[u8]) -> Result<ResponseKind> {
        let mut send = client.call_with_trailer(request);
        send.write_all(data).await?;
        send.finish().await?.into_response()
    }
}

impl File {
    /// Closes the file for every clone. Closing it again does nothing.
    pub(crate) async fn close(self) -> Result<()> {
        let Some(file) = self.shared.file.lock().unwrap().take() else {
            return Ok(());
        };
        match self
            .client
            .request(RequestKind::FileClose { file: file.cite() })
            .await?
        {
            ResponseKind::FileClose => Ok(()),
            response => Err(unexpected(response).into()),
        }
    }

    /// Whether a copy between these two handles can be asked of the peer in
    /// one request.
    ///
    /// Both citations travel in a single request that names one VFS, so they
    /// must belong to the same session *and* the same selector; anything else
    /// has to relay through this process instead.
    pub(crate) fn can_copy_data_with(&self, other: &Self) -> bool {
        self.client.is_same_vfs(&other.client)
    }

    /// Whether both handles are the same registration of the same file.
    ///
    /// A `false` here does not mean the files differ: the peer may have handed
    /// out two registrations for one file. That case is caught server-side,
    /// where both handles are local.
    pub(crate) fn is_same_file(&self, other: &Self) -> bool {
        self.can_copy_data_with(other)
            && matches!((self.cite(), other.cite()), (Ok(this), Ok(other)) if this == other)
    }

    /// Asks the peer for one bounded copy step between two of its own files,
    /// so only the result crosses the wire.
    ///
    /// Positional throughout, like `read_at`/`write_at`: neither side's cursor
    /// is consulted or disturbed, so there is no `idle` check and several may
    /// be outstanding at once.
    pub(crate) async fn copy_data(
        &self,
        dst: &Self,
        src_offset: u64,
        target: CopyDest,
        len: Option<u64>,
        mode: CopyMode,
    ) -> Result<crate::file::CopyDataResult> {
        match self
            .client
            .request(RequestKind::FileCopyData {
                src: self.cite()?,
                dst: dst.cite()?,
                src_offset,
                target,
                len,
                mode,
            })
            .await?
        {
            ResponseKind::FileCopyData(count) => Ok(count),
            response => Err(unexpected(response).into()),
        }
    }

    pub(crate) async fn set_size(&self, size: u64) -> Result<()> {
        let file = self;
        match file
            .client
            .request(RequestKind::FileSetSize {
                file: file.cite()?,
                size,
            })
            .await?
        {
            ResponseKind::FileSetSize => Ok(()),
            response => Err(unexpected(response).into()),
        }
    }

    pub(crate) async fn sync(&self, data: bool) -> Result<()> {
        let file = self;
        match file
            .client
            .request(RequestKind::FileSync {
                file: file.cite()?,
                data,
            })
            .await?
        {
            ResponseKind::FileSync => Ok(()),
            response => Err(unexpected(response).into()),
        }
    }

    pub(crate) async fn metadata(&self) -> Result<Metadata> {
        let file = self;
        match file
            .client
            .request(RequestKind::FileMetadata { file: file.cite()? })
            .await?
        {
            ResponseKind::FileMetadata(result) => Ok(result),
            response => Err(unexpected(response).into()),
        }
    }

    pub(crate) async fn fs_metadata(&self) -> Result<FsMetadata> {
        let file = self;
        match file
            .client
            .request(RequestKind::FileFsMetadata { file: file.cite()? })
            .await?
        {
            ResponseKind::FileFsMetadata(result) => Ok(result),
            response => Err(unexpected(response).into()),
        }
    }

    pub(crate) async fn acl(&self, kind: AclKind, default: bool) -> Result<Option<Acl>> {
        let file = self;
        match file
            .client
            .request(RequestKind::FileAcl {
                file: file.cite()?,
                kind,
                default,
            })
            .await?
        {
            ResponseKind::FileAcl(result) => Ok(result),
            response => Err(unexpected(response).into()),
        }
    }

    pub(crate) async fn set_acl(
        &self,
        kind: AclKind,
        acl: Option<&Acl>,
        default: bool,
    ) -> Result<()> {
        let file = self;
        match file
            .client
            .request(RequestKind::FileSetAcl {
                file: file.cite()?,
                kind,
                acl: acl.cloned(),
                default,
            })
            .await?
        {
            ResponseKind::FileSetAcl => Ok(()),
            response => Err(unexpected(response).into()),
        }
    }

    pub(crate) async fn sec_desc(
        &self,
        mask: dolang_winterop::security::SecInfo,
    ) -> Result<SecDesc> {
        let file = self;
        match file
            .client
            .request(RequestKind::FileSecDesc {
                file: file.cite()?,
                mask,
            })
            .await?
        {
            ResponseKind::FileSecDesc(result) => Ok(result),
            response => Err(unexpected(response).into()),
        }
    }

    pub(crate) async fn update_sec_desc(&self, sec_desc: &SecDesc) -> Result<()> {
        let file = self;
        match file
            .client
            .request(RequestKind::FileUpdateSecDesc {
                file: file.cite()?,
                sec_desc: sec_desc.clone(),
            })
            .await?
        {
            ResponseKind::FileUpdateSecDesc => Ok(()),
            response => Err(unexpected(response).into()),
        }
    }

    pub(crate) async fn xattrs(&self, namespace: XattrNamespace<'_>) -> Result<Vec<XattrEntry>> {
        let file = self;
        match file
            .client
            .request(RequestKind::FileXattrs {
                file: file.cite()?,
                namespace: XattrNamespaceRequest::from(namespace),
            })
            .await?
        {
            ResponseKind::FileXattrs(result) => Ok(result),
            response => Err(unexpected(response).into()),
        }
    }

    pub(crate) async fn xattr(&self, name: &str, namespace: Option<&str>) -> Result<Vec<u8>> {
        let file = self;
        match file
            .client
            .request(RequestKind::FileXattr {
                file: file.cite()?,
                name: name.to_owned(),
                namespace: namespace.map(str::to_owned),
            })
            .await?
        {
            ResponseKind::FileXattr(result) => Ok(result),
            response => Err(unexpected(response).into()),
        }
    }

    pub(crate) async fn streams(&self) -> Result<Vec<StreamEntry>> {
        let file = self;
        match file
            .client
            .request(RequestKind::FileStreams { file: file.cite()? })
            .await?
        {
            ResponseKind::FileStreams(result) => Ok(result),
            response => Err(unexpected(response).into()),
        }
    }

    pub(crate) async fn read_junction(&self) -> Result<path::PathBuf> {
        match self
            .client
            .request(RequestKind::FileReadJunction { file: self.cite()? })
            .await?
        {
            ResponseKind::FileReadJunction(result) => Ok(result),
            response => Err(unexpected(response).into()),
        }
    }

    pub(crate) async fn set_junction(&self, target: Option<path::Path<'_>>) -> Result<()> {
        let request = RequestKind::FileSetJunction {
            file: self.cite()?,
            target: target.map(Into::into),
        };
        match self.client.request(request).await? {
            ResponseKind::FileSetJunction => Ok(()),
            response => Err(unexpected(response).into()),
        }
    }

    pub(crate) async fn set_xattr(
        &self,
        name: &str,
        namespace: Option<&str>,
        value: &[u8],
    ) -> Result<()> {
        let file = self;
        match file
            .client
            .request(RequestKind::FileSetXattr {
                file: file.cite()?,
                name: name.to_owned(),
                namespace: namespace.map(str::to_owned),
                value: value.to_vec(),
            })
            .await?
        {
            ResponseKind::FileSetXattr => Ok(()),
            response => Err(unexpected(response).into()),
        }
    }

    pub(crate) async fn remove_xattr(&self, name: &str, namespace: Option<&str>) -> Result<()> {
        let file = self;
        match file
            .client
            .request(RequestKind::FileRemoveXattr {
                file: file.cite()?,
                name: name.to_owned(),
                namespace: namespace.map(str::to_owned),
            })
            .await?
        {
            ResponseKind::FileRemoveXattr => Ok(()),
            response => Err(unexpected(response).into()),
        }
    }

    pub(crate) async fn lock(&self, request: FileLockRequest) -> Result<Option<file::FileLock>> {
        let file = self;
        match file
            .client
            .request(RequestKind::FileLock {
                file: file.cite()?,
                request,
            })
            .await?
        {
            ResponseKind::FileLock(lock) => Ok({
                lock.map(|lock| {
                    file::FileLock::remote(FileLock {
                        client: file.client.clone(),
                        lock: Some(lock),
                    })
                })
            }),
            response => Err(unexpected(response).into()),
        }
    }

    pub(crate) async fn try_into_std(self) -> std::result::Result<std::fs::File, Self> {
        Err(self)
    }
}

fn query_from_wire(response: QueryResponse) -> Query {
    let QueryResponse {
        session,
        pid,
        env,
        cwd,
        current_exe,
        target,
        security,
        extensions,
        umask,
    } = response;
    Query {
        session,
        pid,
        env,
        cwd,
        current_exe,
        target,
        security,
        extensions,
        umask: umask.map(Mode::from_bits_retain),
    }
}

impl Client {
    async fn initialize(
        rpc: dolang_rpc::client::Client<VfsProtocol>,
        mode: SessionMode,
        vfs: Option<Gift<VfsMarker>>,
    ) -> Result<Self> {
        let response = rpc
            .call(Request {
                vfs: vfs.as_ref().map(Gift::cite),
                kind: RequestKind::Query,
            })
            .await?
            .into_response()?;
        let ResponseKind::Query(result) = response else {
            return Err(unexpected(response).into());
        };
        let query = query_from_wire(result);
        Ok(Self {
            shared: Arc::new(ClientShared { rpc, mode, query }),
            vfs,
            #[cfg(windows)]
            process: None,
        })
    }

    pub(crate) fn is_same_vfs(&self, other: &Self) -> bool {
        self.shared.rpc.is_same_session(&other.shared.rpc) && self.vfs == other.vfs
    }

    pub(crate) fn mode(&self) -> SessionMode {
        self.shared.mode
    }

    /// Starts an opaque-only VFS client on a bidirectional byte stream.
    ///
    /// This transport cannot transfer native handles, so files, subprocesses,
    /// and stdio endpoints are represented by remote references and relays.
    pub(crate) async fn new<T>(stream: T) -> Result<Self>
    where
        T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let rpc = rpc_builder(None).client(stream).await?.bind();
        Self::initialize(rpc, SessionMode::Remote, None).await
    }

    /// Starts an opaque-only VFS client on separate reader and writer streams.
    ///
    /// This has the same opaque-only behavior as [`new`](Self::new).
    pub(crate) async fn new_split<R, W>(reader: R, writer: W) -> Result<Self>
    where
        R: AsyncRead + Send + 'static,
        W: AsyncWrite + Send + 'static,
    {
        let rpc = rpc_builder(None).client_split(reader, writer).await?.bind();
        Self::initialize(rpc, SessionMode::Remote, None).await
    }

    /// Closes this client's RPC session and releases its transport handles.
    ///
    /// Closing any clone closes the shared session, so remaining clones can no
    /// longer issue requests.
    pub async fn close(self) {
        self.shared.rpc.clone().close().await;
    }

    /// Aborts this client's RPC session and releases its transport handles.
    ///
    /// Aborting any clone closes the shared session without waiting for the
    /// peer to close its outgoing transport.
    pub async fn abort(self) {
        self.shared.rpc.clone().abort().await;
    }

    /// Connects to an agent daemon at a Unix-domain socket path.
    ///
    /// This transport supports native file-descriptor transfer.
    #[cfg(unix)]
    pub(crate) async fn connect(path: impl AsRef<std::path::Path>) -> Result<Self> {
        Self::connect_with_key(path, None).await
    }

    /// Connects to an agent daemon at a Unix-domain socket path, proving
    /// knowledge of a pre-shared key.
    ///
    /// A socket that must be world-connectable cannot identify its peer from
    /// credentials alone, so `key` is what distinguishes the intended agent
    /// from anything else listening at that path — and, in the other
    /// direction, this client from anything else that reached the socket
    /// first. Both ends must agree: a key here requires a keyed agent, and an
    /// agent expecting one refuses an unkeyed client. See [`dolang_rpc::auth`].
    #[cfg(unix)]
    pub(crate) async fn connect_with_key(
        path: impl AsRef<std::path::Path>,
        key: Option<AuthKey>,
    ) -> Result<Self> {
        Self::from_std_stream(UnixStream::connect(path).await?.into_std()?, key).await
    }

    /// Connects using an existing Unix-domain stream.
    ///
    /// This transport supports native file-descriptor transfer.
    #[cfg(unix)]
    pub(crate) async fn from_stream(stream: UnixStream) -> Result<Self> {
        Self::from_std_stream(stream.into_std()?, None).await
    }

    #[cfg(unix)]
    pub(crate) async fn from_std_stream(
        stream: StdUnixStream,
        key: Option<AuthKey>,
    ) -> Result<Self> {
        let rpc = rpc_builder(key).client_unix(stream).await?.bind();
        Self::initialize(rpc, SessionMode::Native, None).await
    }

    /// Starts a VFS client on an already-connected Unix-domain socket file
    /// descriptor.
    ///
    /// This transport supports native file-descriptor transfer.
    #[cfg(unix)]
    pub(crate) async fn from_owned_fd(value: OwnedFd) -> Result<Self> {
        Self::from_owned_fd_with_key(value, None).await
    }

    /// Starts a VFS client on an already-connected Unix-domain socket file
    /// descriptor, proving knowledge of a pre-shared key.
    #[cfg(unix)]
    pub(crate) async fn from_owned_fd_with_key(
        value: OwnedFd,
        key: Option<AuthKey>,
    ) -> Result<Self> {
        let stream = StdUnixStream::from(value);
        stream.set_nonblocking(true)?;
        Self::from_std_stream(stream, key).await
    }

    /// Starts a VFS client on the server end of a connected Windows named pipe.
    ///
    /// # Safety
    ///
    /// `pipe` must be a valid, connected server-end named-pipe handle opened
    /// with `FILE_FLAG_OVERLAPPED` and not yet registered with an I/O
    /// completion port (such as Tokio's reactor). `server_process` must
    /// identify the trusted process at the other end of the pipe; that process
    /// can transfer handles which this process adopts.
    #[cfg(any(windows, docsrs))]
    #[cfg_attr(docsrs, doc(cfg(windows)))]
    #[cfg_attr(all(docsrs, not(windows)), allow(private_interfaces))]
    pub(crate) async unsafe fn from_named_pipe_server(
        pipe: OwnedHandle,
        server_process: OwnedHandle,
    ) -> Result<Self> {
        #[cfg(windows)]
        {
            let rpc = unsafe { rpc_builder(None).client_named_pipe_server(pipe, server_process) }
                .await?
                .bind();
            Self::initialize(rpc, SessionMode::Native, None).await
        }
        #[cfg(all(docsrs, not(windows)))]
        {
            let _ = (pipe, server_process);
            unreachable!()
        }
    }

    fn unsupported<T>(&self, operation: &str) -> Result<T> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("{operation} is not supported by a remote VFS session"),
        )
        .into())
    }

    fn call(&self, request: RequestKind) -> Call<VfsResponse> {
        self.shared.rpc.call(Request {
            vfs: self.vfs.as_ref().map(Gift::cite),
            kind: request,
        })
    }

    fn call_with_trailer(&self, request: RequestKind) -> TrailerSend<Call<VfsResponse>> {
        self.shared.rpc.call_with_trailer(Request {
            vfs: self.vfs.as_ref().map(Gift::cite),
            kind: request,
        })
    }

    pub(crate) async fn request(&self, request: RequestKind) -> Result<ResponseKind> {
        self.call(request).await?.into_response()
    }

    async fn unix_vfs(&self, path: path::Path<'_>, key: Option<&[u8]>) -> Result<Vfs> {
        // The key is sent because the peer may have to establish the nested
        // connection itself (the `Opaque` arm below), and which arm it takes
        // is its decision, not ours. When it returns a descriptor instead, we
        // authenticate locally and its copy goes unused.
        let request = UnixVfsRequest {
            path: path.into(),
            key: key.map(<[u8]>::to_vec),
        };
        match self.request(RequestKind::UnixVfs(request)).await? {
            ResponseKind::UnixVfs(result) => match result {
                OpenVfsHandle::Native(handle) => {
                    #[cfg(unix)]
                    {
                        let key = key
                            .map(AuthKey::new)
                            .transpose()
                            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
                        Ok(Vfs::from_client(
                            Self::from_owned_fd_with_key(handle.into_inner(), key).await?,
                        ))
                    }
                    #[cfg(not(unix))]
                    {
                        let _ = handle;
                        Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "received a native Unix VFS connection on a non-Unix host",
                        )
                        .into())
                    }
                }
                OpenVfsHandle::Opaque(vfs) => Ok(Vfs::from_client(
                    Self::initialize(self.shared.rpc.clone(), self.shared.mode, Some(vfs)).await?,
                )),
            },
            response => Err(unexpected(response).into()),
        }
    }

    async fn listen_unix_vfs(
        &self,
        path: path::Path<'_>,
        key: Option<&[u8]>,
        selinux_context: Option<&str>,
    ) -> Result<Listener> {
        // As with `unix_vfs`, the key travels because the peer may have to
        // accept on our behalf; when it hands back the socket instead, the
        // handshake runs here and its copy goes unused.
        let request = ListenUnixRequest {
            path: path.into(),
            key: key.map(<[u8]>::to_vec),
            selinux_context: selinux_context.map(str::to_owned),
        };
        match self.request(RequestKind::ListenUnix(request)).await? {
            ResponseKind::ListenUnix(OpenListenerHandle::Native { owner, socket }) => {
                #[cfg(unix)]
                {
                    let key = key
                        .map(AuthKey::new)
                        .transpose()
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
                    let listener = std::os::unix::net::UnixListener::from(socket.into_inner());
                    listener.set_nonblocking(true)?;
                    let listener = tokio::net::UnixListener::from_std(listener)?;
                    let unlink = crate::listener::Unlink::Remote {
                        client: self.clone(),
                        owner,
                    };
                    Ok(Listener::local(listener, key, unlink))
                }
                #[cfg(not(unix))]
                {
                    let _ = (owner, socket);
                    Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "received a native Unix listener on a non-Unix host",
                    )
                    .into())
                }
            }
            ResponseKind::ListenUnix(OpenListenerHandle::Opaque(listener)) => {
                Ok(Listener::opaque(OpaqueListener {
                    client: self.clone(),
                    listener: Mutex::new(Some(listener)),
                }))
            }
            response => Err(unexpected(response).into()),
        }
    }

    /// Closes a listener the peer holds, unlinking its path.
    pub(crate) async fn close_listener(&self, listener: &Gift<ListenerMarker>) -> Result<()> {
        let request = RequestKind::ListenerClose {
            listener: listener.cite(),
        };
        match self.request(request).await? {
            ResponseKind::ListenerClose => Ok(()),
            response => Err(unexpected(response).into()),
        }
    }

    async fn windows_admin_vfs(
        &self,
        cwd: path::Path<'_>,
        env: HashMap<String, Option<String>>,
        elevate: bool,
    ) -> Result<Vfs> {
        let request = WindowsAdminRequest {
            cwd: cwd.into(),
            env,
            elevate,
        };
        match self.request(RequestKind::WindowsAdmin(request)).await? {
            ResponseKind::WindowsAdmin(vfs) => {
                let client =
                    Self::initialize(self.shared.rpc.clone(), self.shared.mode, Some(vfs)).await?;
                #[cfg(windows)]
                let client = {
                    let mut client = client;
                    client.process.clone_from(&self.process);
                    client
                };
                Ok(Vfs::from_client(client))
            }
            response => Err(unexpected(response).into()),
        }
    }

    /// Calls a registered VFS extension.
    ///
    /// The extension must be linked into both this process and the peer
    /// serving the connection (whether that peer is a remote `dolang-vfs`
    /// process or, when `mode == SessionMode::Native`, this same process's
    /// direct backend).
    pub async fn call_extension<T: Extension>(&self, request: T::Request) -> Result<T::Response> {
        let wire = RequestKind::Extension(ExtensionRequest {
            name: T::NAME.to_string(),
            version: T::VERSION,
            payload: Box::new(request),
        });
        match self.request(wire).await? {
            ResponseKind::Extension(ExtensionResponse { payload, .. }) => Ok(*payload
                .downcast::<T::Response>()
                .expect("response type matches the extension that produced it")),
            response => Err(unexpected(response).into()),
        }
    }

    /// Signals the peer to stop, then ends this client's connection to it.
    ///
    /// The request alone only tells the peer to stop accepting work; it
    /// finishes shutting down when its incoming transport ends, so the close
    /// is part of stopping rather than a separate step a caller may forget.
    /// A failed request may mean the peer will never close its own output, so
    /// that case aborts instead of waiting for it.
    ///
    /// A nested VFS rides its parent's connection and has no transport of its
    /// own: the one that has to end is the connection the peer holds to the
    /// far end, which the peer closes while servicing this request. Closing
    /// here would take the parent session down with it.
    pub async fn stop(self) -> Result<()> {
        let stop_result = match self.request(RequestKind::Stop).await {
            Ok(ResponseKind::Stop) => Ok(()),
            Ok(response) => Err(Error::from(unexpected(response))),
            Err(error) => Err(error),
        };
        let owns_transport = self.vfs.is_none();
        #[cfg(windows)]
        if let Some(process) = self.process.clone() {
            if stop_result.is_ok() {
                if owns_transport {
                    self.close().await;
                }
            } else {
                process.terminate();
            }
            let wait_result = process.stop().await.map_err(Error::from);
            return stop_result.and(wait_result);
        }
        if owns_transport {
            if stop_result.is_ok() {
                self.close().await;
            } else {
                self.abort().await;
            }
        }
        stop_result
    }
}

fn unexpected(response: ResponseKind) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("unexpected RPC response: {response:?}"),
    )
}

fn clone_stdin_handle() -> io::Result<DefaultHandle> {
    #[cfg(unix)]
    {
        std::io::stdin().as_fd().try_clone_to_owned()
    }
    #[cfg(windows)]
    {
        std::io::stdin().as_handle().try_clone_to_owned()
    }
}

fn clone_stdout_handle() -> io::Result<DefaultHandle> {
    #[cfg(unix)]
    {
        std::io::stdout().as_fd().try_clone_to_owned()
    }
    #[cfg(windows)]
    {
        std::io::stdout().as_handle().try_clone_to_owned()
    }
}

fn clone_stderr_handle() -> io::Result<DefaultHandle> {
    #[cfg(unix)]
    {
        std::io::stderr().as_fd().try_clone_to_owned()
    }
    #[cfg(windows)]
    {
        std::io::stderr().as_handle().try_clone_to_owned()
    }
}

/// Builder for constructing a process-spawn request on a remote VFS.
///
/// Configure arguments, environment, working directory, and standard streams,
/// then call [`spawn`](crate::process::Command::spawn). This concrete API accepts host
/// [`Path`] values; use [`Vfs::command`]
/// when the target's path syntax may differ from the host's.
///
/// # Example
///
/// ```ignore
/// let child = client
///     .command("ls")
///     .arg("-l")
///     .arg("/tmp")
///     .env("RUST_LOG", "info")
///     .env_remove("DEBUG")
///     .current_dir("/home")
///     .stdin(fd)
///     .spawn()
///     .await?;
/// ```
pub struct Command<'a> {
    client: &'a Client,
    program: path::PathBuf,
    args: Vec<String>,
    env: HashMap<String, Option<String>>,
    cwd: Option<path::PathBuf>,
    stdin: ClientRecv,
    stdout: ClientSend,
    stderr: ClientSend,
    process_control: ProcessControl,
    termination_policy: TerminationPolicy,
}

/// A process spawned by a [`Client`].
///
/// It implements [`Child`]; any relay tasks for cross-domain
/// standard streams are owned by this value.
pub struct Child {
    client: Client,
    state: ClientChildState,
    /// Set while a terminate request is outstanding. The server takes the
    /// child for it, and kills it if the request is cancelled.
    terminating: bool,
    relays: ClientRelays,
    files: ChildFiles,
}

/// The files a child was given, whose cursors follow it once it exits.
#[derive(Default)]
struct ChildFiles {
    /// Files retained by the server, in the order of their positions in a
    /// [`ChildExit`].
    remote: Vec<File>,
    /// Host files handed over natively, read back here.
    native: Vec<direct::ChildFile>,
}

impl ChildFiles {
    fn sync(&mut self, exit: &ChildExit) {
        for (file, pos) in self.remote.drain(..).zip(&exit.positions) {
            file.shared.pos.store(*pos, Ordering::Relaxed);
        }
        for file in self.native.drain(..) {
            file.sync();
        }
    }
}

/// A file named as a child's standard stream, as the server will see it.
enum FileTarget {
    Retained { file: Cite<FileMarker>, pos: u64 },
    Native(OsHandle),
}

#[derive(Default)]
struct ClientRelays {
    stdin: Option<JoinHandle<()>>,
    outputs: Vec<JoinHandle<()>>,
}

#[derive(Clone, Copy)]
enum HostOutput {
    Stdout,
    Stderr,
}

#[derive(Default)]
struct PreparedRelays {
    stdin: Option<PipeSend>,
    outputs: Vec<(PipeRecv, HostOutput)>,
}

enum ClientChildState {
    Live(Gift<ChildMarker>),
    Exited(ProcessStatus),
}

struct PendingTrailerWrite {
    send: Option<TrailerSend<Call<VfsResponse>>>,
    call: Option<Call<VfsResponse>>,
    target: usize,
    sent: usize,
    unreported: usize,
}

struct PendingTrailerRead {
    recv: TrailerRecv,
    remaining: usize,
    read: usize,
}

/// A writable standard-stream endpoint owned by a remote VFS session.
///
/// This implements [`AsyncWrite`]. Closing it closes the corresponding remote
/// endpoint.
pub struct RemotePipeSend {
    client: Client,
    stdio: Option<Gift<StdioSendMarker>>,
    pending: Option<(StdioSendOperation, Call<VfsResponse>)>,
    write_body: Option<PendingTrailerWrite>,
}

/// A readable standard-stream endpoint owned by a remote VFS session.
///
/// This implements [`AsyncRead`].
pub struct RemotePipeRecv {
    client: Client,
    stdio: Option<Gift<StdioRecvMarker>>,
    pending: Option<Call<VfsResponse>>,
    read_body: Option<PendingTrailerRead>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StdioSendOperation {
    Close,
}

impl fmt::Debug for RemotePipeSend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemotePipeSend")
            .field("stdio", &self.stdio)
            .field("pending", &self.pending.as_ref().map(|p| p.0))
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for RemotePipeRecv {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemotePipeRecv")
            .field("stdio", &self.stdio)
            .field("pending", &self.pending.is_some())
            .finish_non_exhaustive()
    }
}

// Losing the transport disconnects the pipe's reader, regardless of how the
// transport reports it. Keep remote operation and non-transport RPC errors intact.
fn stdio_send_rpc_error(error: dolang_rpc::Error) -> io::Error {
    match error {
        dolang_rpc::Error::Io(_) | dolang_rpc::Error::ConnectionClosed => {
            io::Error::new(io::ErrorKind::BrokenPipe, error)
        }
        error => Error::from(error).into(),
    }
}

impl AsyncWrite for RemotePipeSend {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        if self.pending.is_some() {
            return Poll::Ready(Err(io::Error::other(
                "write polled while stdio close is pending",
            )));
        }
        if self.write_body.is_none() {
            let Some(stdio) = self.stdio.as_ref().map(Gift::cite) else {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "stdio send resource is closed",
                )));
            };
            self.write_body = Some(PendingTrailerWrite {
                send: Some(
                    self.client
                        .call_with_trailer(RequestKind::StdioSendWrite { stdio }),
                ),
                call: None,
                target: buf.len(),
                sent: 0,
                unreported: 0,
            });
        }
        let pending = self.write_body.as_mut().unwrap();
        if let Some(call) = pending.call.as_mut() {
            match Pin::new(call).poll(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(result) => {
                    let target = pending.target;
                    let unreported = pending.unreported;
                    self.write_body = None;
                    match result
                        .map_err(stdio_send_rpc_error)?
                        .into_response()
                        .map_err(io::Error::from)?
                    {
                        ResponseKind::StdioSendWrite(result) => {
                            if result != target {
                                return Poll::Ready(Err(io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    "stdio write response does not acknowledge the submitted trailer",
                                )));
                            }
                            return Poll::Ready(Ok(unreported));
                        }
                        response => return Poll::Ready(Err(unexpected(response))),
                    }
                }
            }
        }
        let remaining = pending.target - pending.sent;
        match Pin::new(pending.send.as_mut().unwrap())
            .poll_write(cx, &buf[..buf.len().min(remaining)])
        {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(error)) => {
                Poll::Ready(Err(io::Error::new(io::ErrorKind::BrokenPipe, error)))
            }
            Poll::Ready(Ok(n)) => {
                pending.sent += n;
                if pending.sent == pending.target {
                    pending.call = Some(pending.send.take().unwrap().finish());
                    pending.unreported = n;
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                Poll::Ready(Ok(n))
            }
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if let Some(pending) = self.write_body.as_mut() {
            if pending.call.is_none() {
                pending.call = Some(pending.send.take().unwrap().finish());
            }
            return match Pin::new(pending.call.as_mut().unwrap()).poll(cx) {
                Poll::Pending => Poll::Pending,
                Poll::Ready(result) => {
                    self.write_body = None;
                    Poll::Ready(result.map_err(stdio_send_rpc_error).and_then(|result| {
                        match result.into_response().map_err(io::Error::from)? {
                            ResponseKind::StdioSendWrite(_) => Ok(()),
                            response => Err(unexpected(response)),
                        }
                    }))
                }
            };
        }
        let Some((_operation, _call)) = self.pending.as_mut() else {
            return Poll::Ready(Ok(()));
        };
        Poll::Ready(Err(io::Error::other(
            "flush polled while stdio send close is pending",
        )))
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.pending.is_none() {
            match self.as_mut().poll_flush(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Ready(Ok(())) => {}
            }
        }
        if self.stdio.is_none() {
            return Poll::Ready(Ok(()));
        }
        if self.pending.is_none() {
            let stdio = self.stdio.as_ref().unwrap().cite();
            self.pending = Some((
                StdioSendOperation::Close,
                self.client.call(RequestKind::StdioSendClose { stdio }),
            ));
        }
        let (operation, call) = self.pending.as_mut().unwrap();
        debug_assert_eq!(*operation, StdioSendOperation::Close);
        match Pin::new(call).poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(result) => {
                self.pending = None;
                match result
                    .map_err(stdio_send_rpc_error)?
                    .into_response()
                    .map_err(io::Error::from)?
                {
                    ResponseKind::StdioSendClose => {
                        self.stdio.take();
                        Poll::Ready(Ok(()))
                    }
                    response => Poll::Ready(Err(unexpected(response))),
                }
            }
        }
    }
}

impl AsyncRead for RemotePipeRecv {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        loop {
            if let Some(body) = self.read_body.as_mut() {
                match Pin::new(&mut body.recv).poll_read(cx, buf) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(error)) => {
                        self.read_body = None;
                        return Poll::Ready(Err(error));
                    }
                    Poll::Ready(Ok(read)) => {
                        if read > body.remaining {
                            self.read_body = None;
                            return Poll::Ready(Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "stdio read response exceeds requested length",
                            )));
                        }
                        body.remaining -= read;
                        body.read += read;
                        if read > 0 {
                            return Poll::Ready(Ok(read));
                        }
                        let empty = body.read == 0;
                        self.read_body = None;
                        if empty {
                            return Poll::Ready(Ok(0));
                        }
                        continue;
                    }
                }
            }
            if self.pending.is_none() {
                if buf.is_empty() {
                    return Poll::Ready(Ok(0));
                }
                let Some(stdio) = &self.stdio else {
                    return Poll::Ready(Ok(0));
                };
                self.pending = Some(self.client.call(RequestKind::StdioRecvRead {
                    stdio: stdio.cite(),
                    len: buf.len(),
                }));
            }
            match Pin::new(self.pending.as_mut().unwrap()).poll(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(result) => {
                    self.pending = None;
                    let (response, trailer) = result.map_err(Error::from)?.into_response_trailer();
                    match response.map_err(io::Error::from)? {
                        ResponseKind::StdioRecvRead => {
                            let Some(data) = trailer else {
                                return Poll::Ready(Err(io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    "stdio read response is missing its data trailer",
                                )));
                            };
                            let requested = buf.len();
                            self.read_body = Some(PendingTrailerRead {
                                recv: data,
                                remaining: requested,
                                read: 0,
                            });
                            continue;
                        }
                        response => return Poll::Ready(Err(unexpected(response))),
                    }
                }
            }
        }
    }
}

impl RemotePipeSend {
    pub(crate) fn client(&self) -> &Client {
        &self.client
    }

    pub(crate) async fn try_clone(&self) -> Result<Self> {
        if self.pending.is_some() {
            return Err(Error::new(
                ErrorKind::ResourceBusy,
                "cannot clone stdio send while an operation is pending",
            ));
        }
        let stdio = self.stdio.as_ref().ok_or_else(|| {
            io::Error::new(io::ErrorKind::BrokenPipe, "stdio send resource is closed")
        })?;
        match self
            .client
            .request(RequestKind::StdioSendClone {
                stdio: stdio.cite(),
            })
            .await?
        {
            ResponseKind::StdioSendClone(stdio) => Ok(Self {
                client: self.client.clone(),
                stdio: Some(stdio),
                pending: None,
                write_body: None,
            }),
            response => Err(unexpected(response).into()),
        }
    }
}

impl RemotePipeRecv {
    pub(crate) fn client(&self) -> &Client {
        &self.client
    }

    pub(crate) async fn try_clone(&self) -> Result<Self> {
        if self.pending.is_some() {
            return Err(Error::new(
                ErrorKind::ResourceBusy,
                "cannot clone stdio receive while an operation is pending",
            ));
        }
        let stdio = self.stdio.as_ref().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "stdio receive resource is closed",
            )
        })?;
        match self
            .client
            .request(RequestKind::StdioRecvClone {
                stdio: stdio.cite(),
            })
            .await?
        {
            ResponseKind::StdioRecvClone(stdio) => Ok(Self {
                client: self.client.clone(),
                stdio: Some(stdio),
                pending: None,
                read_body: None,
            }),
            response => Err(unexpected(response).into()),
        }
    }
}

enum ClientRecv {
    Null,
    Inherit,
    Native(DefaultHandle),
    Resource(PipeRecv),
    File(VfsFile),
}

enum ClientSend {
    Null,
    Stdout,
    Inherit(HostOutput),
    Native(DefaultHandle),
    Resource(PipeSend),
    File(VfsFile),
}

impl<'a> Command<'a> {
    /// A file the spawn path should have relayed instead.
    fn foreign_file() -> Error {
        Error::new(ErrorKind::InvalidInput, "file belongs to a different VFS")
    }

    /// Prepares `file` for a child's standard stream, collecting what moves
    /// its cursor afterwards into `files`.
    fn prepare_file(
        client: &Client,
        file: VfsFile,
        send: bool,
        files: &mut ChildFiles,
    ) -> Result<FileTarget> {
        match file.inner {
            FileInner::Client(file) => {
                if !client.is_same_vfs(&file.client) {
                    return Err(Self::foreign_file());
                }
                let target = FileTarget::Retained {
                    file: file.cite()?,
                    pos: file.shared.pos.load(Ordering::Relaxed),
                };
                files.remote.push(file);
                Ok(target)
            }
            FileInner::Direct(file) => {
                if client.mode() == SessionMode::Remote {
                    return Err(Self::foreign_file());
                }
                let (handle, sync) = file.child_stdio(send)?;
                files.native.extend(sync);
                Ok(FileTarget::Native(OsHandle::new(handle.into())))
            }
        }
    }

    fn new(client: &'a Client, program: path::Path<'_>) -> Self {
        Self {
            client,
            program: program.into(),
            args: Vec::new(),
            env: HashMap::new(),
            cwd: None,
            stdin: ClientRecv::Null,
            stdout: ClientSend::Null,
            stderr: ClientSend::Null,
            process_control: ProcessControl::Foreground,
            termination_policy: TerminationPolicy::default(),
        }
    }

    async fn prepare_recv(
        client: &Client,
        stdio: ClientRecv,
        relays: &mut PreparedRelays,
        files: &mut ChildFiles,
    ) -> Result<StdioRecvTarget> {
        match stdio {
            ClientRecv::Null => Ok(StdioRecvTarget::Null),
            ClientRecv::Inherit => {
                let (send, recv) = client.pipe(None).await?;
                relays.stdin = Some(send);
                let PipeRecv(PipeRecvInner::Remote(remote)) = recv else {
                    return Err(io::Error::other(
                        "remote pipe unexpectedly returned a native receive endpoint",
                    )
                    .into());
                };
                Self::prepare_remote_recv(client, remote)
            }
            ClientRecv::Native(handle) => {
                if client.mode() == SessionMode::Remote {
                    return client.unsupported("native process stdio");
                }
                Ok(StdioRecvTarget::Native(OsHandle::new(handle)))
            }
            ClientRecv::Resource(stdio) => match stdio.0 {
                PipeRecvInner::Native(native) => {
                    if client.mode() == SessionMode::Remote {
                        return client.unsupported("native process stdio");
                    }
                    let handle = PipeRecv(PipeRecvInner::Native(native))
                        .into_blocking_handle()
                        .await?;
                    Ok(StdioRecvTarget::Native(OsHandle::new(handle)))
                }
                PipeRecvInner::Remote(remote) => Self::prepare_remote_recv(client, remote),
            },
            ClientRecv::File(file) => Ok(match Self::prepare_file(client, file, false, files)? {
                FileTarget::Retained { file, pos } => StdioRecvTarget::File { file, pos },
                FileTarget::Native(handle) => StdioRecvTarget::Native(handle),
            }),
        }
    }

    fn prepare_remote_recv(client: &Client, remote: RemotePipeRecv) -> Result<StdioRecvTarget> {
        if !client.is_same_vfs(&remote.client) {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "stdio receive belongs to a different VFS session",
            ));
        }
        Ok(StdioRecvTarget::Opaque(
            remote.stdio.as_ref().unwrap().cite(),
        ))
    }

    async fn prepare_send(
        client: &Client,
        stdio: ClientSend,
        relays: &mut PreparedRelays,
        files: &mut ChildFiles,
    ) -> Result<StdioSendTarget> {
        match stdio {
            ClientSend::Null => Ok(StdioSendTarget::Null),
            ClientSend::Stdout => Ok(StdioSendTarget::Stdout),
            ClientSend::Inherit(output) => {
                let (send, recv) = client.pipe(None).await?;
                relays.outputs.push((recv, output));
                let PipeSend(PipeSendInner::Remote(remote)) = send else {
                    return Err(io::Error::other(
                        "remote pipe unexpectedly returned a native send endpoint",
                    )
                    .into());
                };
                Self::prepare_remote_send(client, remote)
            }
            ClientSend::Native(handle) => {
                if client.mode() == SessionMode::Remote {
                    return client.unsupported("native process stdio");
                }
                Ok(StdioSendTarget::Native(OsHandle::new(handle)))
            }
            ClientSend::Resource(stdio) => match stdio.0 {
                PipeSendInner::Native(native) => {
                    if client.mode() == SessionMode::Remote {
                        return client.unsupported("native process stdio");
                    }
                    let handle = PipeSend(PipeSendInner::Native(native))
                        .into_blocking_handle()
                        .await?;
                    Ok(StdioSendTarget::Native(OsHandle::new(handle)))
                }
                PipeSendInner::Remote(remote) => Self::prepare_remote_send(client, remote),
            },
            ClientSend::File(file) => Ok(match Self::prepare_file(client, file, true, files)? {
                FileTarget::Retained { file, pos } => StdioSendTarget::File { file, pos },
                FileTarget::Native(handle) => StdioSendTarget::Native(handle),
            }),
        }
    }

    fn prepare_remote_send(client: &Client, remote: RemotePipeSend) -> Result<StdioSendTarget> {
        if !client.is_same_vfs(&remote.client) {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "stdio send belongs to a different VFS session",
            ));
        }
        Ok(StdioSendTarget::Opaque(
            remote.stdio.as_ref().unwrap().cite(),
        ))
    }

    async fn prepare_outputs(
        client: &Client,
        stdout: ClientSend,
        stderr: ClientSend,
        relays: &mut PreparedRelays,
        files: &mut ChildFiles,
    ) -> Result<(StdioSendTarget, StdioSendTarget)> {
        let stdout = Self::prepare_send(client, stdout, relays, files).await?;
        let stderr = Self::prepare_send(client, stderr, relays, files).await?;
        Ok((stdout, stderr))
    }
}

async fn relay_stdin(mut send: PipeSend) {
    let mut stdin = BufReader::with_capacity(STREAM_CHUNK_SIZE, tokio::io::stdin().compat());
    let _ = futures::io::copy_buf(&mut stdin, &mut send).await;
    let _ = send.close().await;
}

async fn relay_output<W>(recv: PipeRecv, mut output: W)
where
    W: AsyncWrite + Unpin,
{
    let mut recv = BufReader::with_capacity(STREAM_CHUNK_SIZE, recv);
    let _ = futures::io::copy_buf(&mut recv, &mut output).await;
    let _ = output.flush().await;
}

impl PreparedRelays {
    fn start(self) -> ClientRelays {
        let stdin = self.stdin.map(|send| tokio::spawn(relay_stdin(send)));
        let outputs = self
            .outputs
            .into_iter()
            .map(|(recv, output)| match output {
                HostOutput::Stdout => {
                    tokio::spawn(relay_output(recv, tokio::io::stdout().compat_write()))
                }
                HostOutput::Stderr => {
                    tokio::spawn(relay_output(recv, tokio::io::stderr().compat_write()))
                }
            })
            .collect();
        ClientRelays { stdin, outputs }
    }
}

impl ClientRelays {
    fn abort_stdin(&mut self) {
        if let Some(stdin) = self.stdin.take() {
            stdin.abort();
        }
    }

    fn finish(&mut self) {
        self.abort_stdin();
        self.outputs.clear();
    }
}

impl Child {
    fn result(&self) -> Option<Result<ProcessStatus>> {
        match &self.state {
            ClientChildState::Live(_) => None,
            ClientChildState::Exited(status) => Some(Ok(*status)),
        }
    }

    fn store_result(&mut self, status: ProcessStatus) {
        self.state = ClientChildState::Exited(status);
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        // Reaping the child is the opaque's own business: dropping the last
        // handle on it releases the registration, which drops the retained
        // child on the server. Only the relays need winding down here.
        self.relays.finish();
    }
}

impl Child {
    pub(crate) async fn wait(&mut self) -> Result<ProcessStatus> {
        if let Some(result) = self.result() {
            return result;
        }
        let ClientChildState::Live(child) = &self.state else {
            unreachable!();
        };
        match self
            .client
            .request(RequestKind::ChildWait {
                child: child.cite(),
            })
            .await?
        {
            ResponseKind::ChildWait(exit) => {
                self.relays.finish();
                self.files.sync(&exit);
                self.store_result(exit.status);
                self.result().unwrap()
            }
            response => Err(unexpected(response).into()),
        }
    }

    pub(crate) async fn terminate(&mut self) -> Result<Option<ProcessStatus>> {
        self.relays.abort_stdin();
        if let Some(result) = self.result() {
            return result.map(Some);
        }
        let ClientChildState::Live(child) = &self.state else {
            unreachable!();
        };
        let request = RequestKind::ChildTerminate {
            child: child.cite(),
        };
        self.terminating = true;
        let response = self.client.request(request).await;
        self.terminating = false;
        match response? {
            ResponseKind::ChildTerminate(exit) => Ok(self.ended(exit)),
            response => Err(unexpected(response).into()),
        }
    }

    pub(crate) async fn kill(&mut self) -> Result<Option<ProcessStatus>> {
        self.relays.abort_stdin();
        if let Some(result) = self.result() {
            return result.map(Some);
        }
        if self.terminating {
            // The server kills the child of a cancelled terminate request,
            // and its status goes unreported
            self.relays.finish();
            return Ok(None);
        }
        let ClientChildState::Live(child) = &self.state else {
            unreachable!();
        };
        match self
            .client
            .request(RequestKind::ChildKill {
                child: child.cite(),
            })
            .await?
        {
            ResponseKind::ChildKill(exit) => Ok(self.ended(exit)),
            response => Err(unexpected(response).into()),
        }
    }

    /// Records the exit a terminate or kill request reported, if any.
    fn ended(&mut self, exit: Option<ChildExit>) -> Option<ProcessStatus> {
        self.relays.finish();
        let exit = exit?;
        self.files.sync(&exit);
        self.store_result(exit.status);
        Some(exit.status)
    }
}

impl<'a> Command<'a> {
    pub(crate) fn arg(&mut self, arg: &str) -> &mut Self {
        self.args.push(arg.to_owned());
        self
    }

    pub(crate) fn env(&mut self, key: &str, val: &str) -> &mut Self {
        self.env.insert(key.to_owned(), Some(val.to_owned()));
        self
    }

    pub(crate) fn env_remove(&mut self, key: &str) -> &mut Self {
        self.env.insert(key.to_owned(), None);
        self
    }

    pub(crate) fn current_dir(&mut self, dir: path::Path<'_>) -> &mut Self {
        self.cwd = Some(dir.into());
        self
    }

    pub(crate) fn stdin(&mut self, stdio: SpawnIn) -> Result<&mut Self> {
        let stdio = match stdio {
            SpawnIn::Pipe(stdio) => stdio,
            SpawnIn::File(file) => {
                self.stdin = ClientRecv::File(file);
                return Ok(self);
            }
        };
        if let PipeRecvInner::Remote(remote) = &stdio.0
            && !self.client.is_same_vfs(&remote.client)
        {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "stdio receive belongs to a different VFS session",
            ));
        }
        self.stdin = ClientRecv::Resource(stdio);
        Ok(self)
    }

    pub(crate) fn stdout(&mut self, stdio: SpawnOut) -> Result<&mut Self> {
        let stdio = match stdio {
            SpawnOut::Pipe(stdio) => stdio,
            SpawnOut::File(file) => {
                self.stdout = ClientSend::File(file);
                return Ok(self);
            }
        };
        if let PipeSendInner::Remote(remote) = &stdio.0
            && !self.client.is_same_vfs(&remote.client)
        {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "stdio send belongs to a different VFS session",
            ));
        }
        self.stdout = ClientSend::Resource(stdio);
        Ok(self)
    }

    pub(crate) fn stdin_inherit(&mut self) -> Result<&mut Self> {
        self.stdin = if self.client.mode() == SessionMode::Remote {
            if std::io::stdin().is_terminal() {
                ClientRecv::Null
            } else {
                ClientRecv::Inherit
            }
        } else {
            ClientRecv::Native(clone_stdin_handle()?)
        };
        Ok(self)
    }

    pub(crate) fn stdout_inherit(&mut self) -> Result<&mut Self> {
        self.stdout = if self.client.mode() == SessionMode::Remote {
            ClientSend::Inherit(HostOutput::Stdout)
        } else {
            ClientSend::Native(clone_stdout_handle()?)
        };
        Ok(self)
    }

    pub(crate) fn stdout_inherit_stderr(&mut self) -> Result<&mut Self> {
        self.stdout = if self.client.mode() == SessionMode::Remote {
            ClientSend::Inherit(HostOutput::Stderr)
        } else {
            ClientSend::Native(clone_stderr_handle()?)
        };
        Ok(self)
    }

    pub(crate) fn stdin_null(&mut self) -> &mut Self {
        self.stdin = ClientRecv::Null;
        self
    }

    pub(crate) fn stdout_null(&mut self) -> &mut Self {
        self.stdout = ClientSend::Null;
        self
    }

    pub(crate) fn stderr(&mut self, stdio: SpawnOut) -> Result<&mut Self> {
        let stdio = match stdio {
            SpawnOut::Pipe(stdio) => stdio,
            SpawnOut::File(file) => {
                self.stderr = ClientSend::File(file);
                return Ok(self);
            }
        };
        if let PipeSendInner::Remote(remote) = &stdio.0
            && !self.client.is_same_vfs(&remote.client)
        {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "stdio send belongs to a different VFS session",
            ));
        }
        self.stderr = ClientSend::Resource(stdio);
        Ok(self)
    }

    pub(crate) fn stderr_inherit(&mut self) -> Result<&mut Self> {
        self.stderr = if self.client.mode() == SessionMode::Remote {
            ClientSend::Inherit(HostOutput::Stderr)
        } else {
            ClientSend::Native(clone_stderr_handle()?)
        };
        Ok(self)
    }

    pub(crate) fn stderr_to_stdout(&mut self) -> Result<&mut Self> {
        self.stderr = ClientSend::Stdout;
        Ok(self)
    }

    pub(crate) fn stderr_inherit_stdout(&mut self) -> Result<&mut Self> {
        self.stderr = if self.client.mode() == SessionMode::Remote {
            ClientSend::Inherit(HostOutput::Stdout)
        } else {
            ClientSend::Native(clone_stdout_handle()?)
        };
        Ok(self)
    }

    pub(crate) fn stderr_null(&mut self) -> &mut Self {
        self.stderr = ClientSend::Null;
        self
    }

    pub(crate) fn process_control(&mut self, control: ProcessControl) -> &mut Self {
        self.process_control = control;
        self
    }

    pub(crate) fn termination_policy(&mut self, policy: TerminationPolicy) -> &mut Self {
        self.termination_policy = policy;
        self
    }

    pub(crate) async fn spawn(self) -> Result<Child> {
        let Self {
            client,
            program,
            args,
            env,
            cwd,
            stdin,
            stdout,
            stderr,
            process_control,
            termination_policy,
        } = self;
        let mut relays = PreparedRelays::default();
        let mut files = ChildFiles::default();
        let stdin = Self::prepare_recv(client, stdin, &mut relays, &mut files).await?;
        let (stdout, stderr) =
            Self::prepare_outputs(client, stdout, stderr, &mut relays, &mut files).await?;
        let req = SpawnRequest {
            program,
            args,
            env,
            cwd,
            stdin,
            stdout,
            stderr,
            process_control,
            termination_policy,
        };
        match client.request(RequestKind::Spawn(req)).await? {
            ResponseKind::Spawn(child) => Ok(Child {
                client: client.clone(),
                state: ClientChildState::Live(child),
                terminating: false,
                relays: relays.start(),
                files,
            }),
            response => Err(unexpected(response).into()),
        }
    }
}

/// Builder for opening files through a [`Client`].
///
/// Configure access and creation modes, then call
/// [`OpenOptions::open`](crate::file::OpenOptions::open). This concrete API accepts
/// host [`Path`] values; use
/// [`Vfs::open_options`] when the target's path
/// syntax may differ from the host's.
///
/// # Example
///
/// ```ignore
/// let file = client
///     .open_options()
///     .read(true)
///     .write(true)
///     .create(true)
///     .open("/tmp/myfile.txt")
///     .await?;
/// ```
pub struct OpenOptions<'a> {
    client: &'a Client,
    flags: OpenFlags,
    resolve: Resolve,
    extra: OpenExtra,
}

impl<'a> OpenOptions<'a> {
    fn new(client: &'a Client) -> Self {
        Self {
            client,
            flags: OpenFlags::empty(),
            resolve: Resolve::Target,
            extra: OpenExtra::default(),
        }
    }
}

impl OpenOptions<'_> {
    pub fn read(&mut self, read: bool) -> &mut Self {
        self.flags.set(OpenFlags::READ, read);
        self
    }

    pub fn write(&mut self, write: bool) -> &mut Self {
        self.flags.set(OpenFlags::WRITE, write);
        self
    }

    pub fn append(&mut self, append: bool) -> &mut Self {
        self.flags.set(OpenFlags::APPEND, append);
        self
    }

    pub fn create(&mut self, create: bool) -> &mut Self {
        self.flags.set(OpenFlags::CREATE, create);
        self
    }

    pub fn create_new(&mut self, create_new: bool) -> &mut Self {
        self.flags.set(OpenFlags::CREATE_NEW, create_new);
        self
    }

    pub fn truncate(&mut self, truncate: bool) -> &mut Self {
        self.flags.set(OpenFlags::TRUNCATE, truncate);
        self
    }

    pub fn resolve(&mut self, resolve: Resolve) -> &mut Self {
        self.resolve = resolve;
        self
    }

    pub(crate) fn extra(&mut self) -> &mut OpenExtra {
        &mut self.extra
    }

    pub(crate) fn caps(&self) -> OpenCaps {
        OpenCaps::new(
            self.flags.contains(OpenFlags::READ),
            self.flags.contains(OpenFlags::WRITE),
            self.flags.contains(OpenFlags::APPEND),
            self.extra.access,
        )
    }

    pub async fn open(&self, path: path::Path<'_>) -> Result<VfsFile> {
        let req = OpenRequest {
            path: path.into(),
            flags: self.flags,
            resolve: self.resolve,
            extra: self.extra.clone(),
        };
        let caps = self.caps();
        match self.client.request(RequestKind::Open(req)).await? {
            ResponseKind::Open(result) => match result {
                OpenHandle::Native(handle) => Ok(VfsFile::direct(direct::File::from_std(
                    handle.into_inner().into(),
                    caps.read,
                    caps.write,
                    caps.append,
                ))),
                OpenHandle::Opaque(file) => Ok(VfsFile::client(client::File::new(
                    self.client.clone(),
                    file,
                    caps.append,
                ))),
            },
            response => Err(unexpected(response).into()),
        }
    }
}

impl Client {
    pub fn env(&self) -> Box<dyn Iterator<Item = (String, String)> + '_> {
        Box::new(
            self.shared
                .query
                .env
                .iter()
                .map(|(key, value)| (key.clone(), value.clone())),
        )
    }

    pub fn cwd(&self) -> path::Path<'_> {
        self.shared.query.cwd.to_path()
    }

    pub fn session(&self) -> uuid::Uuid {
        self.shared.query.session
    }

    pub fn pid(&self) -> u32 {
        self.shared.query.pid
    }

    pub fn umask(&self) -> Option<Mode> {
        self.shared.query.umask
    }

    pub fn current_exe(&self) -> path::Path<'_> {
        self.shared.query.current_exe.to_path()
    }

    pub fn target(&self) -> &TargetInfo {
        &self.shared.query.target
    }

    pub fn security(&self) -> &SecurityInfo {
        &self.shared.query.security
    }

    pub fn extensions(&self) -> &ExtensionSet {
        &self.shared.query.extensions
    }

    pub fn open_options(&self) -> OpenOptions<'_> {
        OpenOptions::new(self)
    }

    pub fn command(&self, program: path::Path<'_>) -> Command<'_> {
        Command::new(self, program)
    }

    pub async fn access(&self, path: path::Path<'_>, mode: AccessFlags) -> Result<()> {
        let request = AccessRequest {
            path: path.to_path_buf(),
            mode: mode.bits(),
        };
        match self.request(RequestKind::Access(request)).await? {
            ResponseKind::Access => Ok(()),
            response => Err(unexpected(response).into()),
        }
    }

    pub async fn unix_socket(&self, path: path::Path<'_>, key: Option<&[u8]>) -> Result<Vfs> {
        self.unix_vfs(path, key).await
    }

    pub async fn windows_admin(
        &self,
        cwd: path::Path<'_>,
        env: HashMap<String, Option<String>>,
        elevate: bool,
    ) -> Result<Vfs> {
        self.windows_admin_vfs(cwd, env, elevate).await
    }

    pub async fn listen_unix(
        &self,
        path: path::Path<'_>,
        key: Option<&[u8]>,
        selinux_context: Option<&str>,
    ) -> Result<Listener> {
        self.listen_unix_vfs(path, key, selinux_context).await
    }

    pub async fn pipe(&self, buf_size: Option<usize>) -> Result<(PipeSend, PipeRecv)> {
        if self.mode() == SessionMode::Native {
            return process::pipe(buf_size).map_err(Into::into);
        }
        match self.request(RequestKind::Pipe { buf_size }).await? {
            ResponseKind::Pipe(pipe) => Ok({
                (
                    PipeSend::remote(RemotePipeSend {
                        client: self.clone(),
                        stdio: Some(pipe.send),
                        pending: None,
                        write_body: None,
                    }),
                    PipeRecv::remote(RemotePipeRecv {
                        client: self.clone(),
                        stdio: Some(pipe.recv),
                        pending: None,
                        read_body: None,
                    }),
                )
            }),
            response => Err(unexpected(response).into()),
        }
    }

    pub async fn user_name(&self, uid: u32) -> Result<String> {
        match self.request(RequestKind::UserName { uid }).await? {
            ResponseKind::UserName(result) => Ok(result),
            response => Err(unexpected(response).into()),
        }
    }

    pub async fn user_id(&self, name: &str) -> Result<u32> {
        match self
            .request(RequestKind::UserId {
                name: name.to_owned(),
            })
            .await?
        {
            ResponseKind::UserId(result) => Ok(result),
            response => Err(unexpected(response).into()),
        }
    }

    pub async fn group_name(&self, gid: u32) -> Result<String> {
        match self.request(RequestKind::GroupName { gid }).await? {
            ResponseKind::GroupName(result) => Ok(result),
            response => Err(unexpected(response).into()),
        }
    }

    pub async fn group_id(&self, name: &str) -> Result<u32> {
        match self
            .request(RequestKind::GroupId {
                name: name.to_owned(),
            })
            .await?
        {
            ResponseKind::GroupId(result) => Ok(result),
            response => Err(unexpected(response).into()),
        }
    }

    pub async fn sid_name(&self, sid: &Sid) -> Result<SidName> {
        match self
            .request(RequestKind::SidName { sid: sid.clone() })
            .await?
        {
            ResponseKind::SidName(result) => Ok(result),
            response => Err(unexpected(response).into()),
        }
    }

    pub async fn account_name(&self, name: &str) -> Result<SidName> {
        match self
            .request(RequestKind::AccountName {
                name: name.to_owned(),
            })
            .await?
        {
            ResponseKind::AccountName(result) => Ok(result),
            response => Err(unexpected(response).into()),
        }
    }

    pub async fn resolve_principal_id(
        &self,
        input: PrincipalId,
        want: PrincipalIdKind,
    ) -> Result<PrincipalId> {
        match self
            .request(RequestKind::ResolvePrincipalId { input, want })
            .await?
        {
            ResponseKind::ResolvePrincipalId(result) => Ok(result),
            response => Err(unexpected(response).into()),
        }
    }

    pub(crate) async fn processes(&self) -> Result<process::Processes> {
        match self.request(RequestKind::ProcessEnumerate).await? {
            ResponseKind::ProcessEnumerate(processes) => Ok(process::Processes::client(
                Processes::new(self.clone(), processes),
            )),
            response => Err(unexpected(response).into()),
        }
    }

    pub(crate) async fn describe_process(&self, pid: u32) -> Result<ProcessInfo> {
        match self.request(RequestKind::ProcessDescribe { pid }).await? {
            ResponseKind::ProcessDescribe(info) => Ok(info),
            response => Err(unexpected(response).into()),
        }
    }

    pub(crate) async fn open_process(
        &self,
        pid: u32,
        start: Option<StartTime>,
    ) -> Result<process::Process> {
        match self
            .request(RequestKind::ProcessOpen { pid, start })
            .await?
        {
            ResponseKind::ProcessOpen(process) => Ok(process::Process::client(
                pid,
                Process::new(self.clone(), process),
            )),
            response => Err(unexpected(response).into()),
        }
    }

    pub(crate) async fn read_dir(&self, path: path::Path<'_>) -> Result<directory::ReadDir> {
        match self
            .request(RequestKind::ReadDir { path: path.into() })
            .await?
        {
            ResponseKind::ReadDir(read_dir) => Ok(directory::ReadDir::client(ReadDir::new(
                self.clone(),
                read_dir,
            ))),
            response => Err(unexpected(response).into()),
        }
    }

    pub async fn which(
        &self,
        program: path::Path<'_>,
        path: Option<&str>,
        cwd: Option<path::Path<'_>>,
    ) -> Result<Option<path::PathBuf>> {
        let request = RequestKind::Which {
            program: program.into(),
            path: path.map(str::to_owned),
            cwd: cwd.map(Into::into),
        };
        match self.request(request).await? {
            ResponseKind::Which(result) => Ok(result),
            response => Err(unexpected(response).into()),
        }
    }

    pub async fn well_known_path(
        &self,
        key: WellKnownPath,
        app: Option<&str>,
        env: &HashMap<String, Option<String>>,
    ) -> Result<Option<path::PathBuf>> {
        let request = WellKnownPathRequest {
            key,
            app: app.map(str::to_owned),
            env: env.clone(),
        };
        match self.request(RequestKind::WellKnownPath(request)).await? {
            ResponseKind::WellKnownPath(result) => Ok(result),
            response => Err(unexpected(response).into()),
        }
    }

    pub async fn clear_cache(&self) -> Result<()> {
        match self.request(RequestKind::ClearCache).await? {
            ResponseKind::ClearCache => Ok(()),
            response => Err(unexpected(response).into()),
        }
    }

    pub async fn xattrs(
        &self,
        path: path::Path<'_>,
        namespace: XattrNamespace<'_>,
        resolve: Resolve,
    ) -> Result<Vec<XattrEntry>> {
        let request = XattrsRequest {
            path: path.into(),
            namespace: namespace.into(),
            resolve,
        };
        match self.request(RequestKind::Xattrs(request)).await? {
            ResponseKind::Xattrs(result) => Ok(result),
            response => Err(unexpected(response).into()),
        }
    }

    pub async fn streams(
        &self,
        path: path::Path<'_>,
        resolve: Resolve,
    ) -> Result<Vec<StreamEntry>> {
        let request = StreamsRequest {
            path: path.into(),
            resolve,
        };
        match self.request(RequestKind::Streams(request)).await? {
            ResponseKind::Streams(result) => Ok(result),
            response => Err(unexpected(response).into()),
        }
    }

    pub async fn xattr(
        &self,
        path: path::Path<'_>,
        name: &str,
        namespace: Option<&str>,
        resolve: Resolve,
    ) -> Result<Vec<u8>> {
        let request = XattrRequest {
            path: path.into(),
            name: name.to_owned(),
            namespace: namespace.map(str::to_owned),
            resolve,
        };
        match self.request(RequestKind::Xattr(request)).await? {
            ResponseKind::Xattr(result) => Ok(result),
            response => Err(unexpected(response).into()),
        }
    }

    pub async fn set_xattr(
        &self,
        path: path::Path<'_>,
        name: &str,
        namespace: Option<&str>,
        value: &[u8],
        resolve: Resolve,
    ) -> Result<()> {
        let request = SetXattrRequest {
            path: path.into(),
            name: name.to_owned(),
            namespace: namespace.map(str::to_owned),
            value: value.to_vec(),
            resolve,
        };
        match self.request(RequestKind::SetXattr(request)).await? {
            ResponseKind::SetXattr => Ok(()),
            response => Err(unexpected(response).into()),
        }
    }

    pub async fn remove_xattr(
        &self,
        path: path::Path<'_>,
        name: &str,
        namespace: Option<&str>,
        resolve: Resolve,
    ) -> Result<()> {
        let request = XattrRequest {
            path: path.into(),
            name: name.to_owned(),
            namespace: namespace.map(str::to_owned),
            resolve,
        };
        match self.request(RequestKind::RemoveXattr(request)).await? {
            ResponseKind::RemoveXattr => Ok(()),
            response => Err(unexpected(response).into()),
        }
    }

    pub async fn remove(
        &self,
        path: path::Path<'_>,
        all: bool,
        ignore: bool,
        stop: Stop,
    ) -> Result<()> {
        let request = RemoveRequest {
            path: path.into(),
            all,
            ignore,
            stop,
        };
        match self.request(RequestKind::Remove(request)).await? {
            ResponseKind::Remove => Ok(()),
            response => Err(unexpected(response).into()),
        }
    }

    pub async fn metadata(&self, path: path::Path<'_>, resolve: Resolve) -> Result<Metadata> {
        let request = MetadataRequest {
            path: path.into(),
            resolve,
        };
        match self.request(RequestKind::Metadata(request)).await? {
            ResponseKind::Metadata(result) => Ok(result),
            response => Err(unexpected(response).into()),
        }
    }

    pub async fn fs_metadata(&self, path: path::Path<'_>, resolve: Resolve) -> Result<FsMetadata> {
        let request = FsMetadataRequest {
            path: path.into(),
            resolve,
        };
        match self.request(RequestKind::FsMetadata(request)).await? {
            ResponseKind::FsMetadata(result) => Ok(result),
            response => Err(unexpected(response).into()),
        }
    }

    pub async fn acl(
        &self,
        path: path::Path<'_>,
        kind: AclKind,
        default: bool,
        resolve: Resolve,
    ) -> Result<Option<Acl>> {
        let request = AclRequest {
            path: path.into(),
            kind,
            default,
            resolve,
        };
        match self.request(RequestKind::Acl(request)).await? {
            ResponseKind::Acl(result) => Ok(result),
            response => Err(unexpected(response).into()),
        }
    }

    pub async fn set_acl(
        &self,
        path: path::Path<'_>,
        kind: AclKind,
        acl: Option<&Acl>,
        default: bool,
        resolve: Resolve,
    ) -> Result<()> {
        let request = SetAclRequest {
            path: path.into(),
            kind,
            acl: acl.cloned(),
            default,
            resolve,
        };
        match self.request(RequestKind::SetAcl(request)).await? {
            ResponseKind::SetAcl => Ok(()),
            response => Err(unexpected(response).into()),
        }
    }

    pub async fn sec_desc(
        &self,
        path: path::Path<'_>,
        mask: dolang_winterop::security::SecInfo,
        resolve: Resolve,
    ) -> Result<SecDesc> {
        let request = SecDescRequest {
            path: path.into(),
            mask,
            resolve,
        };
        match self.request(RequestKind::SecDesc(request)).await? {
            ResponseKind::SecDesc(result) => Ok(result),
            response => Err(unexpected(response).into()),
        }
    }

    pub async fn update_sec_desc(
        &self,
        path: path::Path<'_>,
        sec_desc: &SecDesc,
        resolve: Resolve,
    ) -> Result<()> {
        let request = UpdateSecDescRequest {
            path: path.into(),
            sec_desc: sec_desc.clone(),
            resolve,
        };
        match self.request(RequestKind::UpdateSecDesc(request)).await? {
            ResponseKind::UpdateSecDesc => Ok(()),
            response => Err(unexpected(response).into()),
        }
    }

    pub async fn create_dir(
        &self,
        path: path::Path<'_>,
        all: bool,
        mode: Option<crate::metadata::Mode>,
    ) -> Result<()> {
        let request = CreateDirRequest {
            path: path.into(),
            all,
            mode,
        };
        match self.request(RequestKind::CreateDir(request)).await? {
            ResponseKind::CreateDir => Ok(()),
            response => Err(unexpected(response).into()),
        }
    }

    pub async fn remove_dir(&self, path: path::Path<'_>, all: bool, ignore: bool) -> Result<()> {
        let request = RemoveDirRequest {
            path: path.into(),
            ignore,
            all,
        };
        match self.request(RequestKind::RemoveDir(request)).await? {
            ResponseKind::RemoveDir => Ok(()),
            response => Err(unexpected(response).into()),
        }
    }

    pub async fn copy(
        &self,
        from: path::Path<'_>,
        to: path::Path<'_>,
        all: bool,
        stop: Option<Stop>,
        follow: bool,
        merge: bool,
    ) -> Result<()> {
        let request = CopyRequest {
            from: from.into(),
            to: to.into(),
            all,
            stop,
            follow,
            merge,
        };
        match self.request(RequestKind::Copy(request)).await? {
            ResponseKind::Copy => Ok(()),
            response => Err(unexpected(response).into()),
        }
    }

    pub async fn rename(
        &self,
        from: path::Path<'_>,
        to: path::Path<'_>,
        replace: bool,
    ) -> Result<()> {
        let request = RenameRequest {
            from: from.into(),
            to: to.into(),
            replace,
        };
        match self.request(RequestKind::Rename(request)).await? {
            ResponseKind::Rename => Ok(()),
            response => Err(unexpected(response).into()),
        }
    }

    pub async fn move_(
        &self,
        from: path::Path<'_>,
        to: path::Path<'_>,
        all: bool,
        stop: Stop,
        merge: bool,
    ) -> Result<()> {
        let request = MoveRequest {
            from: from.into(),
            to: to.into(),
            all,
            stop,
            merge,
        };
        match self.request(RequestKind::Move(request)).await? {
            ResponseKind::Move => Ok(()),
            response => Err(unexpected(response).into()),
        }
    }

    pub async fn symlink(
        &self,
        cwd: path::Path<'_>,
        src: path::Path<'_>,
        dst: path::Path<'_>,
    ) -> Result<()> {
        let request = SymlinkRequest {
            cwd: cwd.into(),
            src: src.into(),
            dst: dst.into(),
            kind: SymlinkKind::Infer,
        };
        match self.request(RequestKind::Symlink(request)).await? {
            ResponseKind::Symlink => Ok(()),
            response => Err(unexpected(response).into()),
        }
    }

    pub async fn hard_link(&self, src: path::Path<'_>, dst: path::Path<'_>) -> Result<()> {
        let request = HardLinkRequest {
            src: src.into(),
            dst: dst.into(),
        };
        match self.request(RequestKind::HardLink(request)).await? {
            ResponseKind::HardLink => Ok(()),
            response => Err(unexpected(response).into()),
        }
    }

    pub async fn symlink_dir(&self, src: path::Path<'_>, dst: path::Path<'_>) -> Result<()> {
        let request = SymlinkRequest {
            cwd: path::PathBuf::empty(src.kind()),
            src: src.into(),
            dst: dst.into(),
            kind: SymlinkKind::Dir,
        };
        match self.request(RequestKind::Symlink(request)).await? {
            ResponseKind::Symlink => Ok(()),
            response => Err(unexpected(response).into()),
        }
    }

    pub async fn symlink_file(&self, src: path::Path<'_>, dst: path::Path<'_>) -> Result<()> {
        let request = SymlinkRequest {
            cwd: path::PathBuf::empty(src.kind()),
            src: src.into(),
            dst: dst.into(),
            kind: SymlinkKind::File,
        };
        match self.request(RequestKind::Symlink(request)).await? {
            ResponseKind::Symlink => Ok(()),
            response => Err(unexpected(response).into()),
        }
    }

    pub async fn update_metadata(
        &self,
        paths: &[path::PathBuf],
        patch: MetadataPatch,
    ) -> Result<()> {
        let request = UpdateMetadataRequest {
            paths: paths.iter().map(|path| path.to_path().into()).collect(),
            patch,
        };
        match self.request(RequestKind::UpdateMetadata(request)).await? {
            ResponseKind::UpdateMetadata => Ok(()),
            response => Err(unexpected(response).into()),
        }
    }

    pub async fn canonicalize(&self, path: path::Path<'_>) -> Result<path::PathBuf> {
        let request = CanonicalizeRequest { path: path.into() };
        match self.request(RequestKind::Canonicalize(request)).await? {
            ResponseKind::Canonicalize(result) => Ok(result),
            response => Err(unexpected(response).into()),
        }
    }

    pub async fn read_link(&self, path: path::Path<'_>) -> Result<path::PathBuf> {
        let request = ReadLinkRequest { path: path.into() };
        match self.request(RequestKind::ReadLink(request)).await? {
            ResponseKind::ReadLink(result) => Ok(result),
            response => Err(unexpected(response).into()),
        }
    }

    pub async fn read_junction(&self, path: path::Path<'_>) -> Result<path::PathBuf> {
        let request = ReadJunctionRequest { path: path.into() };
        match self.request(RequestKind::ReadJunction(request)).await? {
            ResponseKind::ReadJunction(result) => Ok(result),
            response => Err(unexpected(response).into()),
        }
    }

    pub async fn set_junction(
        &self,
        path: path::Path<'_>,
        target: Option<path::Path<'_>>,
    ) -> Result<()> {
        let request = SetJunctionRequest {
            path: path.into(),
            target: target.map(Into::into),
        };
        match self.request(RequestKind::SetJunction(request)).await? {
            ResponseKind::SetJunction => Ok(()),
            response => Err(unexpected(response).into()),
        }
    }

    pub async fn create_junction(
        &self,
        path: path::Path<'_>,
        target: path::Path<'_>,
    ) -> Result<()> {
        let request = CreateJunctionRequest {
            path: path.into(),
            target: target.into(),
        };
        match self.request(RequestKind::CreateJunction(request)).await? {
            ResponseKind::CreateJunction => Ok(()),
            response => Err(unexpected(response).into()),
        }
    }

    pub async fn glob(
        &self,
        patterns: crate::glob::Patterns,
        root: path::Path<'_>,
        options: GlobOptions,
    ) -> Result<Vec<path::PathBuf>> {
        // Paged, so that no response grows with the number of matches
        let mut stream = self.glob_stream(patterns, root, options, true).await?;
        let mut paths = Vec::new();
        while let Some(path) = stream.next().await? {
            paths.push(path);
        }
        Ok(paths)
    }

    pub(crate) async fn glob_stream(
        &self,
        patterns: crate::glob::Patterns,
        root: path::Path<'_>,
        options: GlobOptions,
        eager: bool,
    ) -> Result<GlobStream> {
        let request = GlobRequest {
            patterns,
            root: root.into(),
            options,
            eager,
        };
        match self.request(RequestKind::GlobOpen(request)).await? {
            ResponseKind::GlobOpen { glob, page } => Ok(GlobStream {
                client: self.clone(),
                handle: glob,
                found: page.paths.into(),
            }),
            response => Err(unexpected(response).into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    use super::{Client, ClientChildState};
    use crate::{
        error::{Error, ErrorKind},
        protocol::{RequestKind, ResponseKind},
        server::Server,
    };

    #[test]
    fn rpc_errors_have_portable_io_kinds() {
        let cases = [
            (
                dolang_rpc::Error::Serialize("x".into()),
                ErrorKind::InvalidData,
            ),
            (
                dolang_rpc::Error::Deserialize("x".into()),
                ErrorKind::InvalidData,
            ),
            (
                dolang_rpc::Error::Protocol("x".into()),
                ErrorKind::InvalidData,
            ),
            (
                dolang_rpc::Error::Auth("x".into()),
                ErrorKind::PermissionDenied,
            ),
            (
                dolang_rpc::Error::ConnectionClosed,
                ErrorKind::ConnectionReset,
            ),
            (dolang_rpc::Error::Cancelled, ErrorKind::Interrupted),
            (
                dolang_rpc::Error::UnsupportedCapability,
                ErrorKind::Unsupported,
            ),
        ];
        for (error, expected) in cases {
            assert_eq!(Error::from(error).kind(), expected);
        }

        let io_error = io::Error::new(io::ErrorKind::WouldBlock, "wait");
        assert_eq!(
            Error::from(dolang_rpc::Error::Io(io_error)).kind(),
            ErrorKind::WouldBlock
        );
    }

    #[cfg(unix)]
    fn successful_command(client: &Client) -> super::Command<'_> {
        let mut command = client.command(crate::path::Path::unix("sh").unwrap());
        command.arg("-c").arg("exit 0");
        command
    }

    #[cfg(windows)]
    fn successful_command(client: &Client) -> super::Command<'_> {
        let mut command = client.command(crate::path::Path::windows("cmd").unwrap());
        command.arg("/C").arg("exit 0");
        command
    }

    #[tokio::test]
    async fn child_wait_caches_wire_error() {
        let (client_stream, server_stream) = crate::tests::duplex(1024 * 1024);
        let server =
            tokio::spawn(async move { Server::new(server_stream).await.unwrap().serve().await });
        let client = Client::new(client_stream).await.unwrap();
        let mut child = successful_command(&client).spawn().await.unwrap();
        let ClientChildState::Live(opaque) = &child.state else {
            panic!("new child is not live");
        };
        let response = client
            .request(RequestKind::ChildClose {
                child: opaque.cite(),
            })
            .await
            .unwrap();
        let ResponseKind::ChildClose = response else {
            panic!("child close returned the wrong response");
        };

        let first = child.wait().await.unwrap_err();
        let second = child.wait().await.unwrap_err();
        assert_eq!(first.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(second.kind(), first.kind());
        assert_eq!(second.to_string(), first.to_string());

        client.stop().await.unwrap();
        server.await.unwrap().unwrap();
    }
}
