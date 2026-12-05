//! The direct backend in a web browser.
//!
//! Files live in the origin private file system (OPFS), which the browser
//! gives each origin and which persists across reloads. `/` is its root, and
//! a path resolves one handle per component. There are no links, so `.` and
//! `..` resolve lexically.
//!
//! An open file reads and writes through a `FileSystemSyncAccessHandle`,
//! which works only in a dedicated worker and is synchronous, so every
//! operation on an open file completes at once. A file takes one such handle
//! at a time, so every open of a path shares one, closed with the last.
//!
//! Directory listing, creation and removal, globbing, metadata, copying, and
//! renaming are supported too. `move()` renames only files, so a directory,
//! or a file where the browser lacks `move()`, is copied and then removed,
//! which isn't atomic. The home and data directories are the root, and
//! temporary files and caches go in `/tmp` and `/cache`. Filesystem metadata
//! is the origin's storage quota, the same for every path. Everything else,
//! including processes, links, xattrs, streams, ACLs, security descriptors and
//! locks, fails with [`ErrorKind::Unsupported`].

mod local;
mod opfs;

use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    io,
    marker::PhantomData,
    mem,
    pin::Pin,
    process::Stdio,
    sync::{Arc, Mutex, atomic::AtomicU64},
    task::{Context, Poll},
};

use bytes::{Bytes, BytesMut};
use dolang_winterop::security::{SecDesc, Sid};
use wasm_bindgen::JsCast as _;
use wax::{Glob, Program as _, query::DepthVariance};
use web_sys::{FileSystemReadWriteOptions, FileSystemSyncAccessHandle};

use self::opfs::{Entry, SyncHandle, js_error};
use super::{Direct, OpenOptions};
use crate::{
    Vfs,
    directory::{self, DirEntry, DirEntryFamily},
    error::{Error, ErrorKind, Result},
    extension::ExtensionSet,
    file::{self, AccessFlags, FileId, FileLockRequest, StreamEntry, XattrEntry, XattrNamespace},
    metadata::{FileType, FsMetadata, Metadata, MetadataFamily, MetadataPatch, Resolve, Stop},
    path::{self, WellKnownPath},
    process::{
        self, PipeRecv, PipeSend, ProcessControl, ProcessExit, ProcessInfo, ProcessStatus, Signal,
        SpawnIn, SpawnOut, TerminationPolicy,
    },
    security::{Acl, AclKind, PrincipalId, PrincipalIdKind, SecurityInfo, SidName},
    session::Query,
    target::TargetInfo,
};

/// The most one cursor operation reads or writes, which bounds its buffer.
const MAX_IO: usize = 2 * 1024 * 1024;

/// The error every operation the browser backend lacks returns.
fn unsupported<T>() -> Result<T> {
    Err(Error::new(
        ErrorKind::Unsupported,
        "operation is not supported in a web browser",
    ))
}

/// Reads at `offset` into `buf`, returning how many bytes arrived.
fn read(access: &FileSystemSyncAccessHandle, buf: &mut [u8], offset: u64) -> Result<usize> {
    let options = FileSystemReadWriteOptions::new();
    options.set_at(offset as f64);
    let read = access
        .read_with_u8_array_and_options(buf, &options)
        .map_err(js_error)?;
    Ok(read as usize)
}

/// Writes `data` at `offset`, returning how many bytes were written.
fn write(access: &FileSystemSyncAccessHandle, data: &[u8], offset: u64) -> Result<usize> {
    let options = FileSystemReadWriteOptions::new();
    options.set_at(offset as f64);
    let written = access
        .write_with_u8_array_and_options(data, &options)
        .map_err(js_error)?;
    Ok(written as usize)
}

/// The file's length.
fn size(access: &FileSystemSyncAccessHandle) -> Result<u64> {
    Ok(access.get_size().map_err(js_error)? as u64)
}

/// Fills `buf`'s spare capacity, up to `len` bytes, from `offset`.
fn read_spare(
    access: &FileSystemSyncAccessHandle,
    buf: &mut BytesMut,
    len: usize,
    offset: u64,
) -> Result<usize> {
    let start = buf.len();
    // Zeroed first: the bytes cross into JavaScript as an initialized slice.
    buf.resize(start + len, 0);
    let result = read(access, &mut buf[start..], offset);
    buf.truncate(start + *result.as_ref().unwrap_or(&0));
    result
}

/// Opens the sync access handle of the file the names lead to, or shares the
/// one the run has open.
async fn file_handle(names: &[String], create: bool) -> Result<Arc<SyncHandle>> {
    let key = opfs::key(names);
    match opfs::open_handle(&key) {
        Some(handle) => Ok(handle),
        None => opfs::sync_handle(key, opfs::file(names, create).await?).await,
    }
}

/// Copies a file's contents into a new or truncated file, through the handles
/// the run shares, so a file it has open copies too.
async fn copy_file(from: &[String], to: &[String]) -> Result<()> {
    if let Entry::Dir(_) = opfs::entry(from).await? {
        return Err(Error::new(
            ErrorKind::IsADirectory,
            "directory operations require all: true",
        ));
    }
    match opfs::entry(to).await {
        Ok(Entry::Dir(_)) => {
            return Err(Error::new(ErrorKind::IsADirectory, "is a directory"));
        }
        Ok(Entry::File(_)) if from == to => {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "source and destination are the same file",
            ));
        }
        Ok(Entry::File(_)) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let source = file_handle(from, false).await?;
    let destination = file_handle(to, true).await?;
    destination
        .access
        .truncate_with_f64(0.0)
        .map_err(js_error)?;
    let mut buf = vec![0; MAX_IO];
    let mut offset = 0;
    loop {
        let len = read(&source.access, &mut buf, offset)?;
        if len == 0 {
            break;
        }
        let mut chunk = &buf[..len];
        while !chunk.is_empty() {
            let written = write(&destination.access, chunk, offset)?;
            if written == 0 {
                return Err(Error::new(ErrorKind::WriteZero, "failed to write the copy"));
            }
            chunk = &chunk[written..];
            offset += written as u64;
        }
    }
    destination.access.flush().map_err(js_error)
}

/// Copies the entries a walk of `from` listed into the directory `to`, which
/// exists.
async fn copy_tree(
    from: &[String],
    to: &[String],
    entries: Vec<(std::path::PathBuf, FileType)>,
) -> Result<()> {
    let join = |names: &[String], relative: &std::path::Path| {
        let mut names = names.to_vec();
        names.extend(
            relative
                .components()
                .map(|part| part.as_os_str().to_string_lossy().into_owned()),
        );
        names
    };
    for (relative, file_type) in entries {
        if relative.as_os_str().is_empty() {
            continue;
        }
        let target = join(to, &relative);
        let at = |names: &[String]| path::PathBuf::from_unix(opfs::key(names));
        if file_type == FileType::Dir {
            // A merge enters a directory, but never replaces a file with one
            if let Ok(Entry::File(_)) = opfs::entry(&target).await {
                return Err(
                    Error::new(ErrorKind::NotADirectory, "not a directory").with_path(at(&target))
                );
            }
            opfs::dir(&target, true)
                .await
                .map_err(|error| error.with_path(at(&target)))?;
        } else {
            let source = join(from, &relative);
            copy_file(&source, &target)
                .await
                .map_err(|error| error.with_paths(at(&source), at(&target)))?;
        }
    }
    Ok(())
}

/// Renames a directory by copying it and then removing it, since `move()`
/// works only on files. What a failed copy made is removed again.
async fn rename_dir(from: &[String], to: &[String], replace: bool) -> Result<()> {
    if from == to {
        return Ok(());
    }
    if to.starts_with(from) {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "cannot move a directory into itself",
        ));
    }
    if opfs::open_within(&opfs::key(from)) {
        return Err(Error::new(
            ErrorKind::ResourceBusy,
            "a file in the directory is open",
        ));
    }
    let existed = match opfs::entry(to).await {
        Ok(Entry::File(_)) => {
            return Err(Error::new(ErrorKind::NotADirectory, "not a directory"));
        }
        Ok(Entry::Dir(_)) if !replace => {
            return Err(Error::new(ErrorKind::AlreadyExists, "file exists"));
        }
        Ok(Entry::Dir(dir)) => {
            if !opfs::list(&dir).await?.is_empty() {
                return Err(Error::new(
                    ErrorKind::DirectoryNotEmpty,
                    "directory not empty",
                ));
            }
            true
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {
            let (parent, _) = opfs::split(to)?;
            opfs::dir(parent, false).await?;
            opfs::dir(to, true).await?;
            false
        }
        Err(error) => return Err(error),
    };
    let copied = match opfs::walk(from, None, false).await {
        Ok(entries) => copy_tree(from, to, entries).await,
        Err(error) => Err(error),
    };
    if let Err(error) = copied {
        // Best effort: the copy's error is the one to report.
        let _ = opfs::remove(to, true).await;
        if existed {
            let _ = opfs::dir(to, true).await;
        }
        return Err(error);
    }
    opfs::remove(from, true).await.map_err(|error| {
        Error::new(
            error.kind(),
            format!("copied to the destination, but could not remove the source: {error}"),
        )
    })
}

/// Builds metadata for an entry, from a modification time in milliseconds
/// since the epoch. The browser has no ownership, modes, links or devices, so
/// the metadata has no platform part.
fn metadata(file_type: FileType, len: u64, modified_ms: f64) -> Metadata {
    let secs = (modified_ms / 1000.0).floor();
    let nsecs = ((modified_ms - secs * 1000.0) * 1_000_000.0) as i64;
    let secs = secs as i64;
    Metadata {
        len,
        file_type,
        atime: secs,
        atime_nsec: nsecs,
        mtime: secs,
        mtime_nsec: nsecs,
        ctime: secs,
        ctime_nsec: nsecs,
        is_mount: false,
        family: MetadataFamily::Web,
    }
}

/// A file's metadata, from its open handle when it has one: a file whose
/// handle is open can't always be read as a `File` for its timestamp.
async fn file_metadata(key: &str, file: &web_sys::FileSystemFileHandle) -> Result<Metadata> {
    let open = opfs::open_handle(key);
    let blob = opfs::wait(file.get_file()).await;
    let (len, modified) = match (open, blob) {
        (Some(handle), blob) => {
            let modified = blob
                .ok()
                .map(|blob| blob.unchecked_into::<web_sys::File>().last_modified())
                .unwrap_or(0.0);
            (size(&handle.access)?, modified)
        }
        (None, blob) => {
            let blob: web_sys::File = blob.map_err(js_error)?.unchecked_into();
            (blob.size() as u64, blob.last_modified())
        }
    };
    Ok(metadata(FileType::File, len, modified))
}

/// A file opened in the browser. Clones share the handle and position.
#[derive(Debug, Clone)]
pub(crate) struct File {
    shared: Arc<Shared>,
}

#[derive(Debug)]
struct Shared {
    /// The path's handle, until the file is closed.
    handle: Mutex<Option<Arc<SyncHandle>>>,
    key: String,
    pos: AtomicU64,
    read: bool,
    write: bool,
    append: bool,
}

/// A process builder. Spawning always fails, but building one is infallible.
pub(crate) struct Command<'a>(PhantomData<&'a Direct>);

/// A spawned process.
pub(crate) enum Child {}

/// A directory enumeration, listed when it was opened.
#[derive(Debug)]
pub(crate) struct ReadDir(VecDeque<DirEntry>);

/// A held file lock.
pub(crate) enum FileLock {}

/// A handle to a process.
pub(crate) enum Process {}

/// A process-table enumeration.
pub(crate) enum Processes {}

/// A cursor read, finished when it started.
pub(crate) struct ReadOp(Option<io::Result<Body>>);

/// Bytes a cursor read produced, delivered from `buf[pos..]`.
pub(crate) struct Body {
    buf: BytesMut,
    pos: usize,
}

/// A cursor write, which collects its bytes and writes them when finished.
pub(crate) struct WriteOp {
    handle: Arc<SyncHandle>,
    offset: u64,
    append: bool,
    scratch: BytesMut,
}

/// A cursor size query, finished when it started.
pub(crate) struct SizeOp(Option<io::Result<u64>>);

impl Direct {
    /// Creates a direct VFS describing the browser.
    ///
    /// The browser has no process, so the PID is 0, the working directory
    /// is the root, and the environment and executable path are empty.
    pub fn new() -> Result<Self> {
        Ok(Self {
            initial: Arc::new(Query {
                session: uuid::Uuid::new_v4(),
                pid: 0,
                env: HashMap::new(),
                cwd: path::PathBuf::from_unix("/"),
                current_exe: path::PathBuf::from_unix(""),
                target: TargetInfo::current(),
                security: SecurityInfo::current()?,
                extensions: ExtensionSet::default(),
            }),
        })
    }

    pub(crate) fn env(&self) -> Box<dyn Iterator<Item = (String, String)> + '_> {
        Box::new(
            self.initial
                .env
                .iter()
                .map(|(name, value)| (name.clone(), value.clone())),
        )
    }

    pub(crate) fn command(&self, _program: path::Path<'_>) -> Command<'_> {
        Command(PhantomData)
    }
}

impl OpenOptions {
    pub(crate) async fn open(&self, path: path::Path<'_>) -> Result<File> {
        self.validate()?;
        let names = opfs::names(path);
        let key = opfs::key(&names);
        if self.create_new {
            let exists = match opfs::entry(&names).await {
                Ok(_) => true,
                Err(error) if error.kind() == ErrorKind::NotFound => false,
                Err(error) => return Err(error),
            };
            if exists {
                return Err(Error::new(ErrorKind::AlreadyExists, "file exists"));
            }
        }
        let handle = file_handle(&names, self.create || self.create_new).await?;
        if self.truncate {
            handle.access.truncate_with_f64(0.0).map_err(js_error)?;
        }
        let caps = self.caps();
        Ok(File {
            shared: Arc::new(Shared {
                handle: Mutex::new(Some(handle)),
                key,
                pos: AtomicU64::new(0),
                read: caps.read,
                write: caps.write,
                append: caps.append,
            }),
        })
    }
}

impl Body {
    pub(crate) fn into_scratch(self) -> BytesMut {
        self.buf
    }

    /// Copies the next bytes into `buf`, returning how many. Zero means the
    /// body is exhausted.
    pub(crate) fn read_uninit(&mut self, buf: &mut [mem::MaybeUninit<u8>]) -> usize {
        let take = (self.buf.len() - self.pos).min(buf.len());
        buf[..take].write_copy_of_slice(&self.buf[self.pos..self.pos + take]);
        self.pos += take;
        take
    }
}

impl Child {
    pub(crate) async fn terminate(self) -> Result<Option<ProcessStatus>> {
        match self {}
    }

    pub(crate) async fn wait(&mut self) -> Result<ProcessStatus> {
        match *self {}
    }
}

impl<'a> Command<'a> {
    pub(crate) fn arg(&mut self, _arg: &str) -> &mut Self {
        self
    }

    pub(crate) fn current_dir(&mut self, _dir: path::Path<'_>) -> &mut Self {
        self
    }

    pub(crate) fn env(&mut self, _key: &str, _val: &str) -> &mut Self {
        self
    }

    pub(crate) fn env_remove(&mut self, _key: &str) -> &mut Self {
        self
    }

    pub(crate) fn process_control(&mut self, _control: ProcessControl) -> &mut Self {
        self
    }

    pub(crate) async fn spawn(self) -> Result<Child> {
        unsupported()
    }

    pub(crate) fn stderr(&mut self, _stdio: SpawnOut) -> Result<&mut Self> {
        Ok(self)
    }

    pub(crate) fn stderr_inherit(&mut self) -> Result<&mut Self> {
        Ok(self)
    }

    pub(crate) fn stderr_inherit_stdout(&mut self) -> Result<&mut Self> {
        Ok(self)
    }

    pub(crate) fn stderr_native(&mut self, _stdio: Stdio) {}

    pub(crate) fn stderr_null(&mut self) -> &mut Self {
        self
    }

    pub(crate) fn stderr_to_stdout(&mut self) -> Result<&mut Self> {
        Ok(self)
    }

    pub(crate) fn stdin(&mut self, _stdio: SpawnIn) -> Result<&mut Self> {
        Ok(self)
    }

    pub(crate) fn stdin_inherit(&mut self) -> Result<&mut Self> {
        Ok(self)
    }

    pub(crate) fn stdin_native(&mut self, _stdio: Stdio) {}

    pub(crate) fn stdin_null(&mut self) -> &mut Self {
        self
    }

    pub(crate) fn stdout(&mut self, _stdio: SpawnOut) -> Result<&mut Self> {
        Ok(self)
    }

    pub(crate) fn stdout_inherit(&mut self) -> Result<&mut Self> {
        Ok(self)
    }

    pub(crate) fn stdout_inherit_stderr(&mut self) -> Result<&mut Self> {
        Ok(self)
    }

    pub(crate) fn stdout_native(&mut self, _stdio: Stdio) {}

    pub(crate) fn stdout_null(&mut self) -> &mut Self {
        self
    }

    pub(crate) fn termination_policy(&mut self, _policy: TerminationPolicy) -> &mut Self {
        self
    }
}

impl File {
    /// The handle, unless the file is closed.
    fn handle(&self) -> Result<Arc<SyncHandle>> {
        self.shared
            .handle
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| Error::new(ErrorKind::Closed, "file is closed"))
    }

    /// The handle, if the file is open for reading.
    fn reader(&self) -> Result<Arc<SyncHandle>> {
        if !self.shared.read {
            return Err(Error::new(
                ErrorKind::PermissionDenied,
                "file is not open for reading",
            ));
        }
        self.handle()
    }

    /// The handle, if the file is open for writing.
    fn writer(&self) -> Result<Arc<SyncHandle>> {
        if !self.shared.write && !self.shared.append {
            return Err(Error::new(
                ErrorKind::PermissionDenied,
                "file is not open for writing",
            ));
        }
        self.handle()
    }

    pub(crate) async fn acl(&self, _kind: AclKind, _default: bool) -> Result<Option<Acl>> {
        unsupported()
    }

    /// Appends `data`, returning the byte count and the position just past
    /// what was written.
    pub fn append(&self, data: Bytes) -> std::future::Ready<Result<(usize, u64)>> {
        std::future::ready(self.writer().and_then(|handle| {
            let end = size(&handle.access)?;
            let written = write(&handle.access, &data, end)?;
            Ok((written, end + written as u64))
        }))
    }

    /// Closes the file for every clone. Closing it again does nothing. The
    /// handle closes once no other open of the path holds it.
    pub(crate) async fn close(self) -> Result<()> {
        self.shared.handle.lock().unwrap().take();
        Ok(())
    }

    /// The origin's quota, which every file shares
    pub(crate) async fn fs_metadata(&self) -> Result<FsMetadata> {
        opfs::estimate().await
    }

    pub(crate) async fn id(&self) -> Option<FileId> {
        None
    }

    pub(crate) async fn lock(&self, _request: FileLockRequest) -> Result<Option<file::FileLock>> {
        unsupported()
    }

    pub(crate) async fn metadata(&self) -> Result<Metadata> {
        let handle = self.handle()?;
        file_metadata(&self.shared.key, &handle.file).await
    }

    /// The cursor position, shared by every clone.
    pub(crate) fn position(&self) -> &AtomicU64 {
        &self.shared.pos
    }

    pub(crate) fn read_at(
        &self,
        buf: &mut BytesMut,
        offset: u64,
    ) -> std::future::Ready<Result<usize>> {
        let len = buf.capacity() - buf.len();
        std::future::ready(
            self.reader()
                .and_then(|handle| read_spare(&handle.access, buf, len, offset)),
        )
    }

    pub(crate) fn read_at_into(
        &self,
        buf: &mut [std::mem::MaybeUninit<u8>],
        offset: u64,
    ) -> std::future::Ready<Result<usize>> {
        std::future::ready(self.reader().and_then(|handle| {
            let mut owned = vec![0; buf.len().min(MAX_IO)];
            let read = read(&handle.access, &mut owned, offset)?;
            buf[..read].write_copy_of_slice(&owned[..read]);
            Ok(read)
        }))
    }

    pub(crate) async fn read_junction(&self) -> Result<path::PathBuf> {
        unsupported()
    }

    pub(crate) async fn remove_xattr(&self, _name: &str, _namespace: Option<&str>) -> Result<()> {
        unsupported()
    }

    pub(crate) async fn sec_desc(
        &self,
        _mask: dolang_winterop::security::SecInfo,
    ) -> Result<SecDesc> {
        unsupported()
    }

    pub(crate) async fn set_acl(
        &self,
        _kind: AclKind,
        _acl: Option<&Acl>,
        _default: bool,
    ) -> Result<()> {
        unsupported()
    }

    pub(crate) async fn set_junction(&self, _target: Option<path::Path<'_>>) -> Result<()> {
        unsupported()
    }

    pub(crate) async fn set_size(&self, size: u64) -> Result<()> {
        let handle = self.writer()?;
        handle
            .access
            .truncate_with_f64(size as f64)
            .map_err(js_error)
    }

    pub(crate) async fn set_xattr(
        &self,
        _name: &str,
        _namespace: Option<&str>,
        _value: &[u8],
    ) -> Result<()> {
        unsupported()
    }

    /// Starts a cursor read of up to `len` bytes at `offset`, which finishes
    /// at once.
    pub(crate) fn start_read(
        &self,
        offset: u64,
        len: usize,
        scratch: &mut BytesMut,
    ) -> Result<ReadOp> {
        let handle = self.reader()?;
        let mut buf = mem::take(scratch);
        buf.clear();
        let result = read_spare(&handle.access, &mut buf, len.min(MAX_IO), offset);
        Ok(ReadOp(Some(
            result.map(|_| Body { buf, pos: 0 }).map_err(Into::into),
        )))
    }

    pub(crate) fn start_size(&self) -> Result<SizeOp> {
        let handle = self.handle()?;
        Ok(SizeOp(Some(size(&handle.access).map_err(Into::into))))
    }

    pub(crate) fn start_write(
        &self,
        offset: u64,
        len: usize,
        scratch: &mut BytesMut,
    ) -> Result<(WriteOp, usize)> {
        let handle = self.writer()?;
        let target = len.min(MAX_IO);
        let mut scratch = mem::take(scratch);
        scratch.clear();
        scratch.reserve(target);
        let op = WriteOp {
            handle,
            offset,
            append: self.shared.append,
            scratch,
        };
        Ok((op, target))
    }

    pub(crate) async fn streams(&self) -> Result<Vec<StreamEntry>> {
        unsupported()
    }

    pub(crate) async fn sync(&self, _data: bool) -> Result<()> {
        let handle = self.handle()?;
        handle.access.flush().map_err(js_error)
    }

    pub(crate) async fn try_into_std(
        self,
        _offset: u64,
    ) -> std::result::Result<std::fs::File, Self> {
        Err(self)
    }

    pub(crate) async fn update_sec_desc(&self, _sec_desc: &SecDesc) -> Result<()> {
        unsupported()
    }

    pub(crate) fn write_at(&self, data: Bytes, offset: u64) -> std::future::Ready<Result<usize>> {
        self.write_at_from(&data, offset)
    }

    pub(crate) fn write_at_from(
        &self,
        data: &[u8],
        offset: u64,
    ) -> std::future::Ready<Result<usize>> {
        if self.shared.append {
            return std::future::ready(Err(Error::new(
                ErrorKind::InvalidInput,
                "cannot write at an offset on a file opened for append",
            )));
        }
        std::future::ready(
            self.writer()
                .and_then(|handle| write(&handle.access, data, offset)),
        )
    }

    pub(crate) async fn xattr(&self, _name: &str, _namespace: Option<&str>) -> Result<Vec<u8>> {
        unsupported()
    }

    pub(crate) async fn xattrs(&self, _namespace: XattrNamespace<'_>) -> Result<Vec<XattrEntry>> {
        unsupported()
    }
}

impl FileLock {
    pub(crate) async fn release(&mut self) -> Result<()> {
        match *self {}
    }
}

impl Process {
    pub(crate) async fn close(self) -> Result<()> {
        match self {}
    }

    pub(crate) async fn info(&self) -> Result<ProcessInfo> {
        match *self {}
    }

    pub(crate) async fn kill(&self) -> Result<()> {
        match *self {}
    }

    pub(crate) async fn signal(&self, _signal: Signal) -> Result<()> {
        match *self {}
    }

    pub(crate) async fn terminate(&self) -> Result<()> {
        match *self {}
    }

    pub(crate) async fn wait(&self) -> Result<ProcessExit> {
        match *self {}
    }
}

impl Processes {
    pub(crate) async fn next_entry(&mut self) -> Result<Option<ProcessInfo>> {
        match *self {}
    }
}

impl ReadDir {
    pub(crate) async fn next_entry(&mut self) -> Result<Option<DirEntry>> {
        Ok(self.0.pop_front())
    }
}

impl WriteOp {
    pub(crate) fn into_scratch(self) -> BytesMut {
        self.scratch
    }
}

impl Direct {
    /// Succeeds when the path exists: everything in the file system is
    /// readable and writable.
    pub(crate) async fn access(&self, path: path::Path<'_>, _mode: AccessFlags) -> Result<()> {
        opfs::entry(&opfs::names(path)).await.map(|_| ())
    }

    pub(crate) async fn account_name(&self, _name: &str) -> Result<SidName> {
        unsupported()
    }

    pub(crate) async fn acl(
        &self,
        _path: path::Path<'_>,
        _kind: AclKind,
        _default: bool,
        _resolve: Resolve,
    ) -> Result<Option<Acl>> {
        unsupported()
    }

    pub(crate) async fn canonicalize(&self, path: path::Path<'_>) -> Result<path::PathBuf> {
        let names = opfs::names(path);
        opfs::entry(&names).await?;
        Ok(path::PathBuf::from_unix(opfs::key(&names)))
    }

    pub(crate) async fn clear_cache(&self) -> Result<()> {
        unsupported()
    }

    /// Copies a file, or with `all` a directory and everything below it. With
    /// `merge`, a directory that exists is copied into. OPFS has no links or
    /// mounts, so `stop` and `follow` have nothing to act on.
    pub(crate) async fn copy(
        &self,
        from: path::Path<'_>,
        to: path::Path<'_>,
        all: bool,
        _stop: Option<Stop>,
        _follow: bool,
        merge: bool,
    ) -> Result<()> {
        let from_names = opfs::names(from);
        let to_names = opfs::names(to);
        if let Entry::File(_) = opfs::entry(&from_names).await? {
            return copy_file(&from_names, &to_names).await;
        }
        if !all {
            return Err(Error::new(
                ErrorKind::IsADirectory,
                "directory operations require all: true",
            ));
        }
        // Listed before the destination exists, so a copy into the source
        // copies what was there.
        let entries = opfs::walk(&from_names, None, false).await?;
        match opfs::entry(&to_names).await {
            Ok(Entry::Dir(_)) if merge && from_names == to_names => {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "source and destination are the same directory",
                ));
            }
            Ok(Entry::Dir(_)) if merge => {}
            Ok(Entry::File(_)) if merge => {
                return Err(Error::new(ErrorKind::NotADirectory, "not a directory"));
            }
            _ => self.create_dir(to, false).await?,
        }
        copy_tree(&from_names, &to_names, entries).await
    }

    pub(crate) async fn create_dir(&self, path: path::Path<'_>, all: bool) -> Result<()> {
        let names = opfs::names(path);
        if !all {
            match opfs::entry(&names).await {
                Ok(_) => return Err(Error::new(ErrorKind::AlreadyExists, "file exists")),
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            let (parent, _) = opfs::split(&names)?;
            opfs::dir(parent, false).await?;
        }
        opfs::dir(&names, true).await.map(|_| ())
    }

    pub(crate) async fn create_junction(
        &self,
        _path: path::Path<'_>,
        _target: path::Path<'_>,
    ) -> Result<()> {
        unsupported()
    }

    pub(crate) async fn describe_process(&self, _pid: u32) -> Result<process::ProcessInfo> {
        unsupported()
    }

    /// The origin's quota, which every path shares, once `path` is found
    pub(crate) async fn fs_metadata(
        &self,
        path: path::Path<'_>,
        _resolve: Resolve,
    ) -> Result<FsMetadata> {
        opfs::entry(&opfs::names(path)).await?;
        opfs::estimate().await
    }

    /// As on native, but the walk can't prune directories that fail to
    /// match, so it lists everything under the pattern's literal prefix, down
    /// to the deepest match the pattern allows. There are no links or
    /// mounts, so `stop` and `follow` have nothing to act on.
    pub(crate) async fn glob(
        &self,
        pattern: impl Into<String>,
        root: path::Path<'_>,
        _stop: Option<Stop>,
        _follow: bool,
        max_depth: Option<usize>,
        ignore: bool,
    ) -> Result<Vec<path::PathBuf>> {
        let pattern = pattern.into();
        let (prefix, glob) = Glob::new(&pattern)
            .map_err(|_| Error::new(ErrorKind::InvalidInput, "invalid glob pattern"))?
            .partition();
        let prefix_str = prefix
            .to_str()
            .ok_or_else(|| Error::new(ErrorKind::InvalidData, "path is not valid UTF-8"))?;
        let names = opfs::names(root.join(prefix_str).to_path());

        let mut paths = Vec::new();
        match glob {
            // A pattern with no wildcards matches if its path exists
            None => match opfs::entry(&names).await {
                Ok(_) => paths.push(prefix),
                Err(error) if ignore || error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            },
            Some(glob) => {
                let (pattern_depth, matches_root) = match glob.depth() {
                    DepthVariance::Invariant(depth) => (Some(depth), depth == 0),
                    DepthVariance::Variant(range) => (
                        range.upper().bounded().map(usize::from),
                        range.lower().bounded().is_none(),
                    ),
                };
                let depth = [
                    max_depth.map(|depth| depth.saturating_sub(prefix.components().count())),
                    pattern_depth,
                ]
                .into_iter()
                .flatten()
                .min();
                // A walk root that isn't there, or isn't a directory, holds
                // nothing to match. With `ignore`, a walk that can't start
                // matches nothing either
                let walked = match opfs::walk(&names, depth, ignore).await {
                    Err(error)
                        if ignore
                            || matches!(
                                error.kind(),
                                ErrorKind::NotFound | ErrorKind::NotADirectory
                            ) =>
                    {
                        Vec::new()
                    }
                    walked => walked?,
                };
                paths.extend(
                    walked
                        .into_iter()
                        // wax's walk reports its root only for a pattern
                        // that can match at depth zero, such as `**`, even
                        // though `*` matches the empty path too
                        .filter(|(relative, _)| {
                            (matches_root || !relative.as_os_str().is_empty())
                                && glob.is_match(relative.as_path())
                        })
                        .map(|(relative, _)| {
                            // `join("")` would append a trailing separator
                            if relative.as_os_str().is_empty() {
                                prefix.clone()
                            } else {
                                prefix.join(relative)
                            }
                        }),
                );
            }
        }

        paths.sort();
        paths.into_iter().map(path::PathBuf::from_native).collect()
    }

    pub(crate) async fn group_id(&self, _name: &str) -> Result<u32> {
        unsupported()
    }

    pub(crate) async fn group_name(&self, _gid: u32) -> Result<String> {
        unsupported()
    }

    pub(crate) async fn hard_link(&self, _src: path::Path<'_>, _dst: path::Path<'_>) -> Result<()> {
        unsupported()
    }

    /// There are no links, so resolving changes nothing.
    pub(crate) async fn metadata(
        &self,
        path: path::Path<'_>,
        _resolve: Resolve,
    ) -> Result<Metadata> {
        let names = opfs::names(path);
        match opfs::entry(&names).await? {
            Entry::Dir(_) => Ok(metadata(FileType::Dir, 0, 0.0)),
            Entry::File(file) => file_metadata(&opfs::key(&names), &file).await,
        }
    }

    /// Moves a file, or with `all` a directory, as [`rename`](Self::rename)
    /// with `replace`. With `merge`, a directory moved onto a directory that
    /// exists is copied into it, then removed.
    pub(crate) async fn move_(
        &self,
        from: path::Path<'_>,
        to: path::Path<'_>,
        all: bool,
        _stop: Stop,
        merge: bool,
    ) -> Result<()> {
        let from_names = opfs::names(from);
        if let Entry::Dir(_) = opfs::entry(&from_names).await? {
            if !all {
                return Err(Error::new(
                    ErrorKind::IsADirectory,
                    "directory operations require all: true",
                ));
            }
            if merge {
                match opfs::entry(&opfs::names(to)).await {
                    Ok(_) => {
                        self.copy(from, to, true, None, false, true).await?;
                        return opfs::remove(&from_names, true).await;
                    }
                    Err(error) if error.kind() == ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            }
        }
        self.rename(from, to, true).await
    }

    pub(crate) async fn open_process(
        &self,
        _pid: u32,
        _start: Option<process::StartTime>,
    ) -> Result<process::Process> {
        unsupported()
    }

    pub(crate) async fn pipe(&self, _buf_size: Option<usize>) -> Result<(PipeSend, PipeRecv)> {
        unsupported()
    }

    pub(crate) async fn processes(&self) -> Result<process::Processes> {
        unsupported()
    }

    pub(crate) async fn read_dir(&self, path: path::Path<'_>) -> Result<directory::ReadDir> {
        let dir = opfs::dir(&opfs::names(path), false).await?;
        let entries = opfs::list(&dir)
            .await?
            .into_iter()
            .map(|(name, file_type)| DirEntry::new(name, file_type, DirEntryFamily::Web))
            .collect();
        Ok(directory::ReadDir::direct(ReadDir(entries)))
    }

    pub(crate) async fn read_junction(&self, _path: path::Path<'_>) -> Result<path::PathBuf> {
        unsupported()
    }

    pub(crate) async fn read_link(&self, _path: path::Path<'_>) -> Result<path::PathBuf> {
        unsupported()
    }

    /// Removes a file, or with `all` a directory and its contents. There
    /// are no mounts to stop at.
    pub(crate) async fn remove(
        &self,
        path: path::Path<'_>,
        all: bool,
        ignore: bool,
        _stop: Stop,
    ) -> Result<()> {
        let names = opfs::names(path);
        let result = async {
            if !all && let Entry::Dir(_) = opfs::entry(&names).await? {
                return Err(Error::new(
                    ErrorKind::IsADirectory,
                    "directory operations require all: true",
                ));
            }
            opfs::remove(&names, all).await
        }
        .await;
        match result {
            Err(error) if ignore && error.kind() == ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }

    /// Removes a directory, which must be empty unless `all`.
    pub(crate) async fn remove_dir(
        &self,
        path: path::Path<'_>,
        all: bool,
        ignore: bool,
    ) -> Result<()> {
        let names = opfs::names(path);
        let result = async {
            if let Entry::File(_) = opfs::entry(&names).await? {
                return Err(Error::new(ErrorKind::NotADirectory, "not a directory"));
            }
            opfs::remove(&names, all).await
        }
        .await;
        match result {
            Err(error) if ignore && error.kind() == ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }

    pub(crate) async fn remove_xattr(
        &self,
        _path: path::Path<'_>,
        _name: &str,
        _namespace: Option<&str>,
        _resolve: Resolve,
    ) -> Result<()> {
        unsupported()
    }

    /// Renames a file or a directory. A directory is copied and then
    /// removed, so the rename isn't atomic. Neither a file that is open, nor
    /// a directory holding one, can be renamed, since the file's handle
    /// locks it.
    pub(crate) async fn rename(
        &self,
        from: path::Path<'_>,
        to: path::Path<'_>,
        replace: bool,
    ) -> Result<()> {
        let from = opfs::names(from);
        let to = opfs::names(to);
        let file = match opfs::entry(&from).await? {
            Entry::File(file) => file,
            Entry::Dir(_) => return rename_dir(&from, &to, replace).await,
        };
        if from == to {
            return Ok(());
        }
        if opfs::open_handle(&opfs::key(&from)).is_some()
            || opfs::open_handle(&opfs::key(&to)).is_some()
        {
            return Err(Error::new(ErrorKind::ResourceBusy, "the file is open"));
        }
        match opfs::entry(&to).await {
            Ok(Entry::Dir(_)) => {
                return Err(Error::new(ErrorKind::IsADirectory, "is a directory"));
            }
            Ok(Entry::File(_)) if !replace => {
                return Err(Error::new(ErrorKind::AlreadyExists, "file exists"));
            }
            Ok(Entry::File(_)) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let (parent, name) = opfs::split(&to)?;
        let destination = opfs::dir(parent, false).await?;
        if opfs::can_move(&file) {
            return opfs::move_file(&file, &destination, name).await;
        }
        // Without `move()`, the file is copied and then removed, which isn't
        // atomic.
        copy_file(&from, &to).await?;
        opfs::remove(&from, false).await.map_err(|error| {
            Error::new(
                error.kind(),
                format!("copied to the destination, but could not remove the source: {error}"),
            )
        })
    }

    pub(crate) async fn resolve_principal_id(
        &self,
        _input: PrincipalId,
        _want: PrincipalIdKind,
    ) -> Result<PrincipalId> {
        unsupported()
    }

    pub(crate) async fn sec_desc(
        &self,
        _path: path::Path<'_>,
        _mask: dolang_winterop::security::SecInfo,
        _resolve: Resolve,
    ) -> Result<SecDesc> {
        unsupported()
    }

    pub(crate) async fn set_acl(
        &self,
        _path: path::Path<'_>,
        _kind: AclKind,
        _acl: Option<&Acl>,
        _default: bool,
        _resolve: Resolve,
    ) -> Result<()> {
        unsupported()
    }

    pub(crate) async fn set_junction(
        &self,
        _path: path::Path<'_>,
        _target: Option<path::Path<'_>>,
    ) -> Result<()> {
        unsupported()
    }

    pub(crate) async fn set_xattr(
        &self,
        _path: path::Path<'_>,
        _name: &str,
        _namespace: Option<&str>,
        _value: &[u8],
        _resolve: Resolve,
    ) -> Result<()> {
        unsupported()
    }

    pub(crate) async fn sid_name(&self, _sid: &Sid) -> Result<SidName> {
        unsupported()
    }

    pub(crate) async fn streams(
        &self,
        _path: path::Path<'_>,
        _resolve: Resolve,
    ) -> Result<Vec<StreamEntry>> {
        unsupported()
    }

    pub(crate) async fn symlink(
        &self,
        _cwd: path::Path<'_>,
        _src: path::Path<'_>,
        _dst: path::Path<'_>,
    ) -> Result<()> {
        unsupported()
    }

    pub(crate) async fn symlink_dir(
        &self,
        _src: path::Path<'_>,
        _dst: path::Path<'_>,
    ) -> Result<()> {
        unsupported()
    }

    pub(crate) async fn symlink_file(
        &self,
        _src: path::Path<'_>,
        _dst: path::Path<'_>,
    ) -> Result<()> {
        unsupported()
    }

    pub(crate) async fn unix_socket(
        &self,
        _path: path::Path<'_>,
        _key: Option<&[u8]>,
    ) -> Result<Vfs> {
        unsupported()
    }

    pub(crate) async fn listen_unix(
        &self,
        _path: path::Path<'_>,
        _key: Option<&[u8]>,
        _selinux_context: Option<&str>,
    ) -> Result<crate::Listener> {
        unsupported()
    }

    pub(crate) async fn update_metadata(
        &self,
        _paths: &[path::PathBuf],
        _patch: MetadataPatch,
    ) -> Result<()> {
        unsupported()
    }

    pub(crate) async fn update_sec_desc(
        &self,
        _path: path::Path<'_>,
        _sec_desc: &SecDesc,
        _resolve: Resolve,
    ) -> Result<()> {
        unsupported()
    }

    pub(crate) async fn user_id(&self, _name: &str) -> Result<u32> {
        unsupported()
    }

    pub(crate) async fn user_name(&self, _uid: u32) -> Result<String> {
        unsupported()
    }

    /// One user owns the storage, so the home and data directories are the
    /// root. Temporary files and caches get directories of their own, made
    /// on demand; an `app` subdirectory is only named, as natively. The
    /// environment has no say.
    pub(crate) async fn well_known_path(
        &self,
        key: WellKnownPath,
        app: Option<&str>,
        _env: &HashMap<String, Option<String>>,
    ) -> Result<Option<path::PathBuf>> {
        let (base, app) = match key {
            WellKnownPath::HomeDir => ("/", None),
            WellKnownPath::DataDir | WellKnownPath::DataLocalDir | WellKnownPath::StateDir => {
                ("/", app)
            }
            WellKnownPath::CacheDir => ("/cache", app),
            WellKnownPath::TempDir => ("/tmp", None),
        };
        if base != "/" {
            opfs::dir(&[base[1..].to_owned()], true).await?;
        }
        let base = path::PathBuf::from_unix(base);
        Ok(Some(match app {
            Some(app) => base.join(app),
            None => base,
        }))
    }

    pub(crate) async fn which(
        &self,
        _program: path::Path<'_>,
        _path: Option<&str>,
        _cwd: Option<path::Path<'_>>,
    ) -> Result<Option<path::PathBuf>> {
        unsupported()
    }

    pub(crate) async fn windows_admin(
        &self,
        _cwd: path::Path<'_>,
        _env: HashMap<String, Option<String>>,
        _elevate: bool,
    ) -> Result<Vfs> {
        unsupported()
    }

    pub(crate) async fn xattr(
        &self,
        _path: path::Path<'_>,
        _name: &str,
        _namespace: Option<&str>,
        _resolve: Resolve,
    ) -> Result<Vec<u8>> {
        unsupported()
    }

    pub(crate) async fn xattrs(
        &self,
        _path: path::Path<'_>,
        _namespace: XattrNamespace<'_>,
        _resolve: Resolve,
    ) -> Result<Vec<XattrEntry>> {
        unsupported()
    }
}

impl Future for ReadOp {
    type Output = io::Result<Body>;

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        Poll::Ready(self.0.take().expect("read polled after completion"))
    }
}

impl file::WriteOp for WriteOp {
    fn poll_send(&mut self, _cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        self.scratch.extend_from_slice(buf);
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_finish(&mut self, _cx: &mut Context<'_>) -> Poll<io::Result<(usize, u64)>> {
        let access = &self.handle.access;
        let result = (|| {
            let offset = match self.append {
                true => size(access)?,
                false => self.offset,
            };
            let written = write(access, &self.scratch, offset)?;
            Ok((written, offset + written as u64))
        })();
        Poll::Ready(result.map_err(|error: Error| error.into()))
    }
}

impl Future for SizeOp {
    type Output = io::Result<u64>;

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        Poll::Ready(self.0.take().expect("size polled after completion"))
    }
}
