//! The direct backend in a web browser.
//!
//! For now this only describes the target: it answers the initial-context
//! queries and refuses every operation with [`ErrorKind::Unsupported`]. The
//! types other than [`Command`] are never constructed, so they are
//! uninhabited; the OPFS backend gives them representations.

use std::{
    collections::HashMap,
    future::Future,
    io,
    marker::PhantomData,
    mem,
    pin::Pin,
    process::Stdio,
    sync::Arc,
    sync::atomic::AtomicU64,
    task::{Context, Poll},
};

use bytes::{Bytes, BytesMut};
use dolang_winterop::security::{SecDesc, Sid};

use super::{Direct, OpenOptions};
use crate::{
    Vfs, directory,
    error::{Error, ErrorKind, Result},
    extension::ExtensionSet,
    file::{self, AccessFlags, FileId, FileLockRequest, StreamEntry, XattrEntry, XattrNamespace},
    metadata::{FsMetadata, Metadata, MetadataPatch, Resolve, Stop},
    path::{self, WellKnownPath},
    process::{
        self, PipeRecv, PipeSend, ProcessControl, ProcessExit, ProcessInfo, ProcessStatus, Signal,
        SpawnIn, SpawnOut, TerminationPolicy,
    },
    security::{Acl, AclKind, PrincipalId, PrincipalIdKind, SecurityInfo, SidName},
    session::Query,
    target::TargetInfo,
};

/// The error every operation the browser backend lacks returns.
fn unsupported<T>() -> Result<T> {
    Err(Error::new(
        ErrorKind::Unsupported,
        "operation is not supported in a web browser",
    ))
}

/// A file opened in the browser.
#[derive(Debug, Clone)]
pub(crate) enum File {}

/// A process builder. Spawning always fails, but building one is infallible.
pub(crate) struct Command<'a>(PhantomData<&'a Direct>);

/// A spawned process.
pub(crate) enum Child {}

/// A directory enumeration.
#[derive(Debug)]
pub(crate) enum ReadDir {}

/// A held file lock.
pub(crate) enum FileLock {}

/// A handle to a process.
pub(crate) enum Process {}

/// A process-table enumeration.
pub(crate) enum Processes {}

/// A cursor read in flight.
pub(crate) enum ReadOp {}

/// Bytes a cursor read produced.
pub(crate) enum Body {}

/// A cursor write in flight.
pub(crate) enum WriteOp {}

/// A cursor size query in flight.
pub(crate) enum SizeOp {}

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
    pub(crate) async fn open(&self, _path: path::Path<'_>) -> Result<File> {
        unsupported()
    }
}
impl Body {
    pub(crate) fn into_scratch(self) -> BytesMut {
        match self {}
    }

    pub(crate) fn read_uninit(&mut self, _buf: &mut [mem::MaybeUninit<u8>]) -> usize {
        match *self {}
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
    pub(crate) async fn acl(&self, _kind: AclKind, _default: bool) -> Result<Option<Acl>> {
        match *self {}
    }

    pub fn append(&self, _data: Bytes) -> std::future::Ready<Result<(usize, u64)>> {
        match *self {}
    }

    pub(crate) async fn close(self) -> Result<()> {
        match self {}
    }

    pub(crate) async fn fs_metadata(&self) -> Result<FsMetadata> {
        match *self {}
    }

    pub(crate) async fn id(&self) -> Option<FileId> {
        match *self {}
    }

    pub(crate) async fn lock(&self, _request: FileLockRequest) -> Result<Option<file::FileLock>> {
        match *self {}
    }

    pub(crate) async fn metadata(&self) -> Result<Metadata> {
        match *self {}
    }

    pub(crate) fn position(&self) -> &AtomicU64 {
        match *self {}
    }

    pub(crate) fn read_at(
        &self,
        _buf: &mut BytesMut,
        _offset: u64,
    ) -> std::future::Ready<Result<usize>> {
        match *self {}
    }

    pub(crate) fn read_at_into(
        &self,
        _buf: &mut [std::mem::MaybeUninit<u8>],
        _offset: u64,
    ) -> std::future::Ready<Result<usize>> {
        match *self {}
    }

    pub(crate) async fn read_junction(&self) -> Result<path::PathBuf> {
        match *self {}
    }

    pub(crate) async fn remove_xattr(&self, _name: &str, _namespace: Option<&str>) -> Result<()> {
        match *self {}
    }

    pub(crate) async fn sec_desc(
        &self,
        _mask: dolang_winterop::security::SecInfo,
    ) -> Result<SecDesc> {
        match *self {}
    }

    pub(crate) async fn set_acl(
        &self,
        _kind: AclKind,
        _acl: Option<&Acl>,
        _default: bool,
    ) -> Result<()> {
        match *self {}
    }

    pub(crate) async fn set_junction(&self, _target: Option<path::Path<'_>>) -> Result<()> {
        match *self {}
    }

    pub(crate) async fn set_size(&self, _size: u64) -> Result<()> {
        match *self {}
    }

    pub(crate) async fn set_xattr(
        &self,
        _name: &str,
        _namespace: Option<&str>,
        _value: &[u8],
    ) -> Result<()> {
        match *self {}
    }

    pub(crate) fn start_read(
        &self,
        _offset: u64,
        _len: usize,
        _scratch: &mut BytesMut,
    ) -> Result<ReadOp> {
        match *self {}
    }

    pub(crate) fn start_size(&self) -> Result<SizeOp> {
        match *self {}
    }

    pub(crate) fn start_write(
        &self,
        _offset: u64,
        _len: usize,
        _scratch: &mut BytesMut,
    ) -> Result<(WriteOp, usize)> {
        match *self {}
    }

    pub(crate) async fn streams(&self) -> Result<Vec<StreamEntry>> {
        match *self {}
    }

    pub(crate) async fn sync(&self, _data: bool) -> Result<()> {
        match *self {}
    }

    pub(crate) async fn try_into_std(
        self,
        _offset: u64,
    ) -> std::result::Result<std::fs::File, Self> {
        match self {}
    }

    pub(crate) async fn update_sec_desc(&self, _sec_desc: &SecDesc) -> Result<()> {
        match *self {}
    }

    pub(crate) fn write_at(&self, _data: Bytes, _offset: u64) -> std::future::Ready<Result<usize>> {
        match *self {}
    }

    pub(crate) fn write_at_from(
        &self,
        _data: &[u8],
        _offset: u64,
    ) -> std::future::Ready<Result<usize>> {
        match *self {}
    }

    pub(crate) async fn xattr(&self, _name: &str, _namespace: Option<&str>) -> Result<Vec<u8>> {
        match *self {}
    }

    pub(crate) async fn xattrs(&self, _namespace: XattrNamespace<'_>) -> Result<Vec<XattrEntry>> {
        match *self {}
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
    pub(crate) async fn next_entry(&mut self) -> Result<Option<crate::directory::DirEntry>> {
        match *self {}
    }
}

impl WriteOp {
    pub(crate) fn into_scratch(self) -> BytesMut {
        match self {}
    }
}

impl Direct {
    pub(crate) async fn access(&self, _path: path::Path<'_>, _mode: AccessFlags) -> Result<()> {
        unsupported()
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

    pub(crate) async fn canonicalize(&self, _path: path::Path<'_>) -> Result<path::PathBuf> {
        unsupported()
    }

    pub(crate) async fn clear_cache(&self) -> Result<()> {
        unsupported()
    }

    pub(crate) async fn copy(
        &self,
        _from: path::Path<'_>,
        _to: path::Path<'_>,
        _all: bool,
        _stop: Option<Stop>,
        _follow: bool,
    ) -> Result<()> {
        unsupported()
    }

    pub(crate) async fn create_dir(&self, _path: path::Path<'_>, _all: bool) -> Result<()> {
        unsupported()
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

    pub(crate) async fn fs_metadata(
        &self,
        _path: path::Path<'_>,
        _resolve: Resolve,
    ) -> Result<FsMetadata> {
        unsupported()
    }

    pub(crate) async fn glob(
        &self,
        _pattern: impl Into<String>,
        _root: path::Path<'_>,
        _stop: Option<Stop>,
        _follow: bool,
        _max_depth: Option<usize>,
    ) -> Result<Vec<path::PathBuf>> {
        unsupported()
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

    pub(crate) async fn metadata(
        &self,
        _path: path::Path<'_>,
        _resolve: Resolve,
    ) -> Result<Metadata> {
        unsupported()
    }

    pub(crate) async fn move_(
        &self,
        _from: path::Path<'_>,
        _to: path::Path<'_>,
        _all: bool,
        _stop: Stop,
    ) -> Result<()> {
        unsupported()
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

    pub(crate) async fn read_dir(&self, _path: path::Path<'_>) -> Result<directory::ReadDir> {
        unsupported()
    }

    pub(crate) async fn read_junction(&self, _path: path::Path<'_>) -> Result<path::PathBuf> {
        unsupported()
    }

    pub(crate) async fn read_link(&self, _path: path::Path<'_>) -> Result<path::PathBuf> {
        unsupported()
    }

    pub(crate) async fn remove(
        &self,
        _path: path::Path<'_>,
        _all: bool,
        _ignore: bool,
        _stop: Stop,
    ) -> Result<()> {
        unsupported()
    }

    pub(crate) async fn remove_dir(
        &self,
        _path: path::Path<'_>,
        _all: bool,
        _ignore: bool,
    ) -> Result<()> {
        unsupported()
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

    pub(crate) async fn rename(
        &self,
        _from: path::Path<'_>,
        _to: path::Path<'_>,
        _replace: bool,
    ) -> Result<()> {
        unsupported()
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

    pub(crate) async fn well_known_path(
        &self,
        _key: WellKnownPath,
        _app: Option<&str>,
        _env: &HashMap<String, Option<String>>,
    ) -> Result<Option<path::PathBuf>> {
        unsupported()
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

    fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        match *self {}
    }
}

impl file::WriteOp for WriteOp {
    fn poll_send(&mut self, _cx: &mut Context<'_>, _buf: &[u8]) -> Poll<io::Result<usize>> {
        match *self {}
    }

    fn poll_finish(&mut self, _cx: &mut Context<'_>) -> Poll<io::Result<(usize, u64)>> {
        match *self {}
    }
}

impl Future for SizeOp {
    type Output = io::Result<u64>;

    fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        match *self {}
    }
}
