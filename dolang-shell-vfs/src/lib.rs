use std::{
    ffi::{OsStr, OsString},
    io,
    path::PathBuf,
};

#[cfg(unix)]
use std::path::Path;
use tokio::runtime::Builder;
use tokio_util::compat::{TokioAsyncReadCompatExt as _, TokioAsyncWriteCompatExt as _};

use base64::{Engine, engine::general_purpose::STANDARD};

use dolang_vfs::server::Server;

mod probe;

enum EnvOp {
    Set(OsString, OsString),
    Unset(OsString),
}

/// Resolve an option's value, decoding it if the `-base64` form was used.
///
/// Options that carry a caller-supplied value all have a `-base64` variant
/// because the helper is typically launched over SSH, which joins its command
/// with spaces and lets the remote account's shell split it again. That shell
/// is a POSIX shell on a Unix host and `cmd.exe` on a Windows one, and which
/// answers is not knowable when the command is built, so no quoting is
/// portable. The base64 alphabet needs none: it survives both untouched, and
/// carries bytes that are not valid UTF-8 into the bargain.
fn option_value(option: &str, arg: &OsStr) -> io::Result<OsString> {
    if !option.ends_with("-base64") {
        return Ok(arg.to_owned());
    }

    let bytes = STANDARD.decode(arg.as_encoded_bytes()).map_err(|error| {
        io::Error::other(format!("{option} value is not valid base64: {error}"))
    })?;

    decoded_string(bytes)
        .ok_or_else(|| io::Error::other(format!("{option} value is not a valid string")))
}

#[cfg(unix)]
fn decoded_string(bytes: Vec<u8>) -> Option<OsString> {
    Some(std::os::unix::ffi::OsStringExt::from_vec(bytes))
}

/// Elsewhere there is no way to spell an arbitrary byte string, so the decoded
/// value has to be valid UTF-8.
#[cfg(not(unix))]
fn decoded_string(bytes: Vec<u8>) -> Option<OsString> {
    String::from_utf8(bytes).ok().map(OsString::from)
}

/// Parse the shell out of `--login-env=<shell>` or its `-base64` form.
///
/// Returns `None` for any other argument.
fn login_env_shell(arg: &OsStr) -> Option<io::Result<OsString>> {
    let bytes = arg.as_encoded_bytes();
    let (prefix, rest) = ["--login-env=", "--login-env-base64="]
        .into_iter()
        .find_map(|prefix| Some((prefix, bytes.strip_prefix(prefix.as_bytes())?)))?;

    // Recover the raw argument bytes so a shell path that is not valid UTF-8
    // survives. SAFETY: the prefix is ASCII, so the split lands on a character
    // boundary of the platform encoding.
    let rest = unsafe { OsStr::from_encoded_bytes_unchecked(rest) };

    Some(match option_value(prefix.trim_end_matches('='), rest) {
        Ok(shell) if shell.is_empty() => {
            Err(io::Error::other(format!("{prefix} requires a shell path")))
        }
        result => result,
    })
}

/// Split a `NAME=VALUE` argument on its first `=`.
fn split_assignment(arg: &OsStr) -> Option<(OsString, OsString)> {
    let bytes = arg.as_encoded_bytes();
    let at = bytes.iter().position(|byte| *byte == b'=')?;

    // SAFETY: `=` is ASCII, so it cannot fall inside a multi-byte sequence and
    // both halves remain well-formed in the platform encoding.
    unsafe {
        Some((
            OsStr::from_encoded_bytes_unchecked(&bytes[..at]).to_owned(),
            OsStr::from_encoded_bytes_unchecked(&bytes[at + 1..]).to_owned(),
        ))
    }
}

/// Runs the VFS service using command-line `args`.
pub fn main(args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> dolang_vfs::error::Result<()> {
    Ok(main_io(args)?)
}

fn main_io(args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> io::Result<()> {
    let mut env_ops = Vec::new();
    let mut cwd: Option<PathBuf> = None;
    let mut mode: Option<String> = None;
    let mut mode_args: Vec<String> = Vec::new();
    // Outer option: whether --login-env was given at all. Inner: the shell it
    // explicitly named, if any.
    let mut login_env: Option<Option<OsString>> = None;
    #[cfg_attr(not(unix), allow(unused_mut, unused_variables))]
    let mut key_stdin = false;

    let mut args = args.into_iter();

    while let Some(arg) = args.next() {
        let arg = arg.as_ref();
        let s = arg.to_string_lossy().into_owned();

        if mode.is_some() {
            mode_args.push(s);
            continue;
        }

        if s == "--stdio" {
            mode = Some(s);
            continue;
        }
        #[cfg(unix)]
        if s == "--listen" {
            mode = Some(s);
            continue;
        }
        #[cfg(unix)]
        if s == "--key-stdin" {
            key_stdin = true;
            continue;
        }
        #[cfg(not(unix))]
        if s == "--key-stdin" {
            return Err(io::Error::other("--key-stdin is only supported on Unix"));
        }
        // A named pipe on Windows, a Unix socket elsewhere: either way the
        // client is already waiting there.
        #[cfg(any(unix, windows))]
        if s == "--connect" {
            mode = Some(s);
            continue;
        }
        #[cfg(unix)]
        if s == "--login-env-probe" {
            mode = Some(s);
            continue;
        }
        #[cfg(not(unix))]
        if s == "--listen" {
            return Err(io::Error::other("--listen is only supported on Unix"));
        }

        // Accepted on every platform: a client launching the helper over SSH
        // does not necessarily know which operating system will answer. The
        // shell form is only meaningful on Unix.
        if s == "--login-env" {
            login_env = Some(None);
            continue;
        }
        if let Some(shell) = login_env_shell(arg) {
            login_env = Some(Some(shell?));
            continue;
        }

        if s == "--set" || s == "--set-base64" {
            let Some(next) = args.next() else {
                return Err(io::Error::other(format!(
                    "{s} requires a name=value argument"
                )));
            };
            let val = option_value(&s, next.as_ref())?;
            let (name, value) = split_assignment(&val).ok_or_else(|| {
                io::Error::other(format!("{s} argument must have name=value form"))
            })?;
            if name.is_empty() {
                return Err(io::Error::other(format!(
                    "{s} variable name must not be empty"
                )));
            }
            env_ops.push(EnvOp::Set(name, value));
            continue;
        }
        if s == "--unset" || s == "--unset-base64" {
            let Some(next) = args.next() else {
                return Err(io::Error::other(format!("{s} requires a variable name")));
            };
            let name = option_value(&s, next.as_ref())?;
            if name.is_empty() {
                return Err(io::Error::other(format!(
                    "{s} variable name must not be empty"
                )));
            }
            env_ops.push(EnvOp::Unset(name));
            continue;
        }
        if s == "--cd" || s == "--cd-base64" {
            let Some(next) = args.next() else {
                return Err(io::Error::other(format!("{s} requires a path")));
            };
            cwd = Some(PathBuf::from(option_value(&s, next.as_ref())?));
            continue;
        }

        return Err(io::Error::other(format!("unknown option: {}", s)));
    }

    let mode = mode
        .ok_or_else(|| io::Error::other("missing --stdio, --listen <path>, or --connect <path>"))?;

    // Read the key before anything binds a socket, so a listener never exists
    // in an unauthenticated state, and before the environment is touched, so
    // it stays adjacent to argument handling.
    #[cfg(unix)]
    let key = if key_stdin {
        if mode == "--stdio" {
            // stdin carries the RPC transport in that mode. A peer reached
            // over stdio is authenticated by whatever established the channel
            // (ssh, a pipe from a parent process), so there is nothing for a
            // key to add and nowhere to read it from.
            return Err(io::Error::other(
                "--key-stdin cannot be combined with --stdio",
            ));
        }
        Some(read_key_from_stdin()?)
    } else {
        None
    };

    // The probe emits a snapshot of the environment we were started with, so
    // it must run before anything modifies it.
    #[cfg(unix)]
    if mode == "--login-env-probe" {
        if !mode_args.is_empty() {
            return Err(io::Error::other("--login-env-probe takes no arguments"));
        }
        return probe::emit();
    }

    // Import the login environment first so that explicit --set and --unset
    // operations take precedence over it.
    #[cfg(any(unix, windows))]
    if let Some(shell) = &login_env {
        // SAFETY: single-threaded, before tokio
        unsafe { probe::import(shell.as_deref())? };
    }
    #[cfg(not(any(unix, windows)))]
    let _ = &login_env;

    // Apply environment and cwd operations before starting tokio.
    // SAFETY: we are single-threaded here and have not yet spawned threads.
    for op in &env_ops {
        match op {
            EnvOp::Set(name, value) => {
                // SAFETY: single-threaded, before tokio
                unsafe { std::env::set_var(name, value) };
            }
            EnvOp::Unset(name) => {
                // SAFETY: single-threaded, before tokio
                unsafe { std::env::remove_var(name) };
            }
        }
    }
    if let Some(path) = &cwd {
        std::env::set_current_dir(path)?;
    }

    let mode = mode.as_str();
    match mode {
        "--stdio" => {
            if !mode_args.is_empty() {
                return Err(io::Error::other("--stdio takes no arguments"));
            }
            serve_stdio()?;
        }
        #[cfg(unix)]
        "--listen" => {
            if mode_args.len() != 1 {
                return Err(io::Error::other("--listen requires exactly one argument"));
            }
            foreground(Path::new(&mode_args[0]), key)?;
        }
        #[cfg(windows)]
        "--connect" => {
            if mode_args.len() != 1 {
                return Err(io::Error::other("--connect requires exactly one argument"));
            }
            serve_named_pipe(OsStr::new(&mode_args[0]))?;
        }
        #[cfg(unix)]
        "--connect" => {
            if mode_args.len() != 1 {
                return Err(io::Error::other("--connect requires exactly one argument"));
            }
            serve_unix_connect(Path::new(&mode_args[0]), key)?;
        }
        _ => unreachable!(),
    }

    Ok(())
}

fn serve_stdio() -> io::Result<()> {
    // Single-threaded: every used configuration serves a single client, and
    // a multi-thread runtime measurably hurts single-stream pipe throughput
    // (see dolang-rpc's benches/pipe_trailer.rs and benches/pipe_raw.rs).
    let runtime = Builder::new_current_thread().enable_all().build()?;
    let result = runtime.block_on(async {
        #[cfg(unix)]
        let (stdin, stdout) = unix_stdio(io::stdin(), io::stdout())?;
        #[cfg(not(unix))]
        let (stdin, stdout) = (tokio::io::stdin(), tokio::io::stdout());

        let server = Server::new_split(stdin.compat(), stdout.compat_write())
            .await
            .map_err(dolang_vfs::error::Error::into_io_error)?;
        #[cfg(windows)]
        {
            tokio::select! {
                result = server.serve() => result,
                result = windows_interrupt_signal() => Ok(result?),
            }
        }
        #[cfg(unix)]
        {
            tokio::select! {
                result = server.serve() => result,
                result = unix_interrupt_signal() => Ok(result?),
            }
        }
        #[cfg(not(any(windows, unix)))]
        server.serve().await
    });

    // By this point the server has already been torn down and its output
    // fully flushed, so nothing further depends on the runtime's blocking
    // pool. On Windows, `tokio::io::stdin()` shuttles reads through a
    // dedicated blocking-pool thread (there is no async console/pipe
    // primitive to poll instead, unlike `unix_stdio` above), and that thread
    // stays parked in a blocking read until the remote peer closes its end.
    // The default `Runtime` shutdown (as run by `Drop`) waits for the
    // blocking pool to drain, so if the remote hasn't closed its handle yet
    // — which happens on this test path — it would hang the process for no
    // benefit. `shutdown_background` abandons that thread instead of
    // waiting on it; it gets reaped at process exit.
    #[cfg(windows)]
    runtime.shutdown_background();
    #[cfg(not(windows))]
    drop(runtime);

    Ok(result?)
}

/// Raised kernel pipe buffer size requested for the `--stdio` fast path.
#[cfg(unix)]
const STDIO_PIPE_BUFFER_SIZE: usize = 1024 * 1024;

#[cfg(target_os = "linux")]
fn set_pipe_buffer_size(fd: std::os::fd::RawFd, size: usize) {
    let size = i32::try_from(size).unwrap_or(i32::MAX);
    // Best-effort: failure leaves the platform's default pipe size in place.
    unsafe {
        libc::fcntl(fd, libc::F_SETPIPE_SZ, size);
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
fn set_pipe_buffer_size(_fd: std::os::fd::RawFd, _size: usize) {}

/// Wraps process stdin/stdout as non-blocking pipes, bypassing tokio's
/// `tokio::io::stdin`/`stdout`, which shuttle every read and write through a
/// dedicated blocking-pool thread since the standard library gives no other
/// way to drive console/tty stdio asynchronously. `--stdio` mode always
/// connects to a parent process speaking the VFS RPC protocol over a pipe —
/// never a console, and never anything a human could usefully type into or
/// capture from a file — so this requires both ends to actually be pipes
/// and drives them directly through `tokio::net::unix::pipe`, which polls
/// the raw fd itself with no intermediate thread. This also lets the
/// outbound side request a larger kernel pipe buffer, which the
/// blocking-pool path has no access to.
#[cfg(unix)]
fn unix_stdio(
    stdin: io::Stdin,
    stdout: io::Stdout,
) -> io::Result<(
    tokio::net::unix::pipe::Receiver,
    tokio::net::unix::pipe::Sender,
)> {
    use std::os::fd::{AsFd, AsRawFd};

    let stdin = tokio::net::unix::pipe::Receiver::from_owned_fd_unchecked(dup_nonblocking_pipe(
        stdin.as_fd(),
    )?)?;
    let stdout = tokio::net::unix::pipe::Sender::from_owned_fd_unchecked(dup_nonblocking_pipe(
        stdout.as_fd(),
    )?)?;
    // The buffer is a property of the pipe itself, shared by both ends, so
    // either side can raise it.
    set_pipe_buffer_size(stdin.as_raw_fd(), STDIO_PIPE_BUFFER_SIZE);
    set_pipe_buffer_size(stdout.as_raw_fd(), STDIO_PIPE_BUFFER_SIZE);
    Ok((stdin, stdout))
}

/// Duplicates `fd` and sets the dup non-blocking, failing if `fd` isn't
/// actually a pipe (FIFO). `fcntl(F_SETFL)` applies to the open file
/// description, so this only ever touches the dup — the original fd is left
/// alone, and only the dup is handed to the caller for exclusive async use.
#[cfg(unix)]
fn dup_nonblocking_pipe(fd: std::os::fd::BorrowedFd<'_>) -> io::Result<std::os::fd::OwnedFd> {
    use nix::{
        fcntl::{FcntlArg, OFlag, fcntl},
        sys::stat::{SFlag, fstat, mode_t},
    };

    let stat = fstat(fd)?;
    if SFlag::from_bits_truncate(stat.st_mode as mode_t) & SFlag::S_IFMT != SFlag::S_IFIFO {
        return Err(io::Error::other(
            "--stdio requires stdin/stdout to be pipes",
        ));
    }

    let dup = fd.try_clone_to_owned()?;
    let flags = OFlag::from_bits_truncate(fcntl(&dup, FcntlArg::F_GETFL)?);
    fcntl(&dup, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK))?;
    Ok(dup)
}

#[cfg(windows)]
async fn windows_interrupt_signal() -> io::Result<()> {
    use tokio::signal::windows::{ctrl_break, ctrl_c};

    let mut ctrl_c = ctrl_c()?;
    let mut ctrl_break = ctrl_break()?;
    tokio::select! {
        _ = ctrl_c.recv() => Ok(()),
        _ = ctrl_break.recv() => Ok(()),
    }
}

/// Unix counterpart to [`windows_interrupt_signal`], used so `--stdio` reacts
/// to a graceful stop request (`SIGTERM`, the default sent by
/// [`crate::process`]'s termination policy, or `SIGINT`) the same way it
/// already does for `CTRL_C`/`CTRL_BREAK` on Windows, instead of only ever
/// exiting when the peer closes the pipe.
#[cfg(unix)]
async fn unix_interrupt_signal() -> io::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};

    let mut sigint = signal(SignalKind::interrupt())?;
    let mut sigterm = signal(SignalKind::terminate())?;
    tokio::select! {
        _ = sigint.recv() => Ok(()),
        _ = sigterm.recv() => Ok(()),
    }
}

/// Reads a length-prefixed key from standard input: one byte of length,
/// then exactly that many bytes.
///
/// Framing rather than a delimiter so the key may be arbitrary binary with no
/// escaping and no forbidden bytes, and so the read consumes exactly the key
/// and not a byte more. A single length byte caps it at 255, far above
/// anything a key needs.
///
/// stdin is used because it is the one channel the launcher can write that
/// leaves no trace a third party can read: an argument vector is world-visible
/// through `/proc`, and an environment variable is both visible to anything
/// that can read the process's environ and inherited by every child this agent
/// goes on to spawn. What is read here is consumed, and afterwards there is
/// nothing left to recover.
#[cfg(unix)]
fn read_key_from_stdin() -> io::Result<dolang_rpc::auth::AuthKey> {
    use std::io::Read;

    let mut stdin = io::stdin().lock();
    let mut len = [0u8; 1];
    stdin
        .read_exact(&mut len)
        .map_err(|error| io::Error::other(format!("--key-stdin: reading key length: {error}")))?;
    let mut key = vec![0u8; usize::from(len[0])];
    stdin
        .read_exact(&mut key)
        .map_err(|error| io::Error::other(format!("--key-stdin: reading key: {error}")))?;
    dolang_rpc::auth::AuthKey::new(&key)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))
}

/// Opens `parent` without following symlinks and verifies that it is a
/// `0o700` directory owned by the current effective user or root.
#[cfg(unix)]
fn open_verified_socket_dir(parent: &Path) -> io::Result<std::os::fd::OwnedFd> {
    use nix::{
        fcntl::{OFlag, open},
        sys::stat::{Mode, fstat},
        unistd::geteuid,
    };

    let dirfd = open(
        parent,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map_err(io::Error::from)?;
    let stat = fstat(&dirfd).map_err(io::Error::from)?;
    let euid = geteuid().as_raw();
    if stat.st_uid != euid && stat.st_uid != 0 {
        return Err(io::Error::other(format!(
            "refusing to bind socket in directory owned by uid {} (expected {} or 0)",
            stat.st_uid, euid
        )));
    }
    let mode = stat.st_mode & 0o777;
    if mode != 0o700 {
        return Err(io::Error::other(format!(
            "refusing to bind socket in directory not restricted to owner: {mode:o}"
        )));
    }
    Ok(dirfd)
}

/// Checks the containing directory's ownership and permissions, binds
/// `tmp_path`, loosens the socket mode to `0666` via the verified directory
/// fd, and renames it into `socket_path`.
///
/// The mode is loosened to 0666 because the peer's uid is not knowable in
/// advance -- a container may map it arbitrarily -- which is precisely why a
/// key is worth having. The directory check is what keeps the socket from
/// being reachable by anyone who merely shares the filesystem.
#[cfg(unix)]
async fn create_server(
    socket_path: &Path,
    key: Option<dolang_rpc::auth::AuthKey>,
) -> Result<Server, io::Error> {
    use nix::{
        fcntl::{AtFlags, renameat},
        sys::stat::{FchmodatFlags, Mode, SFlag, fchmodat, fstatat},
        unistd::{UnlinkatFlags, unlinkat},
    };

    let parent = socket_parent(socket_path)?;
    let final_name = socket_path
        .file_name()
        .ok_or_else(|| io::Error::other("socket path has no file name"))?;
    let tmp_path = socket_path.with_added_extension("incomplete");
    let tmp_name = tmp_path
        .file_name()
        .ok_or_else(|| io::Error::other("temporary socket path has no file name"))?;

    let dirfd = open_verified_socket_dir(parent)?;

    let _ = unlinkat(&dirfd, tmp_name, UnlinkatFlags::NoRemoveDir);

    // Bind under a temporary name and rename into place, so that the socket
    // appearing at `socket_path` is proof it is ready: that is the only signal
    // `--listen` gives, and clients find it by polling for the path.
    let server = Server::bind_with_key(&tmp_path, key).await?;

    let stat = fstatat(&dirfd, tmp_name, AtFlags::AT_SYMLINK_NOFOLLOW).map_err(io::Error::from)?;
    if SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT != SFlag::S_IFSOCK {
        let _ = unlinkat(&dirfd, tmp_name, UnlinkatFlags::NoRemoveDir);
        return Err(io::Error::other("bound temporary path is not a socket"));
    }

    fchmodat(
        &dirfd,
        tmp_name,
        Mode::from_bits_truncate(0o666),
        FchmodatFlags::FollowSymlink,
    )
    .map_err(io::Error::from)?;

    renameat(&dirfd, tmp_name, &dirfd, final_name).map_err(io::Error::from)?;

    Ok(server)
}

#[cfg(unix)]
fn socket_parent(socket_path: &Path) -> Result<&Path, io::Error> {
    socket_path
        .parent()
        .ok_or_else(|| io::Error::other("socket path has no parent"))
}

#[cfg(unix)]
async fn accept_loop(server: Server) -> Result<(), io::Error> {
    use tokio::signal::unix::{SignalKind, signal};

    let mut sigint = signal(SignalKind::interrupt())?;
    let mut sigterm = signal(SignalKind::terminate())?;

    tokio::select! {
        res = server.accept() => Ok(res?),
        _ = sigint.recv() => Ok(()),
        _ = sigterm.recv() => Ok(()),
    }
}

/// Run the agent server in foreground mode (no daemonization).
///
/// Unlike [`daemonize()`], this function does not fork and keeps stdout/stderr
/// attached to the terminal. It blocks indefinitely accepting connections,
/// handling SIGINT and SIGTERM for graceful shutdown.
///
/// # Arguments
///
/// * `socket_path` - Path to the Unix socket to bind
///
/// # Returns
///
/// Returns `Ok(())` on successful socket bind and server start.
/// Returns an error if the socket cannot be bound.
#[cfg(unix)]
fn foreground(socket_path: &Path, key: Option<dolang_rpc::auth::AuthKey>) -> io::Result<()> {
    // Single-threaded: every used configuration serves a single client, and
    // a multi-thread runtime measurably hurts single-stream pipe throughput
    // (see dolang-rpc's benches/pipe_trailer.rs and benches/pipe_raw.rs).
    let rt = Builder::new_current_thread().enable_all().build()?;

    rt.block_on(async move {
        let server = create_server(socket_path, key).await?;
        let res = accept_loop(server).await;
        if socket_path.exists() {
            let _ = std::fs::remove_file(socket_path);
        }
        res
    })
}

/// Connect to a client listening at `socket_path` and serve its session.
///
/// The client bound the socket before starting us, so it needs no word that
/// we are ready. A key, when given, is proved in both directions exactly as
/// for an accepted connection.
#[cfg(unix)]
fn serve_unix_connect(
    socket_path: &Path,
    key: Option<dolang_rpc::auth::AuthKey>,
) -> io::Result<()> {
    let rt = Builder::new_current_thread().enable_all().build()?;

    Ok(rt.block_on(async move {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigint = signal(SignalKind::interrupt())?;
        let mut sigterm = signal(SignalKind::terminate())?;

        let stream = tokio::net::UnixStream::connect(socket_path).await?;
        let server = Server::from_unix_stream(stream, key).await?;
        tokio::select! {
            res = server.serve() => res,
            _ = sigint.recv() => Ok(()),
            _ = sigterm.recv() => Ok(()),
        }
    })?)
}

#[cfg(windows)]
fn serve_named_pipe(pipe_name: &OsStr) -> io::Result<()> {
    use std::{
        os::windows::{
            ffi::OsStrExt,
            io::{FromRawHandle, OwnedHandle},
        },
        ptr,
    };
    use windows_sys::Win32::{
        Foundation::INVALID_HANDLE_VALUE,
        Storage::FileSystem::{
            CreateFileW, FILE_FLAG_OVERLAPPED, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
            OPEN_EXISTING, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
        },
    };

    let wide_name: Vec<u16> = pipe_name.encode_wide().chain(Some(0)).collect();
    let runtime = Builder::new_current_thread().enable_all().build()?;
    Ok(runtime.block_on(async move {
        // SAFETY: `wide_name` is null-terminated; the returned handle is
        // opened with `FILE_FLAG_OVERLAPPED` and is not bound to any IOCP port
        // before `Server::from_named_pipe_client` wraps it.
        let raw = unsafe {
            CreateFileW(
                wide_name.as_ptr(),
                FILE_GENERIC_READ | FILE_GENERIC_WRITE,
                0,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                ptr::null_mut(),
            )
        };
        if raw == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error().into());
        }
        let pipe = unsafe { OwnedHandle::from_raw_handle(raw as _) };
        let server = unsafe { Server::from_named_pipe_client(pipe) }.await?;
        tokio::select! {
            result = server.serve() => result,
            result = windows_interrupt_signal() => Ok(result?),
        }
    })?)
}
