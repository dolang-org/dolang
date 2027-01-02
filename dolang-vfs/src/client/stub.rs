//! Uninhabited stand-ins for the remote client on the web, where there is
//! no transport to reach a peer.
//!
//! Every type here is empty, so the `Client` arms of the dispatch sites are
//! unreachable and compile without `cfg`s. The constructors fail with
//! [`ErrorKind::Unsupported`]; nothing else can be called.

use std::{
    collections::HashMap,
    future::Future,
    io,
    marker::PhantomData,
    mem,
    pin::Pin,
    sync::atomic::AtomicU64,
    task::{Context, Poll},
};

use bytes::{Bytes, BytesMut};
use dolang_winterop::security::{SecDesc, Sid};
use futures::io::{AsyncRead, AsyncWrite};

use crate::{
    SessionMode, Vfs,
    directory::{self, DirEntry},
    error::{Error, ErrorKind, Result},
    extension::ExtensionSet,
    file::{
        self, AccessFlags, CopyDest, CopyMode, FileLockRequest, OpenCaps, OpenExtra, StreamEntry,
        XattrEntry, XattrNamespace,
    },
    glob::WalkOptions,
    metadata::{FsMetadata, Metadata, MetadataPatch, Resolve, Stop},
    path::{self, WellKnownPath},
    process::{
        self, PipeRecv, PipeSend, ProcessControl, ProcessExit, ProcessInfo, ProcessStatus, SpawnIn,
        SpawnOut, StartTime, TerminationPolicy,
    },
    security::{Acl, AclKind, PrincipalId, PrincipalIdKind, SecurityInfo, SidName},
    target::TargetInfo,
};

/// An empty type, for stand-ins that need a lifetime parameter.
#[derive(Debug, Clone, Copy)]
enum Never {}

/// A remote VFS session.
#[derive(Debug, Clone)]
pub(crate) enum Client {}

/// A remote file.
#[derive(Debug, Clone)]
pub(crate) enum File {}

/// A remote file lock.
#[derive(Debug)]
pub(crate) enum FileLock {}

/// Remote file-open options.
pub(crate) struct OpenOptions<'a>(Never, PhantomData<&'a ()>);

/// A remote directory enumeration.
#[derive(Debug)]
pub(crate) enum ReadDir {}

/// A remote glob walk.
#[derive(Debug)]
pub(crate) enum GlobStream {}

/// A remote process builder.
pub(crate) struct Command<'a>(Never, PhantomData<&'a ()>);

/// A remote child process.
pub(crate) enum Child {}

/// A remote process handle.
pub(crate) enum Process {}

/// A remote process-table enumeration.
pub(crate) enum Processes {}

/// A remote writable standard-I/O endpoint.
#[derive(Debug)]
pub(crate) enum RemotePipeSend {}

/// A remote readable standard-I/O endpoint.
#[derive(Debug)]
pub(crate) enum RemotePipeRecv {}

/// A remote cursor read in flight.
pub(crate) enum ReadOp {}

/// Bytes a remote cursor read produced.
pub(crate) enum Body {}

/// A remote cursor write in flight.
pub(crate) enum WriteOp {}

/// A remote cursor size query in flight.
pub(crate) enum SizeOp {}

fn unsupported<T>() -> Result<T> {
    Err(Error::new(
        ErrorKind::Unsupported,
        "remote VFS sessions are not supported in a web browser",
    ))
}
impl Body {
    pub(crate) fn poll_read_uninit(
        &mut self,
        _cx: &mut Context<'_>,
        _buf: &mut [mem::MaybeUninit<u8>],
    ) -> Poll<io::Result<usize>> {
        match *self {}
    }
}

impl Child {
    pub(crate) async fn terminate(&mut self) -> Result<Option<ProcessStatus>> {
        match *self {}
    }

    pub(crate) async fn kill(&mut self) -> Result<Option<ProcessStatus>> {
        match *self {}
    }

    pub(crate) async fn wait(&mut self) -> Result<ProcessStatus> {
        match *self {}
    }
}

impl Client {
    pub async fn abort(self) {
        match self {}
    }

    pub async fn access(&self, _path: path::Path<'_>, _mode: AccessFlags) -> Result<()> {
        match *self {}
    }

    pub async fn account_name(&self, _name: &str) -> Result<SidName> {
        match *self {}
    }

    pub async fn acl(
        &self,
        _path: path::Path<'_>,
        _kind: AclKind,
        _default: bool,
        _resolve: Resolve,
    ) -> Result<Option<Acl>> {
        match *self {}
    }

    pub async fn canonicalize(&self, _path: path::Path<'_>) -> Result<path::PathBuf> {
        match *self {}
    }

    pub async fn clear_cache(&self) -> Result<()> {
        match *self {}
    }

    pub async fn close(self) {
        match self {}
    }

    pub fn command(&self, _program: path::Path<'_>) -> Command<'_> {
        match *self {}
    }

    pub async fn copy(
        &self,
        _from: path::Path<'_>,
        _to: path::Path<'_>,
        _all: bool,
        _stop: Option<Stop>,
        _follow: bool,
        _merge: bool,
    ) -> Result<()> {
        match *self {}
    }

    pub async fn create_dir(
        &self,
        _path: path::Path<'_>,
        _all: bool,
        _mode: Option<crate::metadata::Mode>,
    ) -> Result<()> {
        match *self {}
    }

    pub async fn create_junction(
        &self,
        _path: path::Path<'_>,
        _target: path::Path<'_>,
    ) -> Result<()> {
        match *self {}
    }

    pub fn current_exe(&self) -> path::Path<'_> {
        match *self {}
    }

    pub fn cwd(&self) -> path::Path<'_> {
        match *self {}
    }

    pub(crate) async fn describe_process(&self, _pid: u32) -> Result<ProcessInfo> {
        match *self {}
    }

    pub fn env(&self) -> Box<dyn Iterator<Item = (String, String)> + '_> {
        match *self {}
    }

    pub fn extensions(&self) -> &ExtensionSet {
        match *self {}
    }

    pub async fn fs_metadata(
        &self,
        _path: path::Path<'_>,
        _resolve: Resolve,
    ) -> Result<FsMetadata> {
        match *self {}
    }

    pub async fn glob(
        &self,
        _patterns: crate::glob::Patterns,
        _root: path::Path<'_>,
        _options: WalkOptions,
    ) -> Result<Vec<path::PathBuf>> {
        match *self {}
    }

    pub(crate) async fn glob_stream(
        &self,
        _patterns: crate::glob::Patterns,
        _root: path::Path<'_>,
        _options: WalkOptions,
        _eager: bool,
    ) -> Result<GlobStream> {
        match *self {}
    }

    pub async fn group_id(&self, _name: &str) -> Result<u32> {
        match *self {}
    }

    pub async fn group_name(&self, _gid: u32) -> Result<String> {
        match *self {}
    }

    pub async fn hard_link(&self, _src: path::Path<'_>, _dst: path::Path<'_>) -> Result<()> {
        match *self {}
    }

    pub(crate) fn is_same_vfs(&self, _other: &Self) -> bool {
        match *self {}
    }

    pub async fn metadata(&self, _path: path::Path<'_>, _resolve: Resolve) -> Result<Metadata> {
        match *self {}
    }

    pub(crate) fn mode(&self) -> SessionMode {
        match *self {}
    }

    pub async fn move_(
        &self,
        _from: path::Path<'_>,
        _to: path::Path<'_>,
        _all: bool,
        _stop: Stop,
        _merge: bool,
    ) -> Result<()> {
        match *self {}
    }

    pub(crate) async fn new<T>(_stream: T) -> Result<Self>
    where
        T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        unsupported()
    }

    pub(crate) async fn new_split<R, W>(_reader: R, _writer: W) -> Result<Self>
    where
        R: AsyncRead + Send + 'static,
        W: AsyncWrite + Send + 'static,
    {
        unsupported()
    }

    pub fn open_options(&self) -> OpenOptions<'_> {
        match *self {}
    }

    pub(crate) async fn open_process(
        &self,
        _pid: u32,
        _start: Option<StartTime>,
    ) -> Result<process::Process> {
        match *self {}
    }

    pub fn pid(&self) -> u32 {
        match *self {}
    }

    pub async fn pipe(&self, _buf_size: Option<usize>) -> Result<(PipeSend, PipeRecv)> {
        match *self {}
    }

    pub(crate) async fn processes(&self) -> Result<process::Processes> {
        match *self {}
    }

    pub(crate) async fn read_dir(&self, _path: path::Path<'_>) -> Result<directory::ReadDir> {
        match *self {}
    }

    pub async fn read_junction(&self, _path: path::Path<'_>) -> Result<path::PathBuf> {
        match *self {}
    }

    pub async fn read_link(&self, _path: path::Path<'_>) -> Result<path::PathBuf> {
        match *self {}
    }

    pub fn umask(&self) -> Option<crate::metadata::Mode> {
        match *self {}
    }

    pub async fn remove(
        &self,
        _path: path::Path<'_>,
        _all: bool,
        _ignore: bool,
        _stop: Stop,
    ) -> Result<()> {
        match *self {}
    }

    pub async fn remove_dir(&self, _path: path::Path<'_>, _all: bool, _ignore: bool) -> Result<()> {
        match *self {}
    }

    pub async fn remove_xattr(
        &self,
        _path: path::Path<'_>,
        _name: &str,
        _namespace: Option<&str>,
        _resolve: Resolve,
    ) -> Result<()> {
        match *self {}
    }

    pub async fn rename(
        &self,
        _from: path::Path<'_>,
        _to: path::Path<'_>,
        _replace: bool,
    ) -> Result<()> {
        match *self {}
    }

    pub async fn resolve_principal_id(
        &self,
        _input: PrincipalId,
        _want: PrincipalIdKind,
    ) -> Result<PrincipalId> {
        match *self {}
    }

    pub async fn sec_desc(
        &self,
        _path: path::Path<'_>,
        _mask: dolang_winterop::security::SecInfo,
        _resolve: Resolve,
    ) -> Result<SecDesc> {
        match *self {}
    }

    pub fn security(&self) -> &SecurityInfo {
        match *self {}
    }

    pub fn session(&self) -> uuid::Uuid {
        match *self {}
    }

    pub async fn set_acl(
        &self,
        _path: path::Path<'_>,
        _kind: AclKind,
        _acl: Option<&Acl>,
        _default: bool,
        _resolve: Resolve,
    ) -> Result<()> {
        match *self {}
    }

    pub async fn set_junction(
        &self,
        _path: path::Path<'_>,
        _target: Option<path::Path<'_>>,
    ) -> Result<()> {
        match *self {}
    }

    pub async fn set_xattr(
        &self,
        _path: path::Path<'_>,
        _name: &str,
        _namespace: Option<&str>,
        _value: &[u8],
        _resolve: Resolve,
    ) -> Result<()> {
        match *self {}
    }

    pub async fn sid_name(&self, _sid: &Sid) -> Result<SidName> {
        match *self {}
    }

    pub async fn stop(self) -> Result<()> {
        match self {}
    }

    pub async fn streams(
        &self,
        _path: path::Path<'_>,
        _resolve: Resolve,
    ) -> Result<Vec<StreamEntry>> {
        match *self {}
    }

    pub async fn symlink(
        &self,
        _cwd: path::Path<'_>,
        _src: path::Path<'_>,
        _dst: path::Path<'_>,
    ) -> Result<()> {
        match *self {}
    }

    pub async fn symlink_dir(&self, _src: path::Path<'_>, _dst: path::Path<'_>) -> Result<()> {
        match *self {}
    }

    pub async fn symlink_file(&self, _src: path::Path<'_>, _dst: path::Path<'_>) -> Result<()> {
        match *self {}
    }

    pub fn target(&self) -> &TargetInfo {
        match *self {}
    }

    pub async fn unix_socket(&self, _path: path::Path<'_>, _key: Option<&[u8]>) -> Result<Vfs> {
        match *self {}
    }

    pub async fn listen_unix(
        &self,
        _path: path::Path<'_>,
        _key: Option<&[u8]>,
        _selinux_context: Option<&str>,
    ) -> Result<crate::server::Listener> {
        match *self {}
    }

    pub async fn update_metadata(
        &self,
        _paths: &[path::Path<'_>],
        _patch: MetadataPatch,
    ) -> Result<()> {
        match *self {}
    }

    pub async fn update_sec_desc(
        &self,
        _path: path::Path<'_>,
        _sec_desc: &SecDesc,
        _resolve: Resolve,
    ) -> Result<()> {
        match *self {}
    }

    pub async fn user_id(&self, _name: &str) -> Result<u32> {
        match *self {}
    }

    pub async fn user_name(&self, _uid: u32) -> Result<String> {
        match *self {}
    }

    pub async fn well_known_path(
        &self,
        _key: WellKnownPath,
        _app: Option<&str>,
        _env: &HashMap<String, Option<String>>,
    ) -> Result<Option<path::PathBuf>> {
        match *self {}
    }

    pub async fn which(
        &self,
        _program: path::Path<'_>,
        _path: Option<&str>,
        _cwd: Option<path::Path<'_>>,
    ) -> Result<Option<path::PathBuf>> {
        match *self {}
    }

    pub async fn windows_admin(
        &self,
        _cwd: path::Path<'_>,
        _env: HashMap<String, Option<String>>,
        _elevate: bool,
    ) -> Result<Vfs> {
        match *self {}
    }

    pub async fn xattr(
        &self,
        _path: path::Path<'_>,
        _name: &str,
        _namespace: Option<&str>,
        _resolve: Resolve,
    ) -> Result<Vec<u8>> {
        match *self {}
    }

    pub async fn xattrs(
        &self,
        _path: path::Path<'_>,
        _namespace: XattrNamespace<'_>,
        _resolve: Resolve,
    ) -> Result<Vec<XattrEntry>> {
        match *self {}
    }
}

impl<'a> Command<'a> {
    pub(crate) fn arg(&mut self, _arg: &str) -> &mut Self {
        match self.0 {}
    }

    pub(crate) fn current_dir(&mut self, _dir: path::Path<'_>) -> &mut Self {
        match self.0 {}
    }

    pub(crate) fn env(&mut self, _key: &str, _val: &str) -> &mut Self {
        match self.0 {}
    }

    pub(crate) fn env_remove(&mut self, _key: &str) -> &mut Self {
        match self.0 {}
    }

    pub(crate) fn process_control(&mut self, _control: ProcessControl) -> &mut Self {
        match self.0 {}
    }

    pub(crate) async fn spawn(self) -> Result<Child> {
        match self.0 {}
    }

    pub(crate) fn stderr(&mut self, _stdio: SpawnOut) -> Result<&mut Self> {
        match self.0 {}
    }

    pub(crate) fn stderr_inherit(&mut self) -> Result<&mut Self> {
        match self.0 {}
    }

    pub(crate) fn stderr_inherit_stdout(&mut self) -> Result<&mut Self> {
        match self.0 {}
    }

    pub(crate) fn stderr_null(&mut self) -> &mut Self {
        match self.0 {}
    }

    pub(crate) fn stderr_to_stdout(&mut self) -> Result<&mut Self> {
        match self.0 {}
    }

    pub(crate) fn stdin(&mut self, _stdio: SpawnIn) -> Result<&mut Self> {
        match self.0 {}
    }

    pub(crate) fn stdin_inherit(&mut self) -> Result<&mut Self> {
        match self.0 {}
    }

    pub(crate) fn stdin_null(&mut self) -> &mut Self {
        match self.0 {}
    }

    pub(crate) fn stdout(&mut self, _stdio: SpawnOut) -> Result<&mut Self> {
        match self.0 {}
    }

    pub(crate) fn stdout_inherit(&mut self) -> Result<&mut Self> {
        match self.0 {}
    }

    pub(crate) fn stdout_inherit_stderr(&mut self) -> Result<&mut Self> {
        match self.0 {}
    }

    pub(crate) fn stdout_null(&mut self) -> &mut Self {
        match self.0 {}
    }

    pub(crate) fn termination_policy(&mut self, _policy: TerminationPolicy) -> &mut Self {
        match self.0 {}
    }
}

impl File {
    pub(crate) async fn acl(&self, _kind: AclKind, _default: bool) -> Result<Option<Acl>> {
        match *self {}
    }

    pub(crate) fn append(&self, _data: Bytes) -> std::future::Ready<Result<(usize, u64)>> {
        match *self {}
    }

    pub(crate) fn can_copy_data_with(&self, _other: &Self) -> bool {
        match *self {}
    }

    pub(crate) fn client(&self) -> &Client {
        match *self {}
    }

    pub(crate) async fn close(self) -> Result<()> {
        match self {}
    }

    pub(crate) async fn copy_data(
        &self,
        _dst: &Self,
        _src_offset: u64,
        _target: CopyDest,
        _len: Option<u64>,
        _mode: CopyMode,
    ) -> Result<crate::file::CopyDataResult> {
        match *self {}
    }

    pub(crate) async fn fs_metadata(&self) -> Result<FsMetadata> {
        match *self {}
    }

    pub(crate) fn is_same_file(&self, _other: &Self) -> bool {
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
        _buf: &mut [mem::MaybeUninit<u8>],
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

    pub(crate) fn start_read(&self, _offset: u64, _len: usize) -> Result<ReadOp> {
        match *self {}
    }

    pub(crate) fn start_size(&self) -> Result<SizeOp> {
        match *self {}
    }

    pub(crate) fn start_write(&self, _offset: u64) -> Result<WriteOp> {
        match *self {}
    }

    pub(crate) async fn streams(&self) -> Result<Vec<StreamEntry>> {
        match *self {}
    }

    pub(crate) async fn sync(&self, _data: bool) -> Result<()> {
        match *self {}
    }

    pub(crate) async fn try_into_std(self) -> std::result::Result<std::fs::File, Self> {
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

impl<'a> OpenOptions<'a> {
    pub async fn open(&self, _path: path::Path<'_>) -> Result<file::File> {
        match self.0 {}
    }

    pub fn append(&mut self, _append: bool) -> &mut Self {
        match self.0 {}
    }

    pub(crate) fn caps(&self) -> OpenCaps {
        match self.0 {}
    }

    pub fn create(&mut self, _create: bool) -> &mut Self {
        match self.0 {}
    }

    pub fn create_new(&mut self, _create_new: bool) -> &mut Self {
        match self.0 {}
    }

    pub(crate) fn extra(&mut self) -> &mut OpenExtra {
        match self.0 {}
    }

    pub fn read(&mut self, _read: bool) -> &mut Self {
        match self.0 {}
    }

    pub fn resolve(&mut self, _resolve: Resolve) -> &mut Self {
        match self.0 {}
    }

    pub fn truncate(&mut self, _truncate: bool) -> &mut Self {
        match self.0 {}
    }

    pub fn write(&mut self, _write: bool) -> &mut Self {
        match self.0 {}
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

    pub(crate) async fn signal(&self, _signal: process::Signal) -> Result<()> {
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
        match *self {}
    }
}

impl GlobStream {
    pub(crate) async fn next(&mut self) -> Result<Option<path::PathBuf>> {
        match *self {}
    }

    pub(crate) async fn close(&mut self) {
        match *self {}
    }
}

impl ReadOp {
    pub(crate) async fn cancel(self) {
        match self {}
    }
}

impl RemotePipeRecv {
    pub(crate) fn client(&self) -> &Client {
        match *self {}
    }

    pub(crate) async fn try_clone(&self) -> Result<Self> {
        match *self {}
    }
}

impl RemotePipeSend {
    pub(crate) fn client(&self) -> &Client {
        match *self {}
    }

    pub(crate) async fn try_clone(&self) -> Result<Self> {
        match *self {}
    }
}

impl SizeOp {
    pub(crate) async fn cancel(self) {
        match self {}
    }
}

impl WriteOp {
    pub(crate) async fn cancel(self) {
        match self {}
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

impl AsyncWrite for RemotePipeSend {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match *self {}
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match *self {}
    }

    fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match *self {}
    }
}

impl AsyncRead for RemotePipeRecv {
    fn poll_read(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        match *self {}
    }
}
