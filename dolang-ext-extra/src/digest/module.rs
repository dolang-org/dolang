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

/// Fixed-capacity buffer for a finished digest (up to SHA-512's 64 bytes).
struct DigestBytes {
    buf: [u8; 64],
    len: u8,
}

impl DigestBytes {
    fn new(bytes: &[u8]) -> Self {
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

/// A hash function's running state.
trait Algorithm: Send + Unpin + 'static {
    fn absorb(&mut self, bytes: &[u8]);

    /// The digest of the bytes absorbed so far.
    fn finish(&self) -> DigestBytes;
}

impl Algorithm for blake3::Hasher {
    fn absorb(&mut self, bytes: &[u8]) {
        self.update(bytes);
    }

    fn finish(&self) -> DigestBytes {
        DigestBytes::new(self.finalize().as_bytes())
    }
}

macro_rules! algorithm {
    ($ty:ty) => {
        impl Algorithm for $ty {
            fn absorb(&mut self, bytes: &[u8]) {
                digest::Digest::update(self, bytes);
            }

            fn finish(&self) -> DigestBytes {
                DigestBytes::new(&digest::Digest::finalize(self.clone()))
            }
        }
    };
}

algorithm!(md5::Md5);
algorithm!(sha1::Sha1);
algorithm!(sha2::Sha256);
algorithm!(sha2::Sha512);

fn make_algorithm<T: Algorithm + Default>() -> Box<dyn Algorithm> {
    Box::new(T::default())
}

struct AlgorithmSpec {
    name: &'static str,
    make: fn() -> Box<dyn Algorithm>,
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
    /// A blocking task is absorbing a buffer, and returns both. The task is kept here rather
    /// than in the operation that started it, so that dropping the operation loses nothing.
    Busy(Task),
    /// Transient state while moving the hasher into a blocking task.
    Empty,
}

type Task = Pin<Box<dyn Future<Output = (Box<dyn Algorithm>, Buffer)> + Send>>;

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
        hasher.absorb(buf.bytes());
        (hasher, buf)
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
    fn poll_idle(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        if let Stage::Busy(task) = &mut self.stage {
            let (hasher, mut buf) = ready!(task.as_mut().poll(cx));
            buf.len = 0;
            self.spare = buf;
            self.stage = Stage::Idle(hasher);
        }
        Poll::Ready(())
    }

    /// Waits until the buffer has room, starting to hash it if it is full.
    ///
    /// Without a tokio runtime, a full buffer is hashed inline.
    fn poll_room(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        if !self.buf.is_full() {
            return Poll::Ready(());
        }
        ready!(self.poll_idle(cx));
        let Stage::Idle(hasher) = mem::replace(&mut self.stage, Stage::Empty) else {
            unreachable!("the hasher is idle");
        };
        let full = mem::replace(&mut self.buf, mem::take(&mut self.spare));
        match offload(hasher, full) {
            Ok(task) => self.stage = Stage::Busy(task),
            Err((hasher, full)) => {
                self.stage = Stage::Idle(hasher);
                self.spare = mem::replace(&mut self.buf, full);
                self.drain();
            }
        }
        Poll::Ready(())
    }

    /// Hashes the buffer inline and returns the hasher, or `None` if a task has it.
    fn drain(&mut self) -> Option<&dyn Algorithm> {
        match &mut self.stage {
            Stage::Idle(hasher) => {
                hasher.absorb(self.buf.bytes());
                self.buf.len = 0;
                Some(&**hasher)
            }
            Stage::Busy(_) | Stage::Empty => None,
        }
    }

    /// Takes some of `bytes`, at least one unless it is empty.
    fn poll_push(&mut self, cx: &mut Context<'_>, bytes: &[u8]) -> Poll<usize> {
        if bytes.is_empty() {
            return Poll::Ready(0);
        }
        ready!(self.poll_room(cx));
        let n = self.buf.extend(bytes);
        // Starts on a full buffer now if the hasher is free. Otherwise the next write waits.
        let _ = self.poll_room(cx);
        Poll::Ready(n)
    }

    async fn push(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            let n = poll_fn(|cx| self.poll_push(cx, bytes)).await;
            bytes = &bytes[n..];
        }
    }

    /// Waits for everything written so far to be hashed, and returns the digest.
    async fn finish(&mut self) -> DigestBytes {
        poll_fn(|cx| self.poll_idle(cx)).await;
        self.drain().expect("the hasher is idle").finish()
    }
}

impl AsyncWrite for Hashing {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std_io::Result<usize>> {
        self.get_mut().poll_push(cx, buf).map(Ok)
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
struct Digestible(Shared<Hashing>);

impl Digestible {
    /// Hashes `pieces` with nothing in between, and returns their total size.
    async fn write<'v, 's>(
        strand: &mut Strand<'v, 's>,
        this: Instance<'v, '_, Self>,
        pieces: &[Piece<'v>],
    ) -> Result<'v, 's, usize> {
        let total = pieces.iter().map(|piece| piece.bytes().len()).sum();
        let mut shared = {
            let state = this.borrow(strand)?;
            // Pieces that don't fill the buffer need no wait.
            if let Some(mut hashing) = state.0.try_lock()
                && total < BYTE_STREAM_CHUNK_SIZE - hashing.buf.len
            {
                for piece in pieces {
                    hashing.buf.extend(piece.bytes());
                }
                return Ok(total);
            }
            state.0.clone()
        };
        let mut hashing = shared.lock().await.into_do_io(strand)?;
        for piece in pieces {
            hashing.push(piece.bytes()).await;
        }
        Ok(total)
    }

    async fn digest<'v, 's>(
        strand: &mut Strand<'v, 's>,
        this: Instance<'v, '_, Self>,
        out: Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        let mut shared = {
            let state = this.borrow(strand)?;
            let digest = state
                .0
                .try_lock()
                .and_then(|mut hashing| hashing.drain().map(Algorithm::finish));
            if let Some(digest) = digest {
                drop(state);
                strand.store(out, digest.as_ref());
                return Ok(());
            }
            state.0.clone()
        };
        let digest = shared.lock().await.into_do_io(strand)?.finish().await;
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
        let hasher = (this.annex(strand).make)();
        this.create(strand, Self(Shared::new(Hashing::new(hasher))), out);
        Ok(())
    }

    fn provide<'a, 's>(
        this: Instance<'v, 'a, Self>,
        request: &mut Request<'v, 's, '_>,
    ) -> Result<'v, 's, ()> {
        if request.wants::<ByteIo>() {
            let state = this.borrow(request)?;
            request.provide::<ByteIo>(&mut Lend(&state.0))?;
        }
        Ok(())
    }

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        let name = builder.type_annex().name;
        let mut builder = builder
            .name(name)
            .supertype(TypeObject::Io)
            .get("writable", |_this, strand, out| {
                strand.store(out, true);
                Ok(())
            })
            .method("update", async move |this, strand, args, out| {
                unpack!(strand, args => data);
                let piece = Piece::expect(strand, &data)?;
                Self::write(strand, this, slice::from_ref(&piece)).await?;
                strand.store(out, this);
                Ok(())
            })
            .method("digest", async move |this, strand, args, out| {
                unpack!(strand, args =>);
                Self::digest(strand, this, out).await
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
    make: fn() -> Box<dyn Algorithm>,
    value: Slot<'v, '_>,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let mut hasher = make();
    if let Some(piece) = Piece::new(strand, &value) {
        let bytes = piece.bytes();
        if bytes.len() <= BYTE_STREAM_CHUNK_SIZE {
            hasher.absorb(bytes);
            strand.store(out, hasher.finish().as_ref());
            return Ok(());
        }
        let mut hashing = Hashing::new(hasher);
        hashing.push(bytes).await;
        let digest = hashing.finish().await;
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
        poll_fn(|cx| hashing.poll_room(cx)).await;
        let space = hashing.buf.space(BYTE_STREAM_CHUNK_SIZE);
        let read = reader.read(space).await.into_do_io(strand)?;
        if read == 0 {
            break;
        }
        hashing.buf.len += read;
    }
    let digest = hashing.finish().await;
    strand.store(out, digest.as_ref());
    Ok(())
}

fn build_type<'v>(
    builder: &mut Register<'v>,
    state: Type<'v, DigestState>,
    name: &'static str,
    make: fn() -> Box<dyn Algorithm>,
) -> Type<'v, Digestible> {
    builder
        .build_type::<Digestible>((), AlgorithmSpec { name, make })
        .nominal_supertype(state)
        .build()
}

pub(crate) fn configure_vm<'v>(builder: &mut Register<'v>) {
    let state = builder.register_type::<DigestState>();
    let blake3 = build_type(builder, state, "Blake3", make_algorithm::<blake3::Hasher>);
    let md5 = build_type(builder, state, "Md5", make_algorithm::<md5::Md5>);
    let sha1 = build_type(builder, state, "Sha1", make_algorithm::<sha1::Sha1>);
    let sha256 = build_type(builder, state, "Sha256", make_algorithm::<sha2::Sha256>);
    let sha512 = build_type(builder, state, "Sha512", make_algorithm::<sha2::Sha512>);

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
            one_shot(strand, make_algorithm::<blake3::Hasher>, value, out).await
        })
        .function("md5", async move |strand, args, out| {
            unpack!(strand, args => value);
            one_shot(strand, make_algorithm::<md5::Md5>, value, out).await
        })
        .function("sha1", async move |strand, args, out| {
            unpack!(strand, args => value);
            one_shot(strand, make_algorithm::<sha1::Sha1>, value, out).await
        })
        .function("sha256", async move |strand, args, out| {
            unpack!(strand, args => value);
            one_shot(strand, make_algorithm::<sha2::Sha256>, value, out).await
        })
        .function("sha512", async move |strand, args, out| {
            unpack!(strand, args => value);
            one_shot(strand, make_algorithm::<sha2::Sha512>, value, out).await
        })
        .commit();
}
