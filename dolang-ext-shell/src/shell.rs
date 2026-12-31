use dolang::runtime::with_instance;
use std::{borrow::Cow, cell::RefCell, fmt::Debug, path::PathBuf, process::Command, rc::Rc};

use dolang::runtime::redirect;
use dolang::runtime::value::fmt::Format;

use futures::AsyncWriteExt as _;

use dolang::runtime::object::fmt;

use dolang::{
    compile::Config,
    runtime::{
        AllocExt, Arg, Error, Instance, Object, Result, Slot, State, Strand, Value, call,
        io::{ByteHandle, ByteIo, IntoByteIo, IoCaps, Shared},
        object::{Request, TypeBuilder},
        unpack,
        value::{Singleton, TypeObject},
        vm::Register,
    },
};

use crate::{
    diagnostic,
    env::Env as EnvObject,
    error::{ErrorExt, ResultExt as _},
    fs::{
        path::{cast_path, create_path, path_from_value},
        resolve::{Resolution, drive_letter, drive_variable},
    },
    global::{FsTag, Global, ProgramSource, ShellGlobal, ShellTag, Tag},
    io_mode::{
        IoMode, encode_value, line_ending, read_chunk_value, read_raw, read_value,
        strip_line_ending, write_pieces,
    },
    local::{Local, ProgramOverride},
    shell_args::Args as ShellArgs,
};

use dolang_vfs::path as vfs_path;

/// How the script asked the host to end: recorded by `shell.exit` or
/// `shell.exec` before they raise [`Error::abort`], and taken from
/// [`ExitRequests`] once the VM returns.
///
/// Only the first request counts: cleanup that runs while the script
/// unwinds, such as a `finally` that calls `exit` again, doesn't change it.
#[derive(Debug)]
pub enum ExitRequest {
    /// Exit with a status code: the one given to `exit`, or `0` by default.
    Exit(i32),
    /// Replace the process.
    Exec(Exec),
}

/// Where `shell.exit` and `shell.exec` record their [`ExitRequest`], shared
/// with the host through [`exit_requests`](crate::exit_requests).
#[derive(Clone, Debug, Default)]
pub struct ExitRequests(Rc<RefCell<Option<ExitRequest>>>);

impl ExitRequests {
    /// Records `request` unless an earlier one stands.
    fn request(&self, request: ExitRequest) {
        self.0.borrow_mut().get_or_insert(request);
    }

    /// Whether the script has requested to end, and the request hasn't been
    /// taken.
    pub fn requested(&self) -> bool {
        self.0.borrow().is_some()
    }

    /// Takes the request.
    pub fn take(&self) -> Option<ExitRequest> {
        self.0.borrow_mut().take()
    }
}

/// Process replacement requested by [`shell.exec`](https://dolang.dev/api/shell/#exec-program-args).
///
/// A snapshot of the resolved program, arguments, working directory, and
/// environment.
#[derive(Debug)]
pub struct Exec {
    program: PathBuf,
    args: Vec<String>,
    cwd: PathBuf,
    env: Vec<(String, Option<String>)>,
}

impl Exec {
    /// Constructs the command to execute.
    pub fn command(&self) -> Command {
        let mut command = Command::new(&self.program);
        command.args(&self.args).current_dir(&self.cwd);
        for (key, value) in &self.env {
            if let Some(value) = value {
                command.env(key, value);
            } else {
                command.env_remove(key);
            }
        }
        command
    }
}

/// Records `request` unless an earlier one stands, then raises the abort that
/// ends the script.
fn request_exit<'v, 's>(
    strand: &mut Strand<'v, 's>,
    core: &Global<'v>,
    request: ExitRequest,
) -> Error<'v, 's> {
    core.exit_requests.request(request);
    Error::abort(strand)
}

/// Lends a handle sharing one of [`Global::stdio`]'s streams: its buffer and
/// its lock.
struct StdIo<'a, T> {
    stream: &'a Shared<T>,
    caps: IoCaps,
    handle: fn(Shared<T>) -> ByteHandle,
}

impl<'v, T> IntoByteIo<'v> for StdIo<'_, T> {
    fn caps<'s>(&mut self, _strand: &mut Strand<'v, 's>) -> Result<'v, 's, IoCaps> {
        Ok(self.caps)
    }

    fn get<'s>(&mut self, _strand: &mut Strand<'v, 's>) -> Result<'v, 's, ByteHandle> {
        Ok((self.handle)(self.stream.clone()))
    }
}

/// Flushes one of [`Global::stdio`]'s output streams.
async fn flush_stream<'v, 's, W: futures::AsyncWrite + Unpin>(
    stream: &Shared<W>,
    strand: &mut Strand<'v, 's>,
) -> Result<'v, 's, ()> {
    let mut stream = stream.clone();
    let mut writer = stream.lock().await.into_sys(strand)?;
    writer.flush().await.into_sys(strand)
}

/// The process's standard input, exported as `shell.stdin`.
///
/// A handle, not a wrapper: the underlying reader lives in [`Global::stdio`] so
/// that this object and the root strand's implicit input are the same buffered
/// reader. See [`crate::global::Stdio`].
///
/// The handle carries the framing it reads with. `lines()` and `chunks()`
/// return handles onto the same stream that quantize it differently — the
/// handles are distinct, the reader behind them is not, so taking one does not
/// fork or buffer anything. Both framings are lossless.
pub(crate) struct Stdin {
    mode: IoMode,
    /// The most bytes a chunk holds, in chunk framing.
    chunk: usize,
}

/// The default `chunks` size, as `Io.chunks` has.
const STDIN_CHUNK: usize = 65536;

impl Stdin {
    pub(crate) fn new(mode: IoMode) -> Self {
        Self {
            mode,
            chunk: STDIN_CHUNK,
        }
    }
}

impl Default for Stdin {
    fn default() -> Self {
        Self::new(IoMode::Line)
    }
}

impl<'v> Object<'v> for Stdin {
    const NAME: &'v str = "Stdin";
    const MODULE: &'v str = "shell";
    type Annex = ();
    type Type = ();
    type TypeAnnex = ();

    fn provide<'a, 's>(
        _this: Instance<'v, 'a, Self>,
        request: &mut Request<'v, 's, '_>,
    ) -> Result<'v, 's, ()> {
        if request.wants::<ByteIo>() {
            let global = request.state::<Tag>();
            request.provide::<ByteIo>(&mut StdIo {
                stream: &global.stdio.stdin,
                caps: IoCaps::READ,
                handle: |stream| ByteHandle::read(stream),
            })?;
        }
        Ok(())
    }

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .supertype(TypeObject::Iter)
            .supertype(TypeObject::Io)
            .get("readable", |_this, strand, out| {
                strand.store(out, true);
                Ok(())
            })
            .method("close", async move |_this, strand, args, _out| {
                unpack!(strand, args =>);
                Ok(())
            })
            // `next` holds the shared reader's lock, so calls already take turns
            .method("locked", async move |this, strand, args, out| {
                unpack!(strand, args =>);
                strand.store(out, this);
                Ok(())
            })
            .method("read", async move |_this, strand, args, out| {
                unpack!(strand, args => ?size);
                let size = size
                    .map(|size| {
                        size.to_i64(strand)
                            .ok()
                            .and_then(|size| usize::try_from(size).ok())
                            .ok_or_else(|| {
                                Error::type_error(strand, "size must be a non-negative integer")
                            })
                    })
                    .transpose()?;
                let global = strand.state::<Tag>();
                let mut stdin = global.stdio.stdin.clone();
                let mut reader = stdin.lock().await.into_sys(strand)?;
                read_raw(&mut *reader, size, false, strand, out).await
            })
            .method("read_some", async move |_this, strand, args, out| {
                unpack!(strand, args => size);
                let size = size
                    .to_i64(strand)
                    .ok()
                    .and_then(|size| usize::try_from(size).ok())
                    .ok_or_else(|| {
                        Error::type_error(strand, "size must be a non-negative integer")
                    })?;
                let global = strand.state::<Tag>();
                let mut stdin = global.stdio.stdin.clone();
                let mut reader = stdin.lock().await.into_sys(strand)?;
                read_raw(&mut *reader, Some(size), true, strand, out).await
            })
            .method("lines", async move |_this, strand, args, out| {
                unpack!(strand, args =>);
                let global = strand.state::<ShellTag>();
                global
                    .types
                    .stdin
                    .create(strand, Stdin::new(IoMode::Line), out);
                Ok(())
            })
            .method("chunks", async move |_this, strand, args, out| {
                unpack!(strand, args => ?size);
                let chunk = match size {
                    Some(size) => size
                        .to_i64(strand)
                        .ok()
                        .and_then(|size| usize::try_from(size).ok())
                        .filter(|&size| size > 0)
                        .ok_or_else(|| {
                            Error::type_error(strand, "size must be a positive integer")
                        })?,
                    None => STDIN_CHUNK,
                };
                let global = strand.state::<ShellTag>();
                global.types.stdin.create(
                    strand,
                    Stdin {
                        mode: IoMode::Chunk,
                        chunk,
                    },
                    out,
                );
                Ok(())
            })
    }

    /// All handles share the one reader in [`Global::stdio`], so two are the
    /// same object exactly when they frame it the same way.
    fn eq<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
    ) -> Result<'v, 's, bool> {
        let global = strand.state::<ShellTag>();
        let Some(other) = global.types.stdin.cast(other) else {
            return Err(Error::unsupported(strand, "`==`"));
        };
        let (mode, chunk) = {
            let this = this.borrow(strand)?;
            (this.mode, this.chunk)
        };
        with_instance!(strand, other, |other| {
            let other = other.borrow(strand)?;
            Ok(other.mode == mode && (mode == IoMode::Line || other.chunk == chunk))
        })
    }

    async fn iter<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        strand.store(out, this);
        Ok(())
    }

    async fn next<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        mut out: Slot<'v, 'a>,
    ) -> Result<'v, 's, bool> {
        let global = strand.state::<Tag>();
        let (mode, chunk) = {
            let this = this.borrow(strand)?;
            (this.mode, this.chunk)
        };
        let read = {
            let mut stdin = global.stdio.stdin.clone();
            let mut reader = stdin.lock().await.into_sys(strand)?;
            let read = match mode {
                IoMode::Line => read_value(&mut *reader, mode, strand, &mut out).await,
                IoMode::Chunk => read_chunk_value(&mut *reader, chunk, strand, &mut out).await,
            };
            read.map_err(|err| err.into_sys(strand))?
        };
        Ok(read)
    }
}

/// The process's standard output, exported as `shell.stdout`.
///
/// Always writes to the real stream. Naming this handle is how you opt out of
/// terminal takeover — use `term.console` to follow it instead.
pub(crate) struct Stdout;

impl Default for Stdout {
    fn default() -> Self {
        Self
    }
}

impl<'v> Object<'v> for Stdout {
    const NAME: &'v str = "Stdout";
    const MODULE: &'v str = "shell";
    type Annex = ();
    type Type = ();
    type TypeAnnex = ();

    fn provide<'a, 's>(
        _this: Instance<'v, 'a, Self>,
        request: &mut Request<'v, 's, '_>,
    ) -> Result<'v, 's, ()> {
        if request.wants::<ByteIo>() {
            let global = request.state::<Tag>();
            request.provide::<ByteIo>(&mut StdIo {
                stream: &global.stdio.stdout,
                caps: IoCaps::WRITE,
                handle: |stream| ByteHandle::write(stream),
            })?;
        }
        Ok(())
    }

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .supertype(TypeObject::Io)
            .get("writable", |_this, strand, out| {
                strand.store(out, true);
                Ok(())
            })
            .method("write", async move |_this, strand, args, out| {
                let global = strand.state::<Tag>();
                write_pieces(&global.stdio.stdout, args, strand, out).await
            })
            // A write takes all of it, so `write_some` is `write`.
            .method("write_some", async move |_this, strand, args, out| {
                let global = strand.state::<Tag>();
                write_pieces(&global.stdio.stdout, args, strand, out).await
            })
            .method("flush", async move |_this, strand, args, _out| {
                unpack!(strand, args =>);
                let global = strand.state::<Tag>();
                flush_stream(&global.stdio.stdout, strand).await
            })
            // The process's own stream stays open.
            .method("close", async move |_this, strand, args, _out| {
                unpack!(strand, args =>);
                let global = strand.state::<Tag>();
                flush_stream(&global.stdio.stdout, strand).await
            })
            // `put` holds the stream's lock, so calls already take turns
            .method("prelocked", async move |this, strand, args, out| {
                unpack!(strand, args =>);
                strand.store(out, this);
                Ok(())
            })
    }

    /// All instances share [`Global::stdio`], so any two are interchangeable.
    fn eq<'a, 's>(
        _this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
    ) -> Result<'v, 's, bool> {
        let global = strand.state::<ShellTag>();
        if global.types.stdout.cast(other).is_some() {
            Ok(true)
        } else {
            Err(Error::unsupported(strand, "`==`"))
        }
    }

    async fn sink<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        strand.store(out, this);
        Ok(())
    }

    async fn put<'a, 's>(
        _this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        value: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let global = strand.state::<Tag>();
        let bytes = encode_value(strand, &value)?;
        let mut stream = global.stdio.stdout.clone();
        let mut writer = stream.lock().await.into_sys(strand)?;
        writer.write_all(&bytes).await.into_sys(strand)
    }
}

/// The process's standard error, exported as `shell.stderr`.
///
/// The real stream, unaffected by terminal takeover. For human-readable
/// diagnostics that should follow a progress display, use `term.console`.
pub(crate) struct Stderr;

impl Default for Stderr {
    fn default() -> Self {
        Self
    }
}

impl<'v> Object<'v> for Stderr {
    const NAME: &'v str = "Stderr";
    const MODULE: &'v str = "shell";
    type Annex = ();
    type Type = ();
    type TypeAnnex = ();

    fn provide<'a, 's>(
        _this: Instance<'v, 'a, Self>,
        request: &mut Request<'v, 's, '_>,
    ) -> Result<'v, 's, ()> {
        if request.wants::<ByteIo>() {
            let global = request.state::<Tag>();
            request.provide::<ByteIo>(&mut StdIo {
                stream: &global.stdio.stderr,
                caps: IoCaps::WRITE,
                handle: |stream| ByteHandle::write(stream),
            })?;
        }
        Ok(())
    }

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .supertype(TypeObject::Io)
            .get("writable", |_this, strand, out| {
                strand.store(out, true);
                Ok(())
            })
            .method("write", async move |_this, strand, args, out| {
                let global = strand.state::<Tag>();
                write_pieces(&global.stdio.stderr, args, strand, out).await
            })
            // A write takes all of it, so `write_some` is `write`.
            .method("write_some", async move |_this, strand, args, out| {
                let global = strand.state::<Tag>();
                write_pieces(&global.stdio.stderr, args, strand, out).await
            })
            .method("flush", async move |_this, strand, args, _out| {
                unpack!(strand, args =>);
                let global = strand.state::<Tag>();
                flush_stream(&global.stdio.stderr, strand).await
            })
            // The process's own stream stays open.
            .method("close", async move |_this, strand, args, _out| {
                unpack!(strand, args =>);
                let global = strand.state::<Tag>();
                flush_stream(&global.stdio.stderr, strand).await
            })
            // `put` holds the stream's lock, so calls already take turns
            .method("prelocked", async move |this, strand, args, out| {
                unpack!(strand, args =>);
                strand.store(out, this);
                Ok(())
            })
    }

    /// All instances share [`Global::stdio`], so any two are interchangeable.
    fn eq<'a, 's>(
        _this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
    ) -> Result<'v, 's, bool> {
        let global = strand.state::<ShellTag>();
        if global.types.stderr.cast(other).is_some() {
            Ok(true)
        } else {
            Err(Error::unsupported(strand, "`==`"))
        }
    }

    async fn sink<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        strand.store(out, this);
        Ok(())
    }

    async fn put<'a, 's>(
        _this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        value: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let global = strand.state::<Tag>();
        let bytes = encode_value(strand, &value)?;
        let mut stream = global.stdio.stderr.clone();
        let mut writer = stream.lock().await.into_sys(strand)?;
        writer.write_all(&bytes).await.into_sys(strand)
    }
}

/// The output `sub` captures: the bytes written to it, checked as UTF-8 once
/// the block is done.
///
/// The buffer is [`Shared`], so a program's stdout can write to it directly
/// through the [`ByteIo`] it provides.
pub(crate) struct Capture(Shared<Vec<u8>>);

impl Capture {
    pub(crate) fn new() -> Self {
        Self(Shared::new(Vec::new()))
    }
}

impl Default for Capture {
    fn default() -> Self {
        Self::new()
    }
}

impl<'v> Object<'v> for Capture {
    const NAME: &'v str = "Capture";
    const MODULE: &'v str = "shell";
    type Annex = ();
    type Type = ();
    type TypeAnnex = ();

    fn provide<'a, 's>(
        this: Instance<'v, 'a, Self>,
        request: &mut Request<'v, 's, '_>,
    ) -> Result<'v, 's, ()> {
        if request.wants::<ByteIo>() {
            let stream = this.borrow(request)?.0.clone();
            request.provide::<ByteIo>(&mut StdIo {
                stream: &stream,
                caps: IoCaps::WRITE,
                handle: |stream| ByteHandle::write(stream),
            })?;
        }
        Ok(())
    }

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .supertype(TypeObject::Io)
            .get("writable", |_this, strand, out| {
                strand.store(out, true);
                Ok(())
            })
            .method("write", async move |this, strand, args, out| {
                let stream = this.borrow(strand)?.0.clone();
                write_pieces(&stream, args, strand, out).await
            })
            // A write takes all of it, so `write_some` is `write`.
            .method("write_some", async move |this, strand, args, out| {
                let stream = this.borrow(strand)?.0.clone();
                write_pieces(&stream, args, strand, out).await
            })
            .method("flush", async move |_this, strand, args, _out| {
                unpack!(strand, args =>);
                Ok(())
            })
            // `sub` reads the capture when its block is done.
            .method("close", async move |_this, strand, args, _out| {
                unpack!(strand, args =>);
                Ok(())
            })
    }

    fn debug<'a, 's>(
        _this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        fmt!(strand, w, "<capture>")
    }

    async fn sink<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        strand.store(out, this);
        Ok(())
    }

    async fn put<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        value: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let bytes = encode_value(strand, &value)?;
        let mut stream = this.borrow(strand)?.0.clone();
        let mut writer = stream.lock().await.into_sys(strand)?;
        writer.write_all(&bytes).await.into_sys(strand)
    }
}

// `dolang_private_bundle::shell_prelude` repeats this for the build scripts.
/// Records the current directory in its drive's `=X:` variable when `cd` to
/// `new` leaves that drive, as `cmd` does, and returns the variable with its
/// previous value for a scoped `cd` to put back.
fn record_drive_cwd(local: &Local, new: vfs_path::Path<'_>) -> Option<(String, Option<String>)> {
    if local.target().os().path_kind() != vfs_path::Kind::Windows {
        return None;
    }
    let old = local.cwd().clone();
    let disk = drive_letter(old.to_path())?;
    if drive_letter(new).is_some_and(|new| new.eq_ignore_ascii_case(&disk)) {
        return None;
    }
    let key = drive_variable(disk);
    let current = local.env();
    let previous = current.get(&key).map(Cow::into_owned);
    let mut env = (*current).clone();
    env.insert(key.clone(), Some(old.as_str().to_owned()));
    local.replace_env(Rc::new(env));
    Some((key, previous))
}

/// Puts back a drive variable [`record_drive_cwd`] set, leaving every other
/// change to the environment in place.
fn restore_drive_cwd(local: &Local, (key, previous): (String, Option<String>)) {
    let mut env = (*local.env()).clone();
    env.insert(key, previous);
    local.replace_env(Rc::new(env));
}

pub(crate) fn configure_compiler<'a>(config: &mut Config<'a>) {
    config
        .prelude()
        .import_module("shell")
        .import_items("shell")
        .items(["exit", "env", "cd", "sub"])
        .commit();
}

pub(crate) fn configure_vm<'v>(
    builder: &mut Register<'v>,
    core: State<'v, Global<'v>>,
    global: State<'v, ShellGlobal<'v>>,
) {
    let env_ty = builder.register_type::<EnvObject>();
    let args_ty = builder.register_type::<ShellArgs>();
    let args_sym = builder.sym("args");
    let program_sym = builder.sym("program");
    let capture_ty = core.types.capture;
    let chomp = builder.sym("chomp");
    let input = builder.sym("input");
    let backtrace_sym = builder.sym("backtrace");
    let code_sym = builder.sym("code");

    builder
        .module("shell")
        .function("render_error", async move |strand, args, out| {
            unpack!(strand, args => error, ?backtrace_sym: backtrace);
            let rendered = diagnostic::render_error_value(strand, &error, backtrace.as_deref())?;
            crate::term::preformatted_text(strand, &rendered, out)
        })
        .function("render_backtrace", async move |strand, args, out| {
            unpack!(strand, args => backtrace);
            let rendered = diagnostic::render_backtrace_value(strand, &backtrace)?;
            crate::term::preformatted_text(strand, &rendered, out)
        })
        .function("render_frame", async move |strand, args, out| {
            unpack!(strand, args => frame, ?code_sym: code);
            let code = code.map(|v| v.to_bool(strand)).transpose()?.unwrap_or(true);
            let rendered = diagnostic::render_frame_value(strand, &frame, code)?;
            crate::term::preformatted_text(strand, &rendered, out)
        })
        .function("line_ending", async move |strand, args, out| {
            unpack!(strand, args =>);
            // A function rather than a getter: the answer follows the VFS
            // target, so it is a question about the current context rather
            // than a constant of the module.
            let os = global.local.get(strand).target().os();
            let ending = std::str::from_utf8(line_ending(os)).unwrap();
            strand.store(out, ending);
            Ok(())
        })
        .function(
            "exit",
            async move |strand, args: dolang::runtime::Args<'v, '_>, _| {
                unpack!(strand, args => ?code);
                let rc = match code {
                    Some(slot) => slot
                        .to_i64(strand)
                        .map_err(|_| Error::type_error(strand, "not an integer"))?,
                    None => 0i64,
                };
                let code = rc.try_into().map_err(|_| Error::overflow(strand))?;
                Err(request_exit(strand, &core, ExitRequest::Exit(code)))
            },
        )
        .function("exec", async move |strand, args, _| {
            unpack!(strand, args => program, *args);
            let program = path_from_value(strand, &program, Resolution::Drive)?;

            let (vfs, path, cwd, env) = {
                let local = global.local.get(strand);
                let vfs = local.vfs();
                if !vfs.is_direct() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Unsupported,
                        "shell.exec is only supported on the host VFS",
                    )
                    .into_sys(strand));
                }
                let cwd = local.cwd().clone();
                let env = local.env();
                let path = vfs
                    .which(
                        program.to_path(),
                        env.get("PATH").as_deref(),
                        Some(cwd.to_path()),
                    )
                    .await
                    .into_sys(strand)?
                    .ok_or_else(|| {
                        std::io::Error::new(
                            std::io::ErrorKind::NotFound,
                            format!("executable not found: {program}"),
                        )
                        .into_sys(strand)
                    })?;
                (vfs, path, cwd, env.flatten_delta().into_iter().collect())
            };
            debug_assert!(vfs.is_direct());

            let program = path.to_native().into_sys(strand)?;
            let cwd = cwd.to_native().into_sys(strand)?;
            let mut command_args = Vec::new();
            for value in args {
                command_args.push(value.to_verbatim(strand)?);
            }
            Err(request_exit(
                strand,
                &core,
                ExitRequest::Exec(Exec {
                    program,
                    args: command_args,
                    cwd,
                    env,
                }),
            ))
        })
        .get("VERSION", move |strand, out| {
            let components: [i64; 3] = [
                env!("CARGO_PKG_VERSION_MAJOR"),
                env!("CARGO_PKG_VERSION_MINOR"),
                env!("CARGO_PKG_VERSION_PATCH"),
            ]
            .map(|component| {
                component
                    .parse()
                    .expect("CARGO_PKG_VERSION_* is not an integer")
            });
            strand.tuple(components, out);
            Ok(())
        })
        .get("args", move |strand, out| {
            let invocation = global.local.get(strand).invocation();
            let args = invocation
                .args
                .unwrap_or_else(|| core.args.borrow().clone());
            args_ty.create_with_annex(strand, ShellArgs, args, out);
            Ok(())
        })
        .get("program", move |strand, out| {
            let invocation = global.local.get(strand).invocation();
            match invocation.program {
                Some(ProgramOverride::Path(path)) => {
                    let fs = strand.force_state::<FsTag>();
                    create_path(strand, fs, path, out)?;
                }
                Some(ProgramOverride::Module(name)) => strand.store(out, name.as_ref()),
                None => match core.program.borrow().as_ref() {
                    Some(ProgramSource::Path(path)) => {
                        let path = vfs_path::PathBuf::from_native(path.clone()).into_sys(strand)?;
                        let fs = strand.force_state::<FsTag>();
                        create_path(strand, fs, path, out)?;
                    }
                    Some(ProgramSource::Module(name)) => strand.store(out, name.as_str()),
                    None => {
                        let exe = std::env::current_exe().into_sys(strand)?;
                        let exe = vfs_path::PathBuf::from_native(exe).into_sys(strand)?;
                        let fs = strand.force_state::<FsTag>();
                        create_path(strand, fs, exe, out)?;
                    }
                },
            }
            Ok(())
        })
        .function_with_slots(
            "with_override",
            async move |strand, args, out, [mut iter, mut item]| {
                unpack!(strand, args => func, ?args_sym: args, ?program_sym: program);

                let args = if let Some(args) = args {
                    let mut values = Vec::new();
                    args.iter(strand, &mut iter).await?;
                    while iter.next(strand, &mut item).await? {
                        values.push(item.to_verbatim(strand)?.into_boxed_str());
                    }
                    Some(values.into())
                } else {
                    None
                };

                let program = if let Some(program) = program {
                    if let Some(name) = program.as_str(strand) {
                        Some(ProgramOverride::Module(name.to_string().into_boxed_str()))
                    } else if let Some(path) = cast_path(strand, &program) {
                        Some(ProgramOverride::Path(path))
                    } else {
                        return Err(Error::type_error(
                            strand,
                            "program: expected fs.Path or Str",
                        ));
                    }
                } else {
                    None
                };

                let local = global.local.get(strand);
                let original = local.invocation();
                let mut invocation = original.clone();
                if let Some(args) = args {
                    invocation.args = Some(args);
                }
                if let Some(program) = program {
                    invocation.program = Some(program);
                }
                local.replace_invocation(invocation);

                let result = call!(strand, &func, out);
                global.local.get(strand).replace_invocation(original);
                result
            },
        )
        .object("env", env_ty, EnvObject { global })
        .get("exe", move |strand, out| {
            let exe = std::env::current_exe().into_sys(strand)?;
            let exe = vfs_path::PathBuf::from_native(exe).into_sys(strand)?;
            let fs = strand.force_state::<FsTag>();
            create_path(strand, fs, exe, out)
        })
        .function_with_slots(
            "sub",
            async move |strand, args, out, [mut cap, mut redirected, tmp]| {
                unpack!(strand, args => func, ?:chomp, ?:input);
                let chomp = chomp
                    .map(|v| v.to_bool(strand))
                    .transpose()?
                    .unwrap_or(true);
                match input {
                    Some(input) => strand.store(&mut redirected, &*input),
                    None => strand.store(&mut redirected, Singleton::Null),
                }
                capture_ty.create(strand, Capture::new(), &mut cap);
                redirect!(
                    strand,
                    input: &redirected,
                    output: &cap,
                    call!(strand, func, tmp)
                )?;
                let mut stream = with_instance!(strand, capture_ty.cast(&cap).unwrap(), |inst| {
                    Ok(inst.borrow(strand)?.0.clone())
                })?;
                let bytes = std::mem::take(&mut *stream.lock().await.into_sys(strand)?);
                let mut value = std::str::from_utf8(&bytes)
                    .map_err(|_| Error::data(strand, "captured invalid UTF-8"))?;
                if chomp {
                    value = strip_line_ending(value)
                }
                strand.store(out, value);
                Ok(())
            },
        )
        .function("cd", async move |strand, mut args, out| {
            let dir = match args.next() {
                None => {
                    let cwd = global.local.get(strand).cwd().clone();
                    let fs = strand.force_state::<FsTag>();
                    create_path(strand, fs, cwd, out)?;
                    return Ok(());
                }
                Some(Arg::Pos(slot)) => slot,
                Some(Arg::Key(key, _)) => return Err(Error::unexpected_key(strand, key)),
            };
            let func = match args.next() {
                None => None,
                Some(Arg::Pos(slot)) => Some(slot),
                Some(Arg::Key(key, _)) => return Err(Error::unexpected_key(strand, key)),
            };
            unpack!(strand, args =>);
            let dir = path_from_value(strand, &dir, Resolution::Drive)?;
            let cwd = global.local.get(strand).cwd().clone();
            let path = cwd.resolve(dir.to_path()).into_sys(strand)?;
            let local = global.local.get(strand);
            let recorded = record_drive_cwd(local, path.to_path());
            if let Some(func) = func {
                let old = local.replace_cwd(path);
                let res = call!(strand, func, out);
                let local = global.local.get(strand);
                let _ = local.replace_cwd(old);
                if let Some(recorded) = recorded {
                    restore_drive_cwd(local, recorded);
                }
                res
            } else {
                let _ = local.replace_cwd(path);
                Ok(())
            }
        })
        .value("Stdin", global.types.stdin)
        .value("Stdout", global.types.stdout)
        .value("Stderr", global.types.stderr)
        .object("stdin", global.types.stdin, Stdin::default())
        .object("stdout", global.types.stdout, Stdout)
        .object("stderr", global.types.stderr, Stderr)
        .commit();
}
