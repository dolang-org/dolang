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

/// A hash function's running state.
trait Algorithm: Default + Send + Unpin + 'static {
    const TYPE_NAME: &'static str;

    fn absorb(&mut self, bytes: &[u8]);

    /// The digest of the bytes absorbed so far.
    fn finish(&self) -> impl AsRef<[u8]> + use<Self>;
}

impl Algorithm for blake3::Hasher {
    const TYPE_NAME: &'static str = "Blake3";

    fn absorb(&mut self, bytes: &[u8]) {
        self.update(bytes);
    }

    fn finish(&self) -> impl AsRef<[u8]> + use<> {
        *self.finalize().as_bytes()
    }
}

macro_rules! algorithm {
    ($ty:ty, $name:literal) => {
        impl Algorithm for $ty {
            const TYPE_NAME: &'static str = $name;

            fn absorb(&mut self, bytes: &[u8]) {
                digest::Digest::update(self, bytes);
            }

            fn finish(&self) -> impl AsRef<[u8]> + use<> {
                digest::Digest::finalize(self.clone())
            }
        }
    };
}

algorithm!(md5::Md5, "Md5");
algorithm!(sha1::Sha1, "Sha1");
algorithm!(sha2::Sha256, "Sha256");
algorithm!(sha2::Sha512, "Sha512");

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
enum Stage<T> {
    Idle(T),
    /// A blocking task is absorbing a buffer, and returns both. The task is kept here rather
    /// than in the operation that started it, so that dropping the operation loses nothing.
    Busy(Task<T>),
}

type Task<T> = Pin<Box<dyn Future<Output = (T, Buffer)> + Send>>;

/// Starts absorbing `buf` into `hasher` on the blocking pool, or hands them back if there is
/// no tokio runtime.
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
fn offload<T: Algorithm>(mut hasher: T, buf: Buffer) -> std::result::Result<Task<T>, (T, Buffer)> {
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
fn offload<T: Algorithm>(hasher: T, buf: Buffer) -> std::result::Result<Task<T>, (T, Buffer)> {
    Err((hasher, buf))
}

/// A writer that hashes what it is given.
struct Hashing<T> {
    stage: Stage<T>,
    /// The bytes that follow those the hasher has been given.
    buf: Buffer,
    /// The storage of the last buffer hashed.
    spare: Buffer,
}

impl<T: Algorithm> Hashing<T> {
    fn new() -> Self {
        Self {
            stage: Stage::Idle(T::default()),
            buf: Buffer::default(),
            spare: Buffer::default(),
        }
    }

    /// Waits for the blocking task, if there is one, and returns the hasher.
    fn poll_idle(&mut self, cx: &mut Context<'_>) -> Poll<&mut T> {
        if let Stage::Busy(task) = &mut self.stage {
            let (hasher, mut buf) = ready!(task.as_mut().poll(cx));
            buf.len = 0;
            self.spare = buf;
            self.stage = Stage::Idle(hasher);
        }
        match &mut self.stage {
            Stage::Idle(hasher) => Poll::Ready(hasher),
            Stage::Busy(_) => unreachable!("the task is done"),
        }
    }

    /// Waits until the buffer has room, starting to hash it if it is full.
    ///
    /// Without a tokio runtime, a full buffer is hashed inline.
    fn poll_room(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        if !self.buf.is_full() {
            return Poll::Ready(());
        }
        let hasher = mem::take(ready!(self.poll_idle(cx)));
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
    fn drain(&mut self) -> Option<&T> {
        match &mut self.stage {
            Stage::Idle(hasher) => {
                hasher.absorb(self.buf.bytes());
                self.buf.len = 0;
                Some(hasher)
            }
            Stage::Busy(_) => None,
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
    async fn finish(&mut self) -> impl AsRef<[u8]> + use<T> {
        poll_fn(|cx| self.poll_idle(cx).map(|_| ())).await;
        self.drain().expect("the hasher is idle").finish()
    }
}

impl<T: Algorithm> AsyncWrite for Hashing<T> {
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
struct Digestible<T>(Shared<Hashing<T>>);

impl<T: Algorithm> Digestible<T> {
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
                .and_then(|mut hashing| hashing.drain().map(T::finish));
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
struct Lend<'a, T>(&'a Shared<Hashing<T>>);

impl<'v, T: Algorithm> IntoByteIo<'v> for Lend<'_, T> {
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

impl<'v, T: Algorithm> Object<'v> for Digestible<T> {
    const NAME: &'v str = T::TYPE_NAME;
    const MODULE: &'v str = "digest";
    type Annex = ();
    type Type = ();
    type TypeAnnex = ();

    async fn new<'a, 's>(
        this: Type<'v, Self>,
        strand: &'a mut Strand<'v, 's>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        unpack!(strand, args =>);
        this.create(strand, Self(Shared::new(Hashing::new())), out);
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
        let mut builder = builder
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
async fn one_shot<'v, 's, T: Algorithm>(
    strand: &mut Strand<'v, 's>,
    value: Slot<'v, '_>,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let mut hashing = Hashing::<T>::new();
    if let Some(piece) = Piece::new(strand, &value) {
        let bytes = piece.bytes();
        if bytes.len() <= BYTE_STREAM_CHUNK_SIZE {
            let mut hasher = T::default();
            hasher.absorb(bytes);
            strand.store(out, hasher.finish().as_ref());
            return Ok(());
        }
        hashing.push(bytes).await;
    } else {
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
    }
    let digest = hashing.finish().await;
    strand.store(out, digest.as_ref());
    Ok(())
}

fn build_type<'v, T: Algorithm>(
    builder: &mut Register<'v>,
    state: Type<'v, DigestState>,
) -> Type<'v, Digestible<T>> {
    builder
        .build_type::<Digestible<T>>((), ())
        .nominal_supertype(state)
        .build()
}

pub(crate) fn configure_vm<'v>(builder: &mut Register<'v>) {
    let state = builder.register_type::<DigestState>();
    let blake3 = build_type::<blake3::Hasher>(builder, state);
    let md5 = build_type::<md5::Md5>(builder, state);
    let sha1 = build_type::<sha1::Sha1>(builder, state);
    let sha256 = build_type::<sha2::Sha256>(builder, state);
    let sha512 = build_type::<sha2::Sha512>(builder, state);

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
            one_shot::<blake3::Hasher>(strand, value, out).await
        })
        .function("md5", async move |strand, args, out| {
            unpack!(strand, args => value);
            one_shot::<md5::Md5>(strand, value, out).await
        })
        .function("sha1", async move |strand, args, out| {
            unpack!(strand, args => value);
            one_shot::<sha1::Sha1>(strand, value, out).await
        })
        .function("sha256", async move |strand, args, out| {
            unpack!(strand, args => value);
            one_shot::<sha2::Sha256>(strand, value, out).await
        })
        .function("sha512", async move |strand, args, out| {
            unpack!(strand, args => value);
            one_shot::<sha2::Sha512>(strand, value, out).await
        })
        .commit();
}
