//! Hash states and the one-shot hash functions.
//!
//! A state keeps its hasher in a [`Hashing`], a writer that collects bytes in a buffer and
//! hashes each full one on the blocking pool while the next fills. The state shares it with
//! the byte handles it lends, so everything written is hashed in the order it arrived.

use std::{
    future::{Future, poll_fn},
    io as std_io, mem,
    pin::Pin,
    slice,
    task::{Context, Poll, ready},
};

use dolang::runtime::{
    AllocExt, Arg, Args, BYTE_STREAM_CHUNK_SIZE, Error, Instance, Object, Result, Slot, Strand,
    Type,
    error::ErrorKind,
    io::{self, ByteHandle, ByteIo, IntoByteIo, IoCaps, IoResultExt as _, Shared},
    object::{Request, TypeBuilder},
    unpack,
    value::{PinBin, PinStr, TypeObject, View},
    vm::Register,
};
use futures::io::{AsyncReadExt as _, AsyncWrite};

use crate::crypto_backend::digest as backend;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HashAlgorithm {
    Md5,
    Sha1,
    Sha256,
    Sha512,
}

#[cfg(target_os = "windows")]
impl HashAlgorithm {
    pub(crate) const fn output_len(self) -> usize {
        match self {
            Self::Md5 => 16,
            Self::Sha1 => 20,
            Self::Sha256 => 32,
            Self::Sha512 => 64,
        }
    }
}

/// Fixed-capacity buffer for a finished digest (up to SHA-512's 64 bytes).
pub(crate) struct DigestBytes {
    buf: [u8; 64],
    len: u8,
}

impl DigestBytes {
    pub(crate) fn new(bytes: &[u8]) -> Self {
        let mut buf = [0u8; 64];
        buf[..bytes.len()].copy_from_slice(bytes);
        Self {
            buf,
            len: bytes.len() as u8,
        }
    }
}

impl AsRef<[u8]> for DigestBytes {
    fn as_ref(&self) -> &[u8] {
        &self.buf[..usize::from(self.len)]
    }
}

/// Backend error from a digest operation.
///
/// On Windows, CNG failures retain their native `NTSTATUS` so callers can
/// inspect `.code` as `sys.windows.NtStatus` via `sys.Error`.
#[derive(Debug)]
pub(crate) struct DigestError {
    message: String,
    #[cfg(target_os = "windows")]
    nt_status: Option<i32>,
}

impl DigestError {
    #[allow(dead_code)]
    pub(crate) fn runtime(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            #[cfg(target_os = "windows")]
            nt_status: None,
        }
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn ntstatus(message: impl Into<String>, status: i32) -> Self {
        Self {
            message: message.into(),
            nt_status: Some(status),
        }
    }

    pub(crate) fn into_error<'v, 's>(self, strand: &mut Strand<'v, 's>) -> Error<'v, 's> {
        #[cfg(target_os = "windows")]
        if let Some(status) = self.nt_status {
            use dolang_ext_shell::ErrorExt as _;
            use dolang_vfs::error::{Error as VfsError, SystemCode};
            return VfsError::from_system_code_with_message(
                SystemCode::NtStatus(status as u32),
                self.message,
            )
            .into_sys(strand);
        }
        Error::runtime(strand, self.message)
    }

    pub(crate) fn into_io_error(self) -> std_io::Error {
        #[cfg(target_os = "windows")]
        if let Some(status) = self.nt_status {
            use dolang_vfs::error::{Error as VfsError, SystemCode};
            return VfsError::from_system_code_with_message(
                SystemCode::NtStatus(status as u32),
                self.message,
            )
            .into_io_error();
        }
        std_io::Error::other(self.message)
    }
}

pub(crate) type DigestResult<T> = std::result::Result<T, DigestError>;

/// A hash function's running state.
pub(crate) trait Algorithm: Send + Unpin + 'static {
    fn absorb(&mut self, bytes: &[u8]) -> DigestResult<()>;

    /// An independent copy of the running state.
    fn duplicate(&self) -> DigestResult<Box<dyn Algorithm>>;

    /// The digest of the bytes absorbed so far, without consuming the state.
    fn finish(&self) -> DigestResult<DigestBytes>;

    /// Consumes the state and returns the digest of the bytes absorbed.
    fn finish_consuming(self: Box<Self>) -> DigestResult<DigestBytes> {
        self.finish()
    }
}

impl Algorithm for blake3::Hasher {
    fn absorb(&mut self, bytes: &[u8]) -> DigestResult<()> {
        self.update(bytes);
        Ok(())
    }

    fn duplicate(&self) -> DigestResult<Box<dyn Algorithm>> {
        Ok(Box::new(self.clone()))
    }

    fn finish(&self) -> DigestResult<DigestBytes> {
        Ok(DigestBytes::new(self.finalize().as_bytes()))
    }

    fn finish_consuming(self: Box<Self>) -> DigestResult<DigestBytes> {
        Ok(DigestBytes::new(self.finalize().as_bytes()))
    }
}

type MakeAlgorithm = fn() -> DigestResult<Box<dyn Algorithm>>;

fn make_blake3() -> DigestResult<Box<dyn Algorithm>> {
    Ok(Box::new(blake3::Hasher::default()))
}

fn make_md5() -> DigestResult<Box<dyn Algorithm>> {
    backend::make(HashAlgorithm::Md5)
}

fn make_sha1() -> DigestResult<Box<dyn Algorithm>> {
    backend::make(HashAlgorithm::Sha1)
}

fn make_sha256() -> DigestResult<Box<dyn Algorithm>> {
    backend::make(HashAlgorithm::Sha256)
}

fn make_sha512() -> DigestResult<Box<dyn Algorithm>> {
    backend::make(HashAlgorithm::Sha512)
}

struct AlgorithmSpec {
    name: &'static str,
    make: MakeAlgorithm,
}

/// Up to [`BYTE_STREAM_CHUNK_SIZE`] bytes. The storage grows as needed, is zeroed once, and
/// is reused.
#[derive(Default)]
struct Buffer {
    data: Vec<u8>,
    len: usize,
}

impl Buffer {
    fn bytes(&self) -> &[u8] {
        &self.data[..self.len]
    }

    fn is_full(&self) -> bool {
        self.len == BYTE_STREAM_CHUNK_SIZE
    }

    /// Returns space for up to `want` more bytes, less only if the buffer would be full.
    fn space(&mut self, want: usize) -> &mut [u8] {
        let end = self.len.saturating_add(want).min(BYTE_STREAM_CHUNK_SIZE);
        if end > self.data.len() {
            let grown = end.max(self.data.len() * 2).min(BYTE_STREAM_CHUNK_SIZE);
            self.data.resize(grown, 0);
        }
        &mut self.data[self.len..end]
    }

    /// Appends as much of `bytes` as fits, and returns how much that was.
    fn extend(&mut self, bytes: &[u8]) -> usize {
        let space = self.space(bytes.len());
        let n = space.len();
        space.copy_from_slice(&bytes[..n]);
        self.len += n;
        n
    }
}

/// Where the hasher is.
enum Stage {
    Idle(Box<dyn Algorithm>),
    /// A blocking task is absorbing a buffer, and returns both along with any error. The task is
    /// kept here rather than in the operation that started it, so that dropping the operation
    /// loses nothing.
    Busy(Task),
    /// Transient state while moving the hasher into a blocking task or consuming it.
    Empty,
}

type Task = Pin<Box<dyn Future<Output = (Box<dyn Algorithm>, Buffer, DigestResult<()>)> + Send>>;

/// Starts absorbing `buf` into `hasher` on the blocking pool, or hands them back if there is
/// no tokio runtime.
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
fn offload(
    mut hasher: Box<dyn Algorithm>,
    buf: Buffer,
) -> std::result::Result<Task, (Box<dyn Algorithm>, Buffer)> {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return Err((hasher, buf));
    };
    let task = runtime.spawn_blocking(move || {
        let res = hasher.absorb(buf.bytes());
        (hasher, buf, res)
    });
    Ok(Box::pin(async move {
        task.await
            .unwrap_or_else(|err| std::panic::resume_unwind(err.into_panic()))
    }))
}

/// Hands back its arguments, as there is no blocking pool.
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
fn offload(
    hasher: Box<dyn Algorithm>,
    buf: Buffer,
) -> std::result::Result<Task, (Box<dyn Algorithm>, Buffer)> {
    Err((hasher, buf))
}

/// A writer that hashes what it is given.
struct Hashing {
    stage: Stage,
    /// The bytes that follow those the hasher has been given.
    buf: Buffer,
    /// The storage of the last buffer hashed.
    spare: Buffer,
}

impl Hashing {
    fn new(hasher: Box<dyn Algorithm>) -> Self {
        Self {
            stage: Stage::Idle(hasher),
            buf: Buffer::default(),
            spare: Buffer::default(),
        }
    }

    /// Waits for the blocking task, if there is one.
    fn poll_idle(&mut self, cx: &mut Context<'_>) -> Poll<DigestResult<()>> {
        if let Stage::Busy(task) = &mut self.stage {
            let (hasher, mut buf, res) = ready!(task.as_mut().poll(cx));
            buf.len = 0;
            self.spare = buf;
            self.stage = Stage::Idle(hasher);
            return Poll::Ready(res);
        }
        Poll::Ready(Ok(()))
    }

    /// Waits until the buffer has room, starting to hash it if it is full.
    ///
    /// Without a tokio runtime, a full buffer is hashed inline.
    fn poll_room(&mut self, cx: &mut Context<'_>) -> Poll<DigestResult<()>> {
        if !self.buf.is_full() {
            return Poll::Ready(Ok(()));
        }
        if let Err(err) = ready!(self.poll_idle(cx)) {
            return Poll::Ready(Err(err));
        }
        let Stage::Idle(hasher) = mem::replace(&mut self.stage, Stage::Empty) else {
            unreachable!("the hasher is idle");
        };
        let full = mem::replace(&mut self.buf, mem::take(&mut self.spare));
        match offload(hasher, full) {
            Ok(task) => {
                self.stage = Stage::Busy(task);
                Poll::Ready(Ok(()))
            }
            Err((hasher, full)) => {
                self.stage = Stage::Idle(hasher);
                self.spare = mem::replace(&mut self.buf, full);
                match self.drain().expect("the hasher is idle") {
                    Ok(_) => Poll::Ready(Ok(())),
                    Err(err) => Poll::Ready(Err(err)),
                }
            }
        }
    }

    /// Hashes the buffer inline and returns the hasher, or `None` if a task has it.
    fn drain(&mut self) -> Option<DigestResult<&dyn Algorithm>> {
        match &mut self.stage {
            Stage::Idle(hasher) => {
                let res = hasher.absorb(self.buf.bytes());
                self.buf.len = 0;
                Some(res.map(|()| &**hasher))
            }
            Stage::Busy(_) | Stage::Empty => None,
        }
    }

    /// Takes some of `bytes`, at least one unless it is empty.
    fn poll_push(&mut self, cx: &mut Context<'_>, bytes: &[u8]) -> Poll<DigestResult<usize>> {
        if bytes.is_empty() {
            return Poll::Ready(Ok(0));
        }
        if let Err(err) = ready!(self.poll_room(cx)) {
            return Poll::Ready(Err(err));
        }
        let n = self.buf.extend(bytes);
        // Starts on a full buffer now if the hasher is free. Otherwise the next write waits.
        if self.buf.is_full()
            && matches!(self.stage, Stage::Idle(_))
            && let Err(err) = ready!(self.poll_room(cx))
        {
            return Poll::Ready(Err(err));
        }
        Poll::Ready(Ok(n))
    }

    async fn push(&mut self, mut bytes: &[u8]) -> DigestResult<()> {
        while !bytes.is_empty() {
            let n = poll_fn(|cx| self.poll_push(cx, bytes)).await?;
            bytes = &bytes[n..];
        }
        Ok(())
    }

    /// Waits for everything written so far to be hashed, and returns an independent copy.
    async fn copy(&mut self) -> DigestResult<Self> {
        poll_fn(|cx| self.poll_idle(cx)).await?;
        let hasher = self.drain().expect("the hasher is idle")?.duplicate()?;
        Ok(Self::new(hasher))
    }

    /// Waits for everything written so far to be hashed, and returns the digest.
    async fn finish(&mut self) -> DigestResult<DigestBytes> {
        poll_fn(|cx| self.poll_idle(cx)).await?;
        self.drain().expect("the hasher is idle")?.finish()
    }

    /// Waits for everything written so far to be hashed, consumes the hasher, and returns the
    /// digest without cloning the underlying state.
    async fn finish_consuming(mut self) -> DigestResult<DigestBytes> {
        poll_fn(|cx| self.poll_idle(cx)).await?;
        self.drain().expect("the hasher is idle")?;
        let Stage::Idle(hasher) = mem::replace(&mut self.stage, Stage::Empty) else {
            unreachable!("the hasher is idle");
        };
        hasher.finish_consuming()
    }
}

impl AsyncWrite for Hashing {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std_io::Result<usize>> {
        self.get_mut()
            .poll_push(cx, buf)
            .map(|res| res.map_err(DigestError::into_io_error))
    }

    /// Does nothing, since taking a digest includes what is buffered.
    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std_io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std_io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// The bytes of a `Str` or `Bin`.
enum Piece<'v> {
    Str(PinStr<'v>),
    Bin(PinBin<'v>),
}

impl<'v> Piece<'v> {
    /// Returns `None` if `value` is neither a `Str` nor a `Bin`.
    fn new(strand: &mut Strand<'v, '_>, value: &Slot<'v, '_>) -> Option<Self> {
        match value.view(strand.vm()) {
            View::Str(s) => Some(Self::Str(s.pin())),
            View::Bin(b) => Some(Self::Bin(b.pin())),
            _ => None,
        }
    }

    fn expect<'s>(strand: &mut Strand<'v, 's>, value: &Slot<'v, '_>) -> Result<'v, 's, Self> {
        Self::new(strand, value).ok_or_else(|| Error::type_error(strand, "expected `Str` or `Bin`"))
    }

    fn bytes(&self) -> &[u8] {
        match self {
            Self::Str(s) => s.as_bytes(),
            Self::Bin(b) => b,
        }
    }
}

/// The abstract `digest.State`.
struct DigestState;

/// The state of one algorithm.
///
/// Its methods never hold a borrow while they wait, so calls from several strands queue for
/// the shared writer instead of conflicting.
struct Digestible {
    inner: Shared<Hashing>,
    finalized: bool,
}

impl Digestible {
    fn already_finalized<'v, 's>(strand: &mut Strand<'v, 's>) -> Error<'v, 's> {
        Error::state_error(strand, "digest state already finalized")
    }

    async fn take_inner<'v, 's>(
        strand: &mut Strand<'v, 's>,
        this: Instance<'v, '_, Self>,
    ) -> Result<'v, 's, Hashing> {
        let mut shared = {
            let mut state = this.borrow_mut(strand)?;
            if state.finalized {
                return Err(Self::already_finalized(strand));
            }
            state.finalized = true;
            state.inner.clone()
        };
        shared
            .close()
            .await
            .ok_or_else(|| Self::already_finalized(strand))
    }

    /// Hashes `pieces` with nothing in between, and returns their total size.
    async fn write<'v, 's>(
        strand: &mut Strand<'v, 's>,
        this: Instance<'v, '_, Self>,
        pieces: &[Piece<'v>],
    ) -> Result<'v, 's, usize> {
        let total = pieces.iter().map(|piece| piece.bytes().len()).sum();
        let mut shared = {
            let state = this.borrow(strand)?;
            if state.finalized {
                return Err(Self::already_finalized(strand));
            }
            // Pieces that don't fill the buffer need no wait.
            if let Some(mut hashing) = state.inner.try_lock()
                && total < BYTE_STREAM_CHUNK_SIZE - hashing.buf.len
            {
                for piece in pieces {
                    hashing.buf.extend(piece.bytes());
                }
                return Ok(total);
            }
            state.inner.clone()
        };
        let mut hashing = shared
            .lock()
            .await
            .map_err(|_| Self::already_finalized(strand))?;
        for piece in pieces {
            hashing
                .push(piece.bytes())
                .await
                .map_err(|e| e.into_error(strand))?;
        }
        Ok(total)
    }

    async fn copy<'v, 's>(
        strand: &mut Strand<'v, 's>,
        this: Instance<'v, '_, Self>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        let mut shared = {
            let state = this.borrow(strand)?;
            if state.finalized {
                return Err(Self::already_finalized(strand));
            }
            let copied = state.inner.try_lock().and_then(|mut hashing| {
                hashing
                    .drain()
                    .map(|res| res.and_then(Algorithm::duplicate).map(Hashing::new))
            });
            if let Some(copied) = copied {
                drop(state);
                let copied = copied.map_err(|e| e.into_error(strand))?;
                this.ty(strand.vm()).create(
                    strand,
                    Self {
                        inner: Shared::new(copied),
                        finalized: false,
                    },
                    out,
                );
                return Ok(());
            }
            state.inner.clone()
        };
        let copied = shared
            .lock()
            .await
            .map_err(|_| Self::already_finalized(strand))?
            .copy()
            .await
            .map_err(|e| e.into_error(strand))?;
        this.ty(strand.vm()).create(
            strand,
            Self {
                inner: Shared::new(copied),
                finalized: false,
            },
            out,
        );
        Ok(())
    }

    async fn digest<'v, 's>(
        strand: &mut Strand<'v, 's>,
        this: Instance<'v, '_, Self>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        let mut shared = {
            let state = this.borrow(strand)?;
            if state.finalized {
                return Err(Self::already_finalized(strand));
            }
            let digest = state
                .inner
                .try_lock()
                .and_then(|mut hashing| hashing.drain().map(|res| res.and_then(Algorithm::finish)));
            if let Some(digest) = digest {
                drop(state);
                let digest = digest.map_err(|e| e.into_error(strand))?;
                strand.store(out, digest.as_ref());
                return Ok(());
            }
            state.inner.clone()
        };
        let digest = shared
            .lock()
            .await
            .map_err(|_| Self::already_finalized(strand))?
            .finish()
            .await
            .map_err(|e| e.into_error(strand))?;
        strand.store(out, digest.as_ref());
        Ok(())
    }

    async fn finalize<'v, 's>(
        strand: &mut Strand<'v, 's>,
        this: Instance<'v, '_, Self>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        let hashing = Self::take_inner(strand, this).await?;
        let digest = hashing
            .finish_consuming()
            .await
            .map_err(|e| e.into_error(strand))?;
        strand.store(out, digest.as_ref());
        Ok(())
    }
}

/// Lends handles that write to a state.
struct Lend<'a>(&'a Shared<Hashing>);

impl<'v> IntoByteIo<'v> for Lend<'_> {
    fn caps<'s>(&mut self, _strand: &mut Strand<'v, 's>) -> Result<'v, 's, IoCaps> {
        Ok(IoCaps::WRITE)
    }

    fn get<'s>(&mut self, _strand: &mut Strand<'v, 's>) -> Result<'v, 's, ByteHandle> {
        Ok(ByteHandle::write(self.0.clone()))
    }
}

impl<'v> Object<'v> for DigestState {
    const NAME: &'v str = "State";
    const MODULE: &'v str = "digest";
    type Annex = ();
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder.supertype(TypeObject::Io)
    }
}

impl<'v> Object<'v> for Digestible {
    const NAME: &'v str = "State";
    const MODULE: &'v str = "digest";
    type Annex = ();
    type Type = ();
    type TypeAnnex = AlgorithmSpec;

    async fn new<'a, 's>(
        this: Type<'v, Self>,
        strand: &'a mut Strand<'v, 's>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        unpack!(strand, args =>);
        let hasher = (this.annex(strand).make)().map_err(|e| e.into_error(strand))?;
        this.create(
            strand,
            Self {
                inner: Shared::new(Hashing::new(hasher)),
                finalized: false,
            },
            out,
        );
        Ok(())
    }

    fn provide<'a, 's>(
        this: Instance<'v, 'a, Self>,
        request: &mut Request<'v, 's, '_>,
    ) -> Result<'v, 's, ()> {
        if request.wants::<ByteIo>() {
            let state = this.borrow(request)?;
            if state.finalized {
                return Err(Self::already_finalized(request));
            }
            request.provide::<ByteIo>(&mut Lend(&state.inner))?;
        }
        Ok(())
    }

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        let name = builder.type_annex().name;
        let mut builder = builder
            .name(name)
            .supertype(TypeObject::Io)
            .get("writable", |this, strand, out| {
                let writable = !this.borrow(strand)?.finalized;
                strand.store(out, writable);
                Ok(())
            })
            .method("update", async move |this, strand, args, out| {
                unpack!(strand, args => data);
                let piece = Piece::expect(strand, &data)?;
                Self::write(strand, this, slice::from_ref(&piece)).await?;
                strand.store(out, this);
                Ok(())
            })
            .method("copy", async move |this, strand, args, out| {
                unpack!(strand, args =>);
                Self::copy(strand, this, out).await
            })
            .method("digest", async move |this, strand, args, out| {
                unpack!(strand, args =>);
                Self::digest(strand, this, out).await
            })
            .method("finalize", async move |this, strand, args, out| {
                unpack!(strand, args =>);
                Self::finalize(strand, this, out).await
            });
        // A write takes all of it, so `write_some` is `write`.
        for name in ["write", "write_some"] {
            builder = builder.method(name, async move |this, strand, args, out| {
                let mut pieces = Vec::new();
                for arg in args {
                    match arg {
                        Arg::Pos(piece) => pieces.push(Piece::expect(strand, &piece)?),
                        Arg::Key(key, _) => return Err(Error::unexpected_key(strand, key)),
                    }
                }
                let total = Self::write(strand, this, &pieces).await?;
                strand.store(out, total);
                Ok(())
            });
        }
        builder
    }
}

/// Hashes all of `value`: a `Str`, a `Bin`, or a byte I/O provider to read to its end.
async fn one_shot<'v, 's>(
    strand: &mut Strand<'v, 's>,
    make: MakeAlgorithm,
    value: Slot<'v, '_>,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let mut hasher = make().map_err(|e| e.into_error(strand))?;
    if let Some(piece) = Piece::new(strand, &value) {
        let bytes = piece.bytes();
        if bytes.len() <= BYTE_STREAM_CHUNK_SIZE {
            hasher.absorb(bytes).map_err(|e| e.into_error(strand))?;
            let digest = hasher
                .finish_consuming()
                .map_err(|e| e.into_error(strand))?;
            strand.store(out, digest.as_ref());
            return Ok(());
        }
        let mut hashing = Hashing::new(hasher);
        hashing
            .push(bytes)
            .await
            .map_err(|e| e.into_error(strand))?;
        let digest = hashing
            .finish_consuming()
            .await
            .map_err(|e| e.into_error(strand))?;
        strand.store(out, digest.as_ref());
        return Ok(());
    }
    let mut hashing = Hashing::new(hasher);
    let handle = io::get(strand, &value, |strand, caps| {
        if !caps.contains(IoCaps::READ) {
            return Err(Error::value(strand, "data must be readable"));
        }
        Ok(())
    })
    .map_err(|err| {
        if err.kind() == ErrorKind::Unsupported {
            Error::type_error(strand, "expected `Str`, `Bin`, or a byte I/O provider")
        } else {
            err
        }
    })?;
    let mut reader = handle.into_read().expect("data is readable");
    loop {
        // Hashes a full buffer while the reads below fill the other one.
        poll_fn(|cx| hashing.poll_room(cx))
            .await
            .map_err(|e| e.into_error(strand))?;
        let space = hashing.buf.space(BYTE_STREAM_CHUNK_SIZE);
        let read = reader.read(space).await.into_do_io(strand)?;
        if read == 0 {
            break;
        }
        hashing.buf.len += read;
    }
    let digest = hashing
        .finish_consuming()
        .await
        .map_err(|e| e.into_error(strand))?;
    strand.store(out, digest.as_ref());
    Ok(())
}

fn build_type<'v>(
    builder: &mut Register<'v>,
    state: Type<'v, DigestState>,
    name: &'static str,
    make: MakeAlgorithm,
) -> Type<'v, Digestible> {
    builder
        .build_type::<Digestible>((), AlgorithmSpec { name, make })
        .nominal_supertype(state)
        .build()
}

pub(crate) fn configure_vm<'v>(builder: &mut Register<'v>) {
    let state = builder.register_type::<DigestState>();
    let blake3 = build_type(builder, state, "Blake3", make_blake3);
    let md5 = build_type(builder, state, "Md5", make_md5);
    let sha1 = build_type(builder, state, "Sha1", make_sha1);
    let sha256 = build_type(builder, state, "Sha256", make_sha256);
    let sha512 = build_type(builder, state, "Sha512", make_sha512);

    builder
        .module("digest")
        .value("State", state)
        .value("Blake3", blake3)
        .value("Md5", md5)
        .value("Sha1", sha1)
        .value("Sha256", sha256)
        .value("Sha512", sha512)
        .function("blake3", async move |strand, args, out| {
            unpack!(strand, args => value);
            one_shot(strand, make_blake3, value, out).await
        })
        .function("md5", async move |strand, args, out| {
            unpack!(strand, args => value);
            one_shot(strand, make_md5, value, out).await
        })
        .function("sha1", async move |strand, args, out| {
            unpack!(strand, args => value);
            one_shot(strand, make_sha1, value, out).await
        })
        .function("sha256", async move |strand, args, out| {
            unpack!(strand, args => value);
            one_shot(strand, make_sha256, value, out).await
        })
        .function("sha512", async move |strand, args, out| {
            unpack!(strand, args => value);
            one_shot(strand, make_sha512, value, out).await
        })
        .commit();
}
