use std::{
    cell::{Cell, OnceCell, RefCell},
    ffi::OsStr,
    io::IsTerminal,
    pin::Pin,
    rc::Rc,
    sync::{Arc, Mutex as StdMutex, MutexGuard, PoisonError},
    task::{Context, Poll},
};

use dolang::runtime::{
    Sym, Type,
    io::Shared,
    object::{FlagLikeExt, Flags},
    strand::LocalKey,
    value::TypeObject,
    vm::{Builder, Register, StateTag},
};
use tokio::{
    io::{self as tio, AsyncWrite},
    sync::Mutex,
};
use tokio_util::compat::{Compat, TokioAsyncReadCompatExt as _, TokioAsyncWriteCompatExt as _};

use crate::{
    console::HostConsole,
    error::{
        AddrInUseError, AddrNotAvailableError, AlreadyExistsError, ArgumentListTooLongError,
        BrokenPipeError, ConnectionAbortedError, ConnectionRefusedError, ConnectionResetError,
        CrossesDevicesError, DeadlockError, DirectoryNotEmptyError, ExecutableFileBusyError,
        FileTooLargeError, HostUnreachableError, InterruptedError, InvalidDataError,
        InvalidFilenameError, InvalidInputError, IsADirectoryError, NetworkDownError,
        NetworkUnreachableError, NotADirectoryError, NotConnectedError, NotFoundError,
        NotSeekableError, OutOfMemoryError, PermissionDeniedError, ProcError, QuotaExceededError,
        ReadOnlyFilesystemError, ResourceBusyError, StaleNetworkFileHandleError, StorageFullError,
        SysError, SysErrorObject, TimedOutError, TooManyLinksError, UnexpectedEofError,
        UnsupportedError, WouldBlockError, WriteZeroError,
    },
    error_code::{CodeObject, Errno, ErrorCode, FreeBsdErrno, LinuxErrno, MacosErrno, WinError},
    fs::{
        FS_UNIX, FS_WINDOWS,
        access_mask::AccessMask as FileAccessMask,
        file::{BaseFile, File, FileObject, RawFile},
        file_lock::FileLock,
        fs_metadata::FsMetadata,
        glob::GlobIter,
        metadata::{Metadata, Mode},
        open_opts::OpenSyms,
        path::{Path, UnixPath, WindowsPath},
        readdir::{DirEntry, DirEntryIter},
        stream::StreamEntry,
        temp::Temp,
        xattr::XattrEntry,
    },
    local::Local,
    pipe_channel::{PipeReceiver, PipeSender, PipeStream},
    proc::{Info as ProcInfo, Proc, Procs, Status as ProcStatus},
    program::Program,
    security::{
        AccessMask, Ace, AceFlags, Acl, Identity, MacosAceFlags, MacosAceMask, MacosAceObject,
        MacosAclObject, Nfs4AceFlags, Nfs4AceMask, Nfs4AceObject, Nfs4AclObject, Permission,
        PosixAceObject, PosixAclObject, SecDesc, SecDescControl, SecInfo, Sid, SidName, TokenGroup,
        TokenGroupAttributes, TokenInfo, WellKnownSids,
        windows::{
            ACE_ACCESS_FILTER, ACE_COMMON, ACE_CUSTOM, ACE_KNOWN, ACE_MANDATORY_LABEL, ACE_OBJECT,
            ACE_PROCESS_TRUST_LABEL, ACE_QUALIFIED, ACE_RESOURCE_ATTRIBUTE, ACE_SCOPED_POLICY_ID,
        },
    },
    shell::ExitRequests,
    shell::{Capture, Stderr, Stdin, Stdout},
    shell_args::ArgsData,
    sys::{CpuInfo, OsInfo},
    vfs::{Listener, Vfs},
};

#[derive(Clone)]
pub enum ProgramSource {
    Path(std::path::PathBuf),
    Module(String),
}

/// State registered eagerly: the host console, the process's standard streams,
/// and the strand-local key every other part of the extension reads.
///
/// Everything else lives in the lazy setup states below, one per group of
/// modules. Each copies `local` so it can reach the strand's context without
/// looking this state up again.
pub(crate) struct Global<'v> {
    pub(crate) terminal: Terminal,
    pub(crate) stdio: Stdio,
    pub(crate) types: Types<'v>,
    pub(crate) syms: Syms<'v>,
    pub(crate) local: LocalKey<'v, Local>,
    pub(crate) args: RefCell<ArgsData>,
    pub(crate) program: RefCell<Option<ProgramSource>>,
    /// The first exit or replacement requested by `shell.exit` or `shell.exec`.
    pub(crate) exit_requests: ExitRequests,
    /// The host VFS handed out by [`Global::host`], made on first use.
    host: OnceCell<dolang_vfs::Vfs>,
}

pub(crate) struct Types<'v> {
    pub(crate) host_console: Type<'v, HostConsole>,
    pub(crate) capture: Type<'v, Capture>,
}

pub(crate) struct Syms<'v> {
    pub(crate) chunk: Sym<'v, 'v>,
    pub(crate) line: Sym<'v, 'v>,
}

/// The process's standard streams.
///
/// These live here rather than inside the `shell.stdin`/`stdout`/`stderr`
/// handle objects, which are stateless. Two consequences, both load-bearing:
///
/// - There is exactly one `BufReader` over stdin. A second one would silently
///   split buffered input, so reading through `shell.stdin` and through the
///   implicit input stay coherent no matter how many handle objects exist.
/// - Writes serialize on the stream's lock rather than on a per-object GC
///   borrow, so concurrent writes from forked strands queue instead of failing
///   with a concurrency error.
///
/// It also means handle instances are interchangeable, so nothing needs to root
/// a particular one.
///
/// Each stream is a [`Shared`] that is never used directly: every use clones
/// it, and the byte handles the objects lend are clones too, so they share the
/// one buffer and lock.
pub(crate) struct Stdio {
    pub(crate) stdin: Shared<Compat<tio::BufReader<host_stdio::Stdin>>>,
    pub(crate) stdout: Shared<Compat<Sink>>,
    pub(crate) stderr: Shared<Compat<Sink>>,
    /// The writers behind `stdout` and `stderr`, which an embedder can replace
    /// with [`crate::install_stdio`].
    pub(crate) sinks: (Sink, Sink),
}

/// An output stream whose writer can be replaced before anything runs.
///
/// The [`Shared`] around it serializes use, so the lock each poll takes is
/// never contended. It is a `Mutex` rather than a `RefCell` because byte
/// handles must be `Send`.
#[derive(Clone)]
pub(crate) struct Sink(Arc<StdMutex<Pin<Box<dyn AsyncWrite + Send>>>>);

impl Sink {
    fn new(writer: impl AsyncWrite + Send + 'static) -> Self {
        Self(Arc::new(StdMutex::new(Box::pin(writer))))
    }

    fn writer(&self) -> MutexGuard<'_, Pin<Box<dyn AsyncWrite + Send>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn replace(&self, writer: Pin<Box<dyn AsyncWrite + Send>>) {
        *self.writer() = writer;
    }
}

impl AsyncWrite for Sink {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.writer().as_mut().poll_write(cx, buf)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        self.writer().as_mut().poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.writer().is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.writer().as_mut().poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.writer().as_mut().poll_shutdown(cx)
    }
}

/// The host's standard streams.
#[cfg(not(web))]
mod host_stdio {
    pub(crate) use tokio::io::{Stdin, stderr, stdin, stdout};
}

/// The browser has no standard streams, so each one fails until an embedder
/// installs writers for stdout and stderr.
#[cfg(web)]
mod host_stdio {
    use std::{
        io,
        pin::Pin,
        task::{Context, Poll},
    };

    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

    pub(crate) struct NoStdio;

    pub(crate) type Stdin = NoStdio;

    pub(crate) fn stdin() -> NoStdio {
        NoStdio
    }

    pub(crate) fn stdout() -> NoStdio {
        NoStdio
    }

    pub(crate) fn stderr() -> NoStdio {
        NoStdio
    }

    fn unsupported<T>() -> Poll<io::Result<T>> {
        Poll::Ready(Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the browser has no standard streams",
        )))
    }

    impl AsyncRead for NoStdio {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            unsupported()
        }
    }

    impl AsyncWrite for NoStdio {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            unsupported()
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            unsupported()
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            unsupported()
        }
    }
}

pub(crate) struct Terminal {
    /// The writer, behind an async mutex so it can be held across await
    /// points by concurrent strands without conflict.
    pub(crate) writer: Mutex<Pin<Box<dyn AsyncWrite>>>,
    pub(crate) redirected: Cell<bool>,
    /// Whether stdout was a terminal at startup (cached to avoid repeated
    /// syscalls).
    pub(crate) stdout_is_terminal: bool,
    /// Whether stderr is a terminal, for every purpose that answer feeds:
    /// `HostConsole::is_tty`, the tty-detection fallback of [`Self::ansi`], and
    /// [`crate::stderr_is_tty`]. Cached at startup — real terminal-ness
    /// cannot change mid-process — and already folds in `DOLANG_CONSOLE`'s
    /// `tty=` override, so every reader downstream gets the overridden
    /// answer for free rather than each needing to know the override exists.
    pub(crate) stderr_is_terminal: bool,
    /// Whether ANSI styling should be emitted to the terminal writer.
    pub(crate) ansi: Cell<bool>,
    /// Parsed `DOLANG_CONSOLE`, consulted directly only by
    /// [`Self::geometry`] (`rows`/`cols` have no other home to fold into).
    pub(crate) console_override: ConsoleOverride,
    /// The console's size as `(rows, cols)`: stderr's, unless an embedder
    /// installed its own console with [`crate::install_terminal`].
    pub(crate) size: RefCell<ConsoleSize>,
}

/// Answers a console's `(rows, cols)`, or `None` if it has no size.
pub(crate) type ConsoleSize = Box<dyn Fn() -> Option<(u16, u16)>>;

impl Terminal {
    /// The console's rows and columns. `DOLANG_CONSOLE` wins for whichever it
    /// sets; the console is asked for the rest, which it may decline to
    /// answer. Asked even while an extension has taken the terminal over: a
    /// progress display owns the cursor, but the width is still the width.
    pub(crate) fn geometry(&self) -> (Option<u16>, Option<u16>) {
        let ov = &self.console_override;
        let real = if ov.rows.is_none() || ov.cols.is_none() {
            (self.size.borrow())()
        } else {
            None
        };
        (
            ov.rows.or(real.map(|(r, _)| r)),
            ov.cols.or(real.map(|(_, c)| c)),
        )
    }
}

fn ansi_enabled(
    stderr_is_terminal: bool,
    force_color: Option<&OsStr>,
    no_color: Option<&OsStr>,
) -> bool {
    if let Some(force_color) = force_color {
        force_color != "0"
    } else if no_color.is_some_and(|no_color| !no_color.is_empty()) {
        false
    } else {
        stderr_is_terminal
    }
}

/// Explicit console overrides from `DOLANG_CONSOLE`, e.g.
/// `tty=false,cols=120,style=true`.
///
/// A comma-separated list of `key=value` pairs. Each key is independent and
/// optional; an unset key falls through to normal detection. Unknown keys and
/// unparseable values are ignored rather than erroring — a malformed
/// environment variable must not be able to crash startup, the same
/// forgiving posture `FORCE_COLOR`/`NO_COLOR` already have (no value of
/// either is rejected).
///
/// This exists for tests and CI that need deterministic console behavior
/// regardless of the real stderr: forcing `tty=false` for reproducible plain
/// output, or `tty=true` with explicit `rows`/`cols` to exercise
/// terminal-shaped rendering (styling, `progress`) through a capture that
/// isn't a real terminal.
#[derive(Default)]
pub(crate) struct ConsoleOverride {
    pub(crate) tty: Option<bool>,
    pub(crate) rows: Option<u16>,
    pub(crate) cols: Option<u16>,
    pub(crate) style: Option<bool>,
}

fn parse_override_bool(value: &str) -> Option<bool> {
    match value {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

impl ConsoleOverride {
    fn parse(input: Option<&str>) -> Self {
        let mut result = Self::default();
        let Some(input) = input else {
            return result;
        };
        for entry in input.split(',') {
            let Some((key, value)) = entry.split_once('=') else {
                continue;
            };
            match key.trim() {
                "tty" => result.tty = parse_override_bool(value.trim()),
                "style" => result.style = parse_override_bool(value.trim()),
                "rows" => result.rows = value.trim().parse().ok(),
                "cols" => result.cols = value.trim().parse().ok(),
                _ => {}
            }
        }
        result
    }
}

pub(crate) struct Tag;

impl StateTag for Tag {
    type State<'v> = Global<'v>;
}

impl<'v> Global<'v> {
    pub(crate) fn new(builder: &mut Builder<'v>) -> Self {
        let console = dolang_ext_term::console_type(builder);
        let host_console = builder
            .build_type::<HostConsole>((), ())
            .nominal_supertype(console)
            .build();

        let console_override =
            ConsoleOverride::parse(std::env::var("DOLANG_CONSOLE").ok().as_deref());
        let stderr_is_terminal = console_override
            .tty
            .unwrap_or_else(|| std::io::stderr().is_terminal());
        let ansi = match console_override.style {
            Some(style) => style,
            None => ansi_enabled(
                stderr_is_terminal,
                std::env::var_os("FORCE_COLOR").as_deref(),
                std::env::var_os("NO_COLOR").as_deref(),
            ),
        };
        let sinks = (
            Sink::new(host_stdio::stdout()),
            Sink::new(host_stdio::stderr()),
        );
        Self {
            stdio: Stdio {
                stdin: Shared::new(tio::BufReader::new(host_stdio::stdin()).compat()),
                stdout: Shared::new(sinks.0.clone().compat_write()),
                stderr: Shared::new(sinks.1.clone().compat_write()),
                sinks,
            },
            terminal: Terminal {
                writer: Mutex::new(Box::pin(host_stdio::stderr())),
                redirected: Cell::new(false),
                stdout_is_terminal: std::io::stdout().is_terminal(),
                stderr_is_terminal,
                ansi: Cell::new(ansi),
                console_override,
                size: RefCell::new(Box::new(|| ::console::Term::stderr().size_checked())),
            },
            types: Types {
                host_console,
                capture: builder.register_type(),
            },
            syms: Syms {
                chunk: builder.sym("CHUNK"),
                line: builder.sym("LINE"),
            },
            local: builder.local(),
            args: RefCell::new(Rc::from([])),
            program: RefCell::new(None),
            exit_requests: ExitRequests::default(),
            host: OnceCell::new(),
        }
    }

    /// Returns the host VFS shared by everything that needs one apart from a
    /// strand's own.
    pub(crate) fn host(&self) -> dolang_vfs::error::Result<dolang_vfs::Vfs> {
        if let Some(host) = self.host.get() {
            return Ok(host.clone());
        }
        let host = dolang_vfs::Vfs::direct()?;
        Ok(self.host.get_or_init(|| host).clone())
    }
}

/// State for the system error types and the `sys.<platform>` modules.
pub(crate) struct ErrorGlobal<'v> {
    pub(crate) local: LocalKey<'v, Local>,
    pub(crate) types: ErrorTypes<'v>,
    pub(crate) syms: ErrorSyms<'v>,
}

pub(crate) struct ErrorTypes<'v> {
    pub(crate) error_code: Type<'v, CodeObject<ErrorCode>>,
    pub(crate) errno: Type<'v, CodeObject<Errno>>,
    pub(crate) freebsd_errno: Type<'v, CodeObject<FreeBsdErrno>>,
    pub(crate) linux_errno: Type<'v, CodeObject<LinuxErrno>>,
    pub(crate) macos_errno: Type<'v, CodeObject<MacosErrno>>,
    pub(crate) win_error: Type<'v, CodeObject<WinError>>,
    pub(crate) sys_error: Type<'v, SysErrorObject<SysError>>,
    pub(crate) invalid_input: Type<'v, SysErrorObject<InvalidInputError>>,
    pub(crate) not_found: Type<'v, SysErrorObject<NotFoundError>>,
    pub(crate) permission_denied: Type<'v, SysErrorObject<PermissionDeniedError>>,
    pub(crate) already_exists: Type<'v, SysErrorObject<AlreadyExistsError>>,
    pub(crate) timed_out: Type<'v, SysErrorObject<TimedOutError>>,
    pub(crate) unsupported: Type<'v, SysErrorObject<UnsupportedError>>,
    pub(crate) connection_refused: Type<'v, SysErrorObject<ConnectionRefusedError>>,
    pub(crate) connection_reset: Type<'v, SysErrorObject<ConnectionResetError>>,
    pub(crate) host_unreachable: Type<'v, SysErrorObject<HostUnreachableError>>,
    pub(crate) network_unreachable: Type<'v, SysErrorObject<NetworkUnreachableError>>,
    pub(crate) connection_aborted: Type<'v, SysErrorObject<ConnectionAbortedError>>,
    pub(crate) not_connected: Type<'v, SysErrorObject<NotConnectedError>>,
    pub(crate) addr_in_use: Type<'v, SysErrorObject<AddrInUseError>>,
    pub(crate) addr_not_available: Type<'v, SysErrorObject<AddrNotAvailableError>>,
    pub(crate) network_down: Type<'v, SysErrorObject<NetworkDownError>>,
    pub(crate) broken_pipe: Type<'v, SysErrorObject<BrokenPipeError>>,
    pub(crate) would_block: Type<'v, SysErrorObject<WouldBlockError>>,
    pub(crate) not_adirectory: Type<'v, SysErrorObject<NotADirectoryError>>,
    pub(crate) is_adirectory: Type<'v, SysErrorObject<IsADirectoryError>>,
    pub(crate) directory_not_empty: Type<'v, SysErrorObject<DirectoryNotEmptyError>>,
    pub(crate) read_only_filesystem: Type<'v, SysErrorObject<ReadOnlyFilesystemError>>,
    pub(crate) stale_network_file_handle: Type<'v, SysErrorObject<StaleNetworkFileHandleError>>,
    pub(crate) write_zero: Type<'v, SysErrorObject<WriteZeroError>>,
    pub(crate) storage_full: Type<'v, SysErrorObject<StorageFullError>>,
    pub(crate) not_seekable: Type<'v, SysErrorObject<NotSeekableError>>,
    pub(crate) quota_exceeded: Type<'v, SysErrorObject<QuotaExceededError>>,
    pub(crate) file_too_large: Type<'v, SysErrorObject<FileTooLargeError>>,
    pub(crate) resource_busy: Type<'v, SysErrorObject<ResourceBusyError>>,
    pub(crate) executable_file_busy: Type<'v, SysErrorObject<ExecutableFileBusyError>>,
    pub(crate) deadlock: Type<'v, SysErrorObject<DeadlockError>>,
    pub(crate) crosses_devices: Type<'v, SysErrorObject<CrossesDevicesError>>,
    pub(crate) too_many_links: Type<'v, SysErrorObject<TooManyLinksError>>,
    pub(crate) invalid_filename: Type<'v, SysErrorObject<InvalidFilenameError>>,
    pub(crate) argument_list_too_long: Type<'v, SysErrorObject<ArgumentListTooLongError>>,
    pub(crate) invalid_data: Type<'v, SysErrorObject<InvalidDataError>>,
    pub(crate) interrupted: Type<'v, SysErrorObject<InterruptedError>>,
    pub(crate) unexpected_eof: Type<'v, SysErrorObject<UnexpectedEofError>>,
    pub(crate) out_of_memory: Type<'v, SysErrorObject<OutOfMemoryError>>,
    pub(crate) proc_error: Type<'v, ProcError>,
}

pub(crate) struct ErrorSyms<'v> {
    pub(crate) code: Sym<'v, 'v>,
    pub(crate) paths: Sym<'v, 'v>,
}

pub(crate) struct ErrorTag;

impl StateTag for ErrorTag {
    type State<'v> = ErrorGlobal<'v>;
}

impl<'v> ErrorGlobal<'v> {
    pub(crate) fn new(builder: &mut Register<'v>, local: LocalKey<'v, Local>) -> Self {
        let error_code = builder.register_type::<CodeObject<ErrorCode>>();
        let errno = builder
            .build_type::<CodeObject<Errno>>((), ())
            .nominal_supertype(error_code)
            .build();
        let sys_error = builder
            .build_type::<SysErrorObject<SysError>>((), ())
            .nominal_supertype(TypeObject::RuntimeError)
            .build();
        Self {
            local,
            types: ErrorTypes {
                error_code,
                errno,
                freebsd_errno: builder
                    .build_type::<CodeObject<FreeBsdErrno>>((), ())
                    .nominal_supertype(errno)
                    .build(),
                linux_errno: builder
                    .build_type::<CodeObject<LinuxErrno>>((), ())
                    .nominal_supertype(errno)
                    .build(),
                macos_errno: builder
                    .build_type::<CodeObject<MacosErrno>>((), ())
                    .nominal_supertype(errno)
                    .build(),
                win_error: builder
                    .build_type::<CodeObject<WinError>>((), ())
                    .nominal_supertype(error_code)
                    .build(),
                sys_error,
                invalid_input: builder
                    .build_type::<SysErrorObject<InvalidInputError>>((), ())
                    .nominal_supertype(sys_error)
                    .nominal_supertype(TypeObject::ValueError)
                    .build(),
                not_found: builder
                    .build_type::<SysErrorObject<NotFoundError>>((), ())
                    .nominal_supertype(sys_error)
                    .build(),
                permission_denied: builder
                    .build_type::<SysErrorObject<PermissionDeniedError>>((), ())
                    .nominal_supertype(sys_error)
                    .build(),
                already_exists: builder
                    .build_type::<SysErrorObject<AlreadyExistsError>>((), ())
                    .nominal_supertype(sys_error)
                    .build(),
                timed_out: builder
                    .build_type::<SysErrorObject<TimedOutError>>((), ())
                    .nominal_supertype(sys_error)
                    .nominal_supertype(TypeObject::TimedOutError)
                    .build(),
                unsupported: builder
                    .build_type::<SysErrorObject<UnsupportedError>>((), ())
                    .nominal_supertype(sys_error)
                    .nominal_supertype(TypeObject::UnsupportedError)
                    .build(),
                connection_refused: builder
                    .build_type::<SysErrorObject<ConnectionRefusedError>>((), ())
                    .nominal_supertype(sys_error)
                    .build(),
                connection_reset: builder
                    .build_type::<SysErrorObject<ConnectionResetError>>((), ())
                    .nominal_supertype(sys_error)
                    .build(),
                host_unreachable: builder
                    .build_type::<SysErrorObject<HostUnreachableError>>((), ())
                    .nominal_supertype(sys_error)
                    .build(),
                network_unreachable: builder
                    .build_type::<SysErrorObject<NetworkUnreachableError>>((), ())
                    .nominal_supertype(sys_error)
                    .build(),
                connection_aborted: builder
                    .build_type::<SysErrorObject<ConnectionAbortedError>>((), ())
                    .nominal_supertype(sys_error)
                    .build(),
                not_connected: builder
                    .build_type::<SysErrorObject<NotConnectedError>>((), ())
                    .nominal_supertype(sys_error)
                    .build(),
                addr_in_use: builder
                    .build_type::<SysErrorObject<AddrInUseError>>((), ())
                    .nominal_supertype(sys_error)
                    .build(),
                addr_not_available: builder
                    .build_type::<SysErrorObject<AddrNotAvailableError>>((), ())
                    .nominal_supertype(sys_error)
                    .build(),
                network_down: builder
                    .build_type::<SysErrorObject<NetworkDownError>>((), ())
                    .nominal_supertype(sys_error)
                    .build(),
                broken_pipe: builder
                    .build_type::<SysErrorObject<BrokenPipeError>>((), ())
                    .nominal_supertype(sys_error)
                    .build(),
                would_block: builder
                    .build_type::<SysErrorObject<WouldBlockError>>((), ())
                    .nominal_supertype(sys_error)
                    .build(),
                not_adirectory: builder
                    .build_type::<SysErrorObject<NotADirectoryError>>((), ())
                    .nominal_supertype(sys_error)
                    .build(),
                is_adirectory: builder
                    .build_type::<SysErrorObject<IsADirectoryError>>((), ())
                    .nominal_supertype(sys_error)
                    .build(),
                directory_not_empty: builder
                    .build_type::<SysErrorObject<DirectoryNotEmptyError>>((), ())
                    .nominal_supertype(sys_error)
                    .build(),
                read_only_filesystem: builder
                    .build_type::<SysErrorObject<ReadOnlyFilesystemError>>((), ())
                    .nominal_supertype(sys_error)
                    .build(),
                stale_network_file_handle: builder
                    .build_type::<SysErrorObject<StaleNetworkFileHandleError>>((), ())
                    .nominal_supertype(sys_error)
                    .build(),
                write_zero: builder
                    .build_type::<SysErrorObject<WriteZeroError>>((), ())
                    .nominal_supertype(sys_error)
                    .build(),
                storage_full: builder
                    .build_type::<SysErrorObject<StorageFullError>>((), ())
                    .nominal_supertype(sys_error)
                    .build(),
                not_seekable: builder
                    .build_type::<SysErrorObject<NotSeekableError>>((), ())
                    .nominal_supertype(sys_error)
                    .build(),
                quota_exceeded: builder
                    .build_type::<SysErrorObject<QuotaExceededError>>((), ())
                    .nominal_supertype(sys_error)
                    .build(),
                file_too_large: builder
                    .build_type::<SysErrorObject<FileTooLargeError>>((), ())
                    .nominal_supertype(sys_error)
                    .build(),
                resource_busy: builder
                    .build_type::<SysErrorObject<ResourceBusyError>>((), ())
                    .nominal_supertype(sys_error)
                    .build(),
                executable_file_busy: builder
                    .build_type::<SysErrorObject<ExecutableFileBusyError>>((), ())
                    .nominal_supertype(sys_error)
                    .build(),
                deadlock: builder
                    .build_type::<SysErrorObject<DeadlockError>>((), ())
                    .nominal_supertype(sys_error)
                    .build(),
                crosses_devices: builder
                    .build_type::<SysErrorObject<CrossesDevicesError>>((), ())
                    .nominal_supertype(sys_error)
                    .build(),
                too_many_links: builder
                    .build_type::<SysErrorObject<TooManyLinksError>>((), ())
                    .nominal_supertype(sys_error)
                    .build(),
                invalid_filename: builder
                    .build_type::<SysErrorObject<InvalidFilenameError>>((), ())
                    .nominal_supertype(sys_error)
                    .build(),
                argument_list_too_long: builder
                    .build_type::<SysErrorObject<ArgumentListTooLongError>>((), ())
                    .nominal_supertype(sys_error)
                    .build(),
                invalid_data: builder
                    .build_type::<SysErrorObject<InvalidDataError>>((), ())
                    .nominal_supertype(sys_error)
                    .nominal_supertype(TypeObject::DataError)
                    .build(),
                interrupted: builder
                    .build_type::<SysErrorObject<InterruptedError>>((), ())
                    .nominal_supertype(sys_error)
                    .build(),
                unexpected_eof: builder
                    .build_type::<SysErrorObject<UnexpectedEofError>>((), ())
                    .nominal_supertype(sys_error)
                    .build(),
                out_of_memory: builder
                    .build_type::<SysErrorObject<OutOfMemoryError>>((), ())
                    .nominal_supertype(sys_error)
                    .build(),
                proc_error: builder.register_type(),
            },
            syms: ErrorSyms {
                code: builder.sym("code"),
                paths: builder.sym("paths"),
            },
        }
    }
}

/// State for the `fs` modules, including the path types.
pub(crate) struct FsGlobal<'v> {
    pub(crate) local: LocalKey<'v, Local>,
    pub(crate) types: FsTypes<'v>,
    pub(crate) syms: FsSyms<'v>,
}

pub(crate) struct FsTypes<'v> {
    pub(crate) path: Type<'v, Path>,
    pub(crate) unix_path: Type<'v, UnixPath>,
    pub(crate) windows_path: Type<'v, WindowsPath>,
    pub(crate) xattr_entry: Type<'v, XattrEntry>,
    pub(crate) stream_entry: Type<'v, StreamEntry>,
    pub(crate) metadata: Type<'v, Metadata>,
    pub(crate) unix_metadata: Type<'v, Metadata<FS_UNIX>>,
    pub(crate) windows_metadata: Type<'v, Metadata<FS_WINDOWS>>,
    pub(crate) fs_metadata: Type<'v, FsMetadata>,
    pub(crate) unix_fs_metadata: Type<'v, FsMetadata<FS_UNIX>>,
    pub(crate) windows_fs_metadata: Type<'v, FsMetadata<FS_WINDOWS>>,
    pub(crate) base_file: Type<'v, BaseFile>,
    pub(crate) file: Type<'v, FileObject<File>>,
    pub(crate) raw_file: Type<'v, FileObject<RawFile>>,
    pub(crate) file_lock: Type<'v, FileLock>,
    pub(crate) temp: Type<'v, Temp>,
    pub(crate) dir_entry: Type<'v, DirEntry>,
    pub(crate) unix_dir_entry: Type<'v, DirEntry<FS_UNIX>>,
    pub(crate) windows_dir_entry: Type<'v, DirEntry<FS_WINDOWS>>,
    pub(crate) dir_entry_iter: Type<'v, DirEntryIter>,
    pub(crate) glob_iter: Type<'v, GlobIter>,
    pub(crate) mode: Type<'v, Flags<Mode>>,
    pub(crate) file_access_mask: Type<'v, Flags<FileAccessMask>>,
}

pub(crate) struct FsSyms<'v> {
    pub(crate) any: Sym<'v, 'v>,
    pub(crate) auto: Sym<'v, 'v>,
    pub(crate) block_device: Sym<'v, 'v>,
    pub(crate) char_device: Sym<'v, 'v>,
    pub(crate) close: Sym<'v, 'v>,
    pub(crate) cross: Sym<'v, 'v>,
    pub(crate) dir: Sym<'v, 'v>,
    pub(crate) fifo: Sym<'v, 'v>,
    pub(crate) file: Sym<'v, 'v>,
    pub(crate) junction: Sym<'v, 'v>,
    pub(crate) link: Sym<'v, 'v>,
    pub(crate) mount: Sym<'v, 'v>,
    pub(crate) namespace: Sym<'v, 'v>,
    pub(crate) namespace_system: Sym<'v, 'v>,
    pub(crate) namespace_user: Sym<'v, 'v>,
    pub(crate) never: Sym<'v, 'v>,
    pub(crate) reparse: Sym<'v, 'v>,
    pub(crate) require: Sym<'v, 'v>,
    pub(crate) socket: Sym<'v, 'v>,
    pub(crate) symlink: Sym<'v, 'v>,
    pub(crate) target: Sym<'v, 'v>,
    pub(crate) unknown: Sym<'v, 'v>,
    /// `fs.open` keywords and values.
    pub(crate) open: OpenSyms<'v>,
    /// Windows reparse tags and their `fs.windows.ReparseTag` symbols.
    pub(crate) reparse_tags: Vec<(u32, Sym<'v, 'v>)>,
}

/// The documented `IO_REPARSE_TAG_*` values, looked up with bits 12 to 15
/// cleared (`IO_REPARSE_TAG_CLOUD_MASK`), which fold `CLOUD_1` through
/// `CLOUD_F` into `CLOUD`, and `WCI_LINK_1` into `WCI_LINK`.
pub(crate) const REPARSE_TAGS: [(u32, &str); 31] = [
    (0xA000_0003, "MOUNT_POINT"),
    (0xC000_0004, "HSM"),
    (0x8000_0006, "HSM2"),
    (0x8000_0007, "SIS"),
    (0x8000_0008, "WIM"),
    (0x8000_0009, "CSV"),
    (0x8000_000A, "DFS"),
    (0xA000_000C, "SYMLINK"),
    (0x8000_0012, "DFSR"),
    (0x8000_0013, "DEDUP"),
    (0x8000_0014, "NFS"),
    (0x8000_0015, "FILE_PLACEHOLDER"),
    (0x8000_0017, "WOF"),
    (0x8000_0018, "WCI"),
    // `WCI_1`
    (0x9000_0018, "WCI"),
    (0xA000_0019, "GLOBAL_REPARSE"),
    (0x9000_001A, "CLOUD"),
    (0x8000_001B, "APPEXECLINK"),
    (0x9000_001C, "PROJFS"),
    (0xA000_001D, "LX_SYMLINK"),
    (0x8000_001E, "STORAGE_SYNC"),
    (0xA000_001F, "WCI_TOMBSTONE"),
    (0x8000_0020, "UNHANDLED"),
    (0x8000_0021, "ONEDRIVE"),
    (0xA000_0022, "PROJFS_TOMBSTONE"),
    (0x8000_0023, "AF_UNIX"),
    (0x8000_0024, "LX_FIFO"),
    (0x8000_0025, "LX_CHR"),
    (0x8000_0026, "LX_BLK"),
    (0xA000_0027, "WCI_LINK"),
    (0xA000_0028, "DATALESS_CIM"),
];

pub(crate) struct FsTag;

impl StateTag for FsTag {
    type State<'v> = FsGlobal<'v>;
}

impl<'v> FsGlobal<'v> {
    pub(crate) fn new(builder: &mut Register<'v>, local: LocalKey<'v, Local>) -> Self {
        let path = builder.register_type::<Path>();
        let unix_path = builder
            .build_type::<UnixPath>((), ())
            .nominal_supertype(path)
            .build();
        let windows_path = builder
            .build_type::<WindowsPath>((), ())
            .nominal_supertype(path)
            .build();
        let metadata = builder.register_type::<Metadata>();
        let unix_metadata = builder
            .build_type::<Metadata<FS_UNIX>>((), ())
            .nominal_supertype(metadata)
            .build();
        let windows_metadata = builder
            .build_type::<Metadata<FS_WINDOWS>>((), ())
            .nominal_supertype(metadata)
            .build();
        let fs_metadata = builder.register_type::<FsMetadata>();
        let unix_fs_metadata = builder
            .build_type::<FsMetadata<FS_UNIX>>((), ())
            .nominal_supertype(fs_metadata)
            .build();
        let windows_fs_metadata = builder
            .build_type::<FsMetadata<FS_WINDOWS>>((), ())
            .nominal_supertype(fs_metadata)
            .build();
        let dir_entry = builder.register_type::<DirEntry>();
        let unix_dir_entry = builder
            .build_type::<DirEntry<FS_UNIX>>((), ())
            .nominal_supertype(dir_entry)
            .build();
        let windows_dir_entry = builder
            .build_type::<DirEntry<FS_WINDOWS>>((), ())
            .nominal_supertype(dir_entry)
            .build();
        let base_file = builder.register_type::<BaseFile>();
        let file = builder
            .build_type::<FileObject<File>>((), ())
            .nominal_supertype(base_file)
            .build();
        let raw_file = builder
            .build_type::<FileObject<RawFile>>((), ())
            .nominal_supertype(base_file)
            .build();
        Self {
            local,
            types: FsTypes {
                path,
                unix_path,
                windows_path,
                xattr_entry: builder.register_type(),
                stream_entry: builder.register_type(),
                metadata,
                unix_metadata,
                windows_metadata,
                fs_metadata,
                unix_fs_metadata,
                windows_fs_metadata,
                base_file,
                file,
                raw_file,
                file_lock: builder.register_type(),
                temp: builder.register_type(),
                dir_entry,
                unix_dir_entry,
                windows_dir_entry,
                dir_entry_iter: builder.register_type(),
                glob_iter: builder.register_type(),
                mode: Mode::register_type(builder),
                file_access_mask: FileAccessMask::register_type(builder),
            },
            syms: FsSyms {
                any: builder.sym("ANY"),
                auto: builder.sym("AUTO"),
                block_device: builder.sym("BLOCK_DEVICE"),
                char_device: builder.sym("CHAR_DEVICE"),
                close: builder.sym("close"),
                cross: builder.sym("CROSS"),
                dir: builder.sym("DIR"),
                fifo: builder.sym("FIFO"),
                file: builder.sym("FILE"),
                junction: builder.sym("JUNCTION"),
                link: builder.sym("LINK"),
                mount: builder.sym("MOUNT"),
                namespace: builder.sym("namespace"),
                namespace_system: builder.sym("SYSTEM"),
                namespace_user: builder.sym("USER"),
                never: builder.sym("NEVER"),
                reparse: builder.sym("REPARSE"),
                require: builder.sym("REQUIRE"),
                socket: builder.sym("SOCKET"),
                symlink: builder.sym("SYMLINK"),
                target: builder.sym("TARGET"),
                unknown: builder.sym("UNKNOWN"),
                open: OpenSyms::new(builder),
                reparse_tags: REPARSE_TAGS
                    .iter()
                    .map(|&(tag, name)| (tag, builder.sym(name)))
                    .collect(),
            },
        }
    }
}

/// State for the `shell` module.
pub(crate) struct ShellGlobal<'v> {
    pub(crate) local: LocalKey<'v, Local>,
    pub(crate) types: ShellTypes<'v>,
    pub(crate) syms: ShellSyms<'v>,
}

pub(crate) struct ShellTypes<'v> {
    pub(crate) stdin: Type<'v, Stdin>,
    pub(crate) stdout: Type<'v, Stdout>,
    pub(crate) stderr: Type<'v, Stderr>,
}

pub(crate) struct ShellSyms<'v> {
    pub(crate) inherit: Sym<'v, 'v>,
}

pub(crate) struct ShellTag;

impl StateTag for ShellTag {
    type State<'v> = ShellGlobal<'v>;
}

impl<'v> ShellGlobal<'v> {
    pub(crate) fn new(builder: &mut Register<'v>, local: LocalKey<'v, Local>) -> Self {
        Self {
            local,
            types: ShellTypes {
                stdin: builder.register_type(),
                stdout: builder.register_type(),
                stderr: builder.register_type(),
            },
            syms: ShellSyms {
                inherit: builder.sym("INHERIT"),
            },
        }
    }
}

/// State for the `vfs` modules.
pub(crate) struct VfsGlobal<'v> {
    pub(crate) local: LocalKey<'v, Local>,
    pub(crate) types: VfsTypes<'v>,
    pub(crate) syms: VfsSyms<'v>,
}

pub(crate) struct VfsTypes<'v> {
    pub(crate) vfs: Type<'v, Vfs>,
    pub(crate) listener: Type<'v, Listener>,
}

pub(crate) struct VfsSyms<'v> {
    pub(crate) close: Sym<'v, 'v>,
    pub(crate) host: Sym<'v, 'v>,
    pub(crate) inherit: Sym<'v, 'v>,
    pub(crate) join: Sym<'v, 'v>,
    pub(crate) network: Sym<'v, 'v>,
    pub(crate) target: Sym<'v, 'v>,
}

pub(crate) struct VfsTag;

impl StateTag for VfsTag {
    type State<'v> = VfsGlobal<'v>;
}

impl<'v> VfsGlobal<'v> {
    pub(crate) fn new(builder: &mut Register<'v>, local: LocalKey<'v, Local>) -> Self {
        Self {
            local,
            types: VfsTypes {
                vfs: builder.register_type(),
                listener: builder.register_type(),
            },
            syms: VfsSyms {
                close: builder.sym("close"),
                host: builder.sym("HOST"),
                inherit: builder.sym("INHERIT"),
                join: builder.sym("join"),
                network: builder.sym("network"),
                target: builder.sym("TARGET"),
            },
        }
    }
}

/// State for the `proc` modules.
pub(crate) struct ProcGlobal<'v> {
    pub(crate) local: LocalKey<'v, Local>,
    pub(crate) types: ProcTypes<'v>,
    pub(crate) syms: ProcSyms<'v>,
}

pub(crate) struct ProcTypes<'v> {
    pub(crate) program: Type<'v, Program>,
    pub(crate) proc_info: Type<'v, ProcInfo>,
    pub(crate) procs: Type<'v, Procs>,
    pub(crate) proc_handle: Type<'v, Proc>,
    pub(crate) proc_status: Type<'v, ProcStatus>,
}

pub(crate) struct ProcSyms<'v> {
    pub(crate) close: Sym<'v, 'v>,
    pub(crate) force: Sym<'v, 'v>,
    pub(crate) grace: Sym<'v, 'v>,
    pub(crate) mode: Sym<'v, 'v>,
    pub(crate) policy: Sym<'v, 'v>,
    pub(crate) signal: Sym<'v, 'v>,
    pub(crate) stderr: Sym<'v, 'v>,
    pub(crate) stdin: Sym<'v, 'v>,
    pub(crate) stdout: Sym<'v, 'v>,
    pub(crate) stdout_redirect: Sym<'v, 'v>,
}

pub(crate) struct ProcTag;

impl StateTag for ProcTag {
    type State<'v> = ProcGlobal<'v>;
}

impl<'v> ProcGlobal<'v> {
    pub(crate) fn new(builder: &mut Register<'v>, local: LocalKey<'v, Local>) -> Self {
        Self {
            local,
            types: ProcTypes {
                program: builder.register_type(),
                proc_info: builder.register_type(),
                procs: builder.register_type(),
                proc_handle: builder.register_type(),
                proc_status: builder.register_type(),
            },
            syms: ProcSyms {
                close: builder.sym("close"),
                force: builder.sym("force"),
                grace: builder.sym("grace"),
                mode: builder.sym("mode"),
                policy: builder.sym("policy"),
                signal: builder.sym("signal"),
                stderr: builder.sym("stderr"),
                stdin: builder.sym("stdin"),
                stdout: builder.sym("stdout"),
                stdout_redirect: builder.sym("STDOUT"),
            },
        }
    }
}

/// State for pipe channels, which the runtime creates for pipelines and which
/// have no module of their own.
pub(crate) struct PipeGlobal<'v> {
    pub(crate) local: LocalKey<'v, Local>,
    pub(crate) types: PipeTypes<'v>,
}

pub(crate) struct PipeTypes<'v> {
    pub(crate) pipe_receiver: Type<'v, PipeReceiver>,
    pub(crate) pipe_sender: Type<'v, PipeSender>,
    pub(crate) pipe_stream: Type<'v, PipeStream>,
}

pub(crate) struct PipeTag;

impl StateTag for PipeTag {
    type State<'v> = PipeGlobal<'v>;
}

impl<'v> PipeGlobal<'v> {
    pub(crate) fn new(builder: &mut Register<'v>, local: LocalKey<'v, Local>) -> Self {
        Self {
            local,
            types: PipeTypes {
                pipe_receiver: builder.register_type(),
                pipe_sender: builder.register_type(),
                pipe_stream: builder.register_type(),
            },
        }
    }
}

/// State for the `sys` module.
pub(crate) struct SysGlobal<'v> {
    pub(crate) local: LocalKey<'v, Local>,
    pub(crate) types: SysTypes<'v>,
}

pub(crate) struct SysTypes<'v> {
    pub(crate) os_info: Type<'v, OsInfo>,
    pub(crate) cpu_info: Type<'v, CpuInfo>,
}

pub(crate) struct SysTag;

impl StateTag for SysTag {
    type State<'v> = SysGlobal<'v>;
}

impl<'v> SysGlobal<'v> {
    pub(crate) fn new(builder: &mut Register<'v>, local: LocalKey<'v, Local>) -> Self {
        Self {
            local,
            types: SysTypes {
                os_info: builder.register_type(),
                cpu_info: builder.register_type(),
            },
        }
    }
}

/// Lazy setup tag for the `security` module, which has no state of its own.
pub struct SecurityTag;

impl StateTag for SecurityTag {
    type State<'v> = ();
}

/// State for the `security.unix` module.
pub(crate) struct UnixSecurityGlobal<'v> {
    pub(crate) local: LocalKey<'v, Local>,
    pub(crate) types: UnixSecurityTypes<'v>,
    pub(crate) syms: UnixSecuritySyms<'v>,
}

pub(crate) struct UnixSecurityTypes<'v> {
    pub(crate) unix_identity: Type<'v, Identity>,
    pub(crate) posix_acl: Type<'v, PosixAclObject>,
    pub(crate) posix_ace: Type<'v, PosixAceObject>,
    pub(crate) permission: Type<'v, Flags<Permission>>,
}

pub(crate) struct UnixSecuritySyms<'v> {
    pub(crate) group: Sym<'v, 'v>,
    pub(crate) group_obj: Sym<'v, 'v>,
    pub(crate) mask: Sym<'v, 'v>,
    pub(crate) other: Sym<'v, 'v>,
    pub(crate) permissions: Sym<'v, 'v>,
    pub(crate) user: Sym<'v, 'v>,
    pub(crate) user_obj: Sym<'v, 'v>,
}

pub(crate) struct UnixSecurityTag;

impl StateTag for UnixSecurityTag {
    type State<'v> = UnixSecurityGlobal<'v>;
}

impl<'v> UnixSecurityGlobal<'v> {
    pub(crate) fn new(builder: &mut Register<'v>, local: LocalKey<'v, Local>) -> Self {
        Self {
            local,
            types: UnixSecurityTypes {
                unix_identity: builder.register_type(),
                posix_acl: builder.register_type(),
                posix_ace: builder.register_type(),
                permission: Permission::register_type(builder),
            },
            syms: UnixSecuritySyms {
                group: builder.sym("group"),
                group_obj: builder.sym("group_obj"),
                mask: builder.sym("mask"),
                other: builder.sym("other"),
                permissions: builder.sym("permissions"),
                user: builder.sym("user"),
                user_obj: builder.sym("user_obj"),
            },
        }
    }
}

/// State for the `security.nfs4` module.
pub(crate) struct Nfs4SecurityGlobal<'v> {
    pub(crate) types: Nfs4SecurityTypes<'v>,
    pub(crate) syms: Nfs4SecuritySyms<'v>,
}

pub(crate) struct Nfs4SecurityTypes<'v> {
    pub(crate) nfs4_acl: Type<'v, Nfs4AclObject>,
    pub(crate) nfs4_ace: Type<'v, Nfs4AceObject>,
    pub(crate) nfs4_ace_mask: Type<'v, Flags<Nfs4AceMask>>,
    pub(crate) nfs4_ace_flags: Type<'v, Flags<Nfs4AceFlags>>,
}

pub(crate) struct Nfs4SecuritySyms<'v> {
    pub(crate) alarm: Sym<'v, 'v>,
    pub(crate) allow: Sym<'v, 'v>,
    pub(crate) audit: Sym<'v, 'v>,
    pub(crate) deny: Sym<'v, 'v>,
    pub(crate) flags: Sym<'v, 'v>,
    pub(crate) mask: Sym<'v, 'v>,
}

pub(crate) struct Nfs4SecurityTag;

impl StateTag for Nfs4SecurityTag {
    type State<'v> = Nfs4SecurityGlobal<'v>;
}

impl<'v> Nfs4SecurityGlobal<'v> {
    pub(crate) fn new(builder: &mut Register<'v>) -> Self {
        Self {
            types: Nfs4SecurityTypes {
                nfs4_acl: builder.register_type(),
                nfs4_ace: builder.register_type(),
                nfs4_ace_mask: Nfs4AceMask::register_type(builder),
                nfs4_ace_flags: Nfs4AceFlags::register_type(builder),
            },
            syms: Nfs4SecuritySyms {
                alarm: builder.sym("alarm"),
                allow: builder.sym("allow"),
                audit: builder.sym("audit"),
                deny: builder.sym("deny"),
                flags: builder.sym("flags"),
                mask: builder.sym("mask"),
            },
        }
    }
}

/// State for the `security.macos` module.
pub(crate) struct MacosSecurityGlobal<'v> {
    pub(crate) local: LocalKey<'v, Local>,
    pub(crate) types: MacosSecurityTypes<'v>,
    pub(crate) syms: MacosSecuritySyms<'v>,
}

pub(crate) struct MacosSecurityTypes<'v> {
    pub(crate) macos_acl: Type<'v, MacosAclObject>,
    pub(crate) macos_ace: Type<'v, MacosAceObject>,
    pub(crate) macos_ace_mask: Type<'v, Flags<MacosAceMask>>,
    pub(crate) macos_ace_flags: Type<'v, Flags<MacosAceFlags>>,
}

pub(crate) struct MacosSecuritySyms<'v> {
    pub(crate) allow: Sym<'v, 'v>,
    pub(crate) deny: Sym<'v, 'v>,
    pub(crate) flags: Sym<'v, 'v>,
    pub(crate) mask: Sym<'v, 'v>,
}

pub(crate) struct MacosSecurityTag;

impl StateTag for MacosSecurityTag {
    type State<'v> = MacosSecurityGlobal<'v>;
}

impl<'v> MacosSecurityGlobal<'v> {
    pub(crate) fn new(builder: &mut Register<'v>, local: LocalKey<'v, Local>) -> Self {
        Self {
            local,
            types: MacosSecurityTypes {
                macos_acl: builder.register_type(),
                macos_ace: builder.register_type(),
                macos_ace_mask: MacosAceMask::register_type(builder),
                macos_ace_flags: MacosAceFlags::register_type(builder),
            },
            syms: MacosSecuritySyms {
                allow: builder.sym("allow"),
                deny: builder.sym("deny"),
                flags: builder.sym("flags"),
                mask: builder.sym("mask"),
            },
        }
    }
}

/// State for the `security.windows` module.
pub(crate) struct WindowsSecurityGlobal<'v> {
    pub(crate) local: LocalKey<'v, Local>,
    pub(crate) types: WindowsSecurityTypes<'v>,
    pub(crate) syms: WindowsSecuritySyms<'v>,
}

pub(crate) struct WindowsSecurityTypes<'v> {
    pub(crate) access_mask: Type<'v, Flags<AccessMask>>,
    pub(crate) ace_flags: Type<'v, Flags<AceFlags>>,
    pub(crate) sec_desc_control: Type<'v, Flags<SecDescControl>>,
    pub(crate) sec_info: Type<'v, Flags<SecInfo>>,
    pub(crate) token_group_attributes: Type<'v, Flags<TokenGroupAttributes>>,
    pub(crate) acl: Type<'v, Acl>,
    pub(crate) ace: Type<'v, Ace>,
    pub(crate) known_ace: Type<'v, Ace<ACE_KNOWN>>,
    pub(crate) qualified_ace: Type<'v, Ace<ACE_QUALIFIED>>,
    pub(crate) common_ace: Type<'v, Ace<ACE_COMMON>>,
    pub(crate) object_ace: Type<'v, Ace<ACE_OBJECT>>,
    pub(crate) custom_ace: Type<'v, Ace<ACE_CUSTOM>>,
    pub(crate) mandatory_label_ace: Type<'v, Ace<ACE_MANDATORY_LABEL>>,
    pub(crate) resource_attribute_ace: Type<'v, Ace<ACE_RESOURCE_ATTRIBUTE>>,
    pub(crate) scoped_policy_id_ace: Type<'v, Ace<ACE_SCOPED_POLICY_ID>>,
    pub(crate) process_trust_label_ace: Type<'v, Ace<ACE_PROCESS_TRUST_LABEL>>,
    pub(crate) access_filter_ace: Type<'v, Ace<ACE_ACCESS_FILTER>>,
    pub(crate) sec_desc: Type<'v, SecDesc>,
    pub(crate) sid: Type<'v, Sid>,
    pub(crate) sid_name: Type<'v, SidName>,
    pub(crate) token_group: Type<'v, TokenGroup>,
    pub(crate) token_info: Type<'v, TokenInfo>,
}

pub(crate) struct WindowsSecuritySyms<'v> {
    pub(crate) qualifier: Sym<'v, 'v>,
    pub(crate) sid: Sym<'v, 'v>,
    // Declarative ACE spec keys.
    pub(crate) allow: Sym<'v, 'v>,
    pub(crate) deny: Sym<'v, 'v>,
    pub(crate) audit: Sym<'v, 'v>,
    pub(crate) mask: Sym<'v, 'v>,
    pub(crate) flags: Sym<'v, 'v>,
    pub(crate) object_type: Sym<'v, 'v>,
    pub(crate) inherited_object_type: Sym<'v, 'v>,
    pub(crate) callback: Sym<'v, 'v>,
    pub(crate) application_data: Sym<'v, 'v>,
    pub(crate) successful: Sym<'v, 'v>,
    pub(crate) failed: Sym<'v, 'v>,
    // ACL options.
    pub(crate) revision: Sym<'v, 'v>,
    pub(crate) basic: Sym<'v, 'v>,
    pub(crate) directory_service: Sym<'v, 'v>,
    // Security descriptor components.
    pub(crate) owner: Sym<'v, 'v>,
    pub(crate) group: Sym<'v, 'v>,
    pub(crate) dacl: Sym<'v, 'v>,
    pub(crate) sacl: Sym<'v, 'v>,
    pub(crate) owner_defaulted: Sym<'v, 'v>,
    pub(crate) group_defaulted: Sym<'v, 'v>,
    pub(crate) dacl_present: Sym<'v, 'v>,
    pub(crate) dacl_defaulted: Sym<'v, 'v>,
    pub(crate) dacl_auto_inherit_required: Sym<'v, 'v>,
    pub(crate) dacl_auto_inherited: Sym<'v, 'v>,
    pub(crate) dacl_protected: Sym<'v, 'v>,
    pub(crate) sacl_present: Sym<'v, 'v>,
    pub(crate) sacl_defaulted: Sym<'v, 'v>,
    pub(crate) sacl_auto_inherit_required: Sym<'v, 'v>,
    pub(crate) sacl_auto_inherited: Sym<'v, 'v>,
    pub(crate) sacl_protected: Sym<'v, 'v>,
    pub(crate) rm_control: Sym<'v, 'v>,
    /// The symbols naming well-known Windows SIDs.
    pub(crate) well_known_sids: WellKnownSids<'v>,
}

pub(crate) struct WindowsSecurityTag;

impl StateTag for WindowsSecurityTag {
    type State<'v> = WindowsSecurityGlobal<'v>;
}

impl<'v> WindowsSecurityGlobal<'v> {
    pub(crate) fn new(builder: &mut Register<'v>, local: LocalKey<'v, Local>) -> Self {
        let ace = builder.register_type::<Ace>();
        let known_ace = builder
            .build_type::<Ace<ACE_KNOWN>>((), ())
            .nominal_supertype(ace)
            .build();
        let qualified_ace = builder
            .build_type::<Ace<ACE_QUALIFIED>>((), ())
            .nominal_supertype(known_ace)
            .build();
        let common_ace = builder
            .build_type::<Ace<ACE_COMMON>>((), ())
            .nominal_supertype(qualified_ace)
            .build();
        let object_ace = builder
            .build_type::<Ace<ACE_OBJECT>>((), ())
            .nominal_supertype(qualified_ace)
            .build();
        let custom_ace = builder
            .build_type::<Ace<ACE_CUSTOM>>((), ())
            .nominal_supertype(ace)
            .build();
        let mandatory_label_ace = builder
            .build_type::<Ace<ACE_MANDATORY_LABEL>>((), ())
            .nominal_supertype(known_ace)
            .build();
        let resource_attribute_ace = builder
            .build_type::<Ace<ACE_RESOURCE_ATTRIBUTE>>((), ())
            .nominal_supertype(known_ace)
            .build();
        let scoped_policy_id_ace = builder
            .build_type::<Ace<ACE_SCOPED_POLICY_ID>>((), ())
            .nominal_supertype(known_ace)
            .build();
        let process_trust_label_ace = builder
            .build_type::<Ace<ACE_PROCESS_TRUST_LABEL>>((), ())
            .nominal_supertype(known_ace)
            .build();
        let access_filter_ace = builder
            .build_type::<Ace<ACE_ACCESS_FILTER>>((), ())
            .nominal_supertype(known_ace)
            .build();
        Self {
            local,
            types: WindowsSecurityTypes {
                access_mask: AccessMask::register_type(builder),
                ace_flags: AceFlags::register_type(builder),
                sec_desc_control: SecDescControl::register_type(builder),
                sec_info: SecInfo::register_type(builder),
                token_group_attributes: TokenGroupAttributes::register_type(builder),
                acl: builder.register_type(),
                ace,
                known_ace,
                qualified_ace,
                common_ace,
                object_ace,
                custom_ace,
                mandatory_label_ace,
                resource_attribute_ace,
                scoped_policy_id_ace,
                process_trust_label_ace,
                access_filter_ace,

                sec_desc: builder.register_type(),
                sid: builder.register_type(),
                sid_name: builder.register_type(),
                token_group: builder.register_type(),
                token_info: builder.register_type(),
            },
            syms: WindowsSecuritySyms {
                sid: builder.sym("sid"),
                qualifier: builder.sym("qualifier"),
                allow: builder.sym("allow"),
                deny: builder.sym("deny"),
                audit: builder.sym("audit"),
                mask: builder.sym("mask"),
                flags: builder.sym("flags"),
                object_type: builder.sym("object_type"),
                inherited_object_type: builder.sym("inherited_object_type"),
                callback: builder.sym("callback"),
                application_data: builder.sym("application_data"),
                successful: builder.sym("successful"),
                failed: builder.sym("failed"),
                revision: builder.sym("revision"),
                basic: builder.sym("BASIC"),
                directory_service: builder.sym("DIRECTORY_SERVICE"),
                owner: builder.sym("owner"),
                group: builder.sym("group"),
                dacl: builder.sym("dacl"),
                sacl: builder.sym("sacl"),
                owner_defaulted: builder.sym("owner_defaulted"),
                group_defaulted: builder.sym("group_defaulted"),
                dacl_present: builder.sym("dacl_present"),
                dacl_defaulted: builder.sym("dacl_defaulted"),
                dacl_auto_inherit_required: builder.sym("dacl_auto_inherit_required"),
                dacl_auto_inherited: builder.sym("dacl_auto_inherited"),
                dacl_protected: builder.sym("dacl_protected"),
                sacl_present: builder.sym("sacl_present"),
                sacl_defaulted: builder.sym("sacl_defaulted"),
                sacl_auto_inherit_required: builder.sym("sacl_auto_inherit_required"),
                sacl_auto_inherited: builder.sym("sacl_auto_inherited"),
                sacl_protected: builder.sym("sacl_protected"),
                rm_control: builder.sym("rm_control"),
                well_known_sids: WellKnownSids::new(builder),
            },
        }
    }
}

/// Lazy setup tag for the `shlex` module, which has no state of its own.
pub struct ShlexTag;

impl StateTag for ShlexTag {
    type State<'v> = ();
}
