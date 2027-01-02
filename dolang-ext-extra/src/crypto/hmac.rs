#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
use std::{
    future::{Future, poll_fn},
    mem,
    task::ready,
};
use std::{
    io as std_io,
    pin::Pin,
    slice,
    task::{Context, Poll},
};

use dolang::runtime::{
    AllocExt, Arg, Args, BYTE_STREAM_CHUNK_SIZE, Error, Instance, Object, Result, Slot, Strand,
    Type,
    error::ErrorKind,
    io::{self, ByteHandle, ByteIo, IntoByteIo, IoCaps, IoResultExt as _, Shared},
    object::{Request, TypeBuilder, fmt},
    unpack,
    value::{PinBin, PinStr, TypeObject, View, fmt::Format},
    vm::Register,
};
use futures::io::{AsyncReadExt as _, AsyncWrite};
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
use subtle::ConstantTimeEq;
use zeroize::Zeroize;

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
use crate::crypto_backend::offload::{BackendError, BackendResult, offload, should_offload_bytes};
use crate::{crypto::module::as_secret_bytes, crypto_backend::hmac::InnerHmac};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HmacHash {
    Sha1,
    Sha256,
    Sha384,
    Sha512,
}

impl HmacHash {
    pub(crate) const fn output_len(self) -> usize {
        match self {
            Self::Sha1 => 20,
            Self::Sha256 => 32,
            Self::Sha384 => 48,
            Self::Sha512 => 64,
        }
    }

    pub(crate) const fn block_size(self) -> usize {
        match self {
            Self::Sha1 | Self::Sha256 => 64,
            Self::Sha384 | Self::Sha512 => 128,
        }
    }
}

/// Fixed-capacity buffer for a finished MAC (up to SHA-512's 64 bytes).
pub(crate) struct MacBytes {
    buf: [u8; 64],
    len: u8,
}

impl MacBytes {
    pub(crate) fn new(bytes: &[u8]) -> Self {
        let mut buf = [0u8; 64];
        buf[..bytes.len()].copy_from_slice(bytes);
        Self {
            buf,
            len: bytes.len() as u8,
        }
    }
}

impl Drop for MacBytes {
    fn drop(&mut self) {
        self.buf.zeroize();
    }
}

impl AsRef<[u8]> for MacBytes {
    fn as_ref(&self) -> &[u8] {
        &self.buf[..usize::from(self.len)]
    }
}

pub(crate) struct HmacSpec {
    name: &'static str,
    hash: HmacHash,
}

/// The bytes of a `Str` or `Bin`.
enum Piece<'v> {
    Str(PinStr<'v>),
    Bin(PinBin<'v>),
}

impl<'v> Piece<'v> {
    fn new(strand: &mut Strand<'v, '_>, value: &Slot<'v, '_>) -> Option<Self> {
        match value.view(strand.vm()) {
            View::Str(s) => Some(Self::Str(s.pin())),
            View::Bin(b) => Some(Self::Bin(b.pin())),
            _ => None,
        }
    }

    fn expect<'s>(strand: &mut Strand<'v, 's>, value: &Slot<'v, '_>) -> Result<'v, 's, Self> {
        Self::new(strand, value).ok_or_else(|| Error::type_error(strand, "expected Str or Bin"))
    }

    fn bytes(&self) -> &[u8] {
        match self {
            Self::Str(s) => s.as_bytes(),
            Self::Bin(b) => b,
        }
    }
}

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
mod writer {
    use super::*;

    /// Up to [`BYTE_STREAM_CHUNK_SIZE`] bytes. Storage grows as needed and is
    /// reused across chunks, matching `digest::module::Buffer`.
    #[derive(Default)]
    pub(super) struct Buffer {
        data: Vec<u8>,
        pub(super) len: usize,
    }

    impl Buffer {
        fn bytes(&self) -> &[u8] {
            &self.data[..self.len]
        }

        fn is_full(&self) -> bool {
            self.len == BYTE_STREAM_CHUNK_SIZE
        }

        pub(super) fn space(&mut self, want: usize) -> &mut [u8] {
            let end = self.len.saturating_add(want).min(BYTE_STREAM_CHUNK_SIZE);
            if end > self.data.len() {
                let grown = end.max(self.data.len() * 2).min(BYTE_STREAM_CHUNK_SIZE);
                self.data.resize(grown, 0);
            }
            &mut self.data[self.len..end]
        }

        pub(super) fn extend(&mut self, bytes: &[u8]) -> usize {
            let space = self.space(bytes.len());
            let n = space.len();
            space.copy_from_slice(&bytes[..n]);
            self.len += n;
            n
        }
    }

    type Task = Pin<Box<dyn Future<Output = BackendResult<(InnerHmac, Buffer)>> + Send>>;

    enum Stage {
        Idle(InnerHmac),
        Busy(Task),
        Empty,
    }

    fn offload_chunk(
        mut inner: InnerHmac,
        buf: Buffer,
    ) -> std::result::Result<Task, (InnerHmac, Buffer)> {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return Err((inner, buf));
        };
        let task = runtime.spawn_blocking(move || {
            inner.update_raw(buf.bytes())?;
            Ok((inner, buf))
        });
        Ok(Box::pin(async move {
            match task.await {
                Ok(res) => res,
                Err(err) if err.is_panic() => std::panic::resume_unwind(err.into_panic()),
                Err(_) => Err(BackendError::runtime("crypto blocking task cancelled")),
            }
        }))
    }

    /// Double-buffered HMAC writer that offloads full 64 KiB chunks to the
    /// blocking pool while the next chunk fills.
    pub(super) struct HmacWriter {
        stage: Stage,
        pub(super) buf: Buffer,
        spare: Buffer,
    }

    impl HmacWriter {
        pub(super) fn new(inner: InnerHmac) -> Self {
            Self {
                stage: Stage::Idle(inner),
                buf: Buffer::default(),
                spare: Buffer::default(),
            }
        }

        fn poll_idle(&mut self, cx: &mut Context<'_>) -> Poll<BackendResult<()>> {
            if !matches!(self.stage, Stage::Busy(_)) {
                return Poll::Ready(Ok(()));
            }
            let Stage::Busy(mut task) = mem::replace(&mut self.stage, Stage::Empty) else {
                unreachable!()
            };
            match task.as_mut().poll(cx) {
                Poll::Pending => {
                    self.stage = Stage::Busy(task);
                    Poll::Pending
                }
                Poll::Ready(Ok((inner, mut buf))) => {
                    buf.len = 0;
                    self.spare = buf;
                    self.stage = Stage::Idle(inner);
                    Poll::Ready(Ok(()))
                }
                Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
            }
        }

        pub(super) fn poll_room(&mut self, cx: &mut Context<'_>) -> Poll<BackendResult<()>> {
            if !self.buf.is_full() {
                return Poll::Ready(Ok(()));
            }
            if let Err(err) = ready!(self.poll_idle(cx)) {
                return Poll::Ready(Err(err));
            }
            let Stage::Idle(inner) = mem::replace(&mut self.stage, Stage::Empty) else {
                unreachable!("HMAC state is idle");
            };
            let full = mem::replace(&mut self.buf, mem::take(&mut self.spare));
            match offload_chunk(inner, full) {
                Ok(task) => {
                    self.stage = Stage::Busy(task);
                    Poll::Ready(Ok(()))
                }
                Err((mut inner, mut full)) => {
                    let res = inner.update_raw(full.bytes());
                    full.len = 0;
                    self.spare = full;
                    self.stage = Stage::Idle(inner);
                    Poll::Ready(res)
                }
            }
        }

        fn poll_push(&mut self, cx: &mut Context<'_>, bytes: &[u8]) -> Poll<BackendResult<usize>> {
            if bytes.is_empty() {
                return Poll::Ready(Ok(0));
            }
            if let Err(err) = ready!(self.poll_room(cx)) {
                return Poll::Ready(Err(err));
            }
            let n = self.buf.extend(bytes);
            if self.buf.is_full()
                && matches!(self.stage, Stage::Idle(_))
                && let Err(err) = ready!(self.poll_room(cx))
            {
                return Poll::Ready(Err(err));
            }
            Poll::Ready(Ok(n))
        }

        pub(super) async fn push(&mut self, mut bytes: &[u8]) -> BackendResult<()> {
            while !bytes.is_empty() {
                let n = poll_fn(|cx| self.poll_push(cx, bytes)).await?;
                bytes = &bytes[n..];
            }
            Ok(())
        }

        pub(super) async fn into_inner(mut self) -> BackendResult<InnerHmac> {
            poll_fn(|cx| self.poll_idle(cx)).await?;
            let Stage::Idle(mut inner) = mem::replace(&mut self.stage, Stage::Empty) else {
                unreachable!("HMAC state is idle");
            };
            if self.buf.len > 0 {
                inner.update_raw(self.buf.bytes())?;
                self.buf.len = 0;
            }
            Ok(inner)
        }
    }

    impl AsyncWrite for HmacWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std_io::Result<usize>> {
            self.get_mut()
                .poll_push(cx, buf)
                .map(|res| res.map_err(BackendError::into_io_error))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std_io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std_io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }
}

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
impl AsyncWrite for InnerHmac {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std_io::Result<usize>> {
        let this = self.get_mut();
        match this.update_raw(buf) {
            Ok(()) => Poll::Ready(Ok(buf.len())),
            Err(msg) => Poll::Ready(Err(std_io::Error::other(msg))),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std_io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std_io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
type SharedInner = Shared<writer::HmacWriter>;
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
type SharedInner = Shared<InnerHmac>;

/// Abstract `crypto.hmac.State`.
pub(crate) struct HmacState;

impl<'v> Object<'v> for HmacState {
    const NAME: &'v str = "State";
    const MODULE: &'v str = "crypto.hmac";
    type Annex = ();
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder.supertype(TypeObject::Io)
    }
}

/// Concrete HMAC state instance.
pub(crate) struct HmacInstance {
    inner: SharedInner,
    finalized: bool,
}

impl HmacInstance {
    fn already_finalized<'v, 's>(strand: &mut Strand<'v, 's>) -> Error<'v, 's> {
        Error::state_error(strand, "HMAC state already finalized")
    }

    async fn write_pieces<'v, 's>(
        strand: &mut Strand<'v, 's>,
        this: Instance<'v, '_, Self>,
        pieces: &[Piece<'v>],
    ) -> Result<'v, 's, usize> {
        let total = pieces
            .iter()
            .try_fold(0usize, |acc, p| acc.checked_add(p.bytes().len()))
            .ok_or_else(|| Error::value(strand, "HMAC write total length overflows usize"))?;
        #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
        {
            let mut shared = {
                let state = this.borrow(strand)?;
                if state.finalized {
                    return Err(Self::already_finalized(strand));
                }
                if let Some(mut w) = state.inner.try_lock()
                    && total < BYTE_STREAM_CHUNK_SIZE - w.buf.len
                {
                    for piece in pieces {
                        w.buf.extend(piece.bytes());
                    }
                    return Ok(total);
                }
                state.inner.clone()
            };
            let mut w = shared
                .lock()
                .await
                .map_err(|_| Self::already_finalized(strand))?;
            for piece in pieces {
                w.push(piece.bytes())
                    .await
                    .map_err(|e| e.into_error(strand))?;
            }
            Ok(total)
        }
        #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
        {
            let mut shared = {
                let state = this.borrow(strand)?;
                if state.finalized {
                    return Err(Self::already_finalized(strand));
                }
                if let Some(mut inner) = state.inner.try_lock() {
                    for piece in pieces {
                        inner
                            .update_raw(piece.bytes())
                            .map_err(|msg| Error::runtime(strand, msg))?;
                    }
                    return Ok(total);
                }
                state.inner.clone()
            };
            let mut inner = shared
                .lock()
                .await
                .map_err(|_| Self::already_finalized(strand))?;
            for piece in pieces {
                inner
                    .update_raw(piece.bytes())
                    .map_err(|msg| Error::runtime(strand, msg))?;
            }
            Ok(total)
        }
    }

    async fn take_inner<'v, 's>(
        strand: &mut Strand<'v, 's>,
        this: Instance<'v, '_, Self>,
    ) -> Result<'v, 's, InnerHmac> {
        let mut shared = {
            let mut state = this.borrow_mut(strand)?;
            if state.finalized {
                return Err(Self::already_finalized(strand));
            }
            state.finalized = true;
            state.inner.clone()
        };
        let closed = shared
            .close()
            .await
            .ok_or_else(|| Self::already_finalized(strand))?;
        #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
        {
            closed.into_inner().await.map_err(|e| e.into_error(strand))
        }
        #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
        {
            Ok(closed)
        }
    }
}

struct Lend<'a>(&'a SharedInner);

impl<'v> IntoByteIo<'v> for Lend<'_> {
    fn caps<'s>(&mut self, _strand: &mut Strand<'v, 's>) -> Result<'v, 's, IoCaps> {
        Ok(IoCaps::WRITE)
    }

    fn get<'s>(&mut self, _strand: &mut Strand<'v, 's>) -> Result<'v, 's, ByteHandle> {
        Ok(ByteHandle::write(self.0.clone()))
    }
}

impl<'v> Object<'v> for HmacInstance {
    const NAME: &'v str = "State";
    const MODULE: &'v str = "crypto.hmac";
    type Annex = ();
    type Type = ();
    type TypeAnnex = HmacSpec;

    async fn new<'a, 's>(
        this: Type<'v, Self>,
        strand: &'a mut Strand<'v, 's>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        unpack!(strand, args => key);
        let key_bytes = as_secret_bytes(strand, &key)?;
        let hash = this.annex(strand).hash;
        let zeros = [0u8; 128];
        let effective_key = if key_bytes.is_empty() {
            &zeros[..hash.block_size()]
        } else {
            &key_bytes
        };
        let inner = InnerHmac::new(strand, hash, effective_key).await?;
        #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
        let inner = Shared::new(writer::HmacWriter::new(inner));
        #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
        let inner = Shared::new(inner);
        this.create(
            strand,
            Self {
                inner,
                finalized: false,
            },
            out,
        );
        Ok(())
    }

    fn display<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        let name = this.ty(strand.vm()).annex(strand).name;
        fmt!(strand, w, "<crypto.hmac.{name}>")
    }

    fn debug<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        Self::display(this, strand, w)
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
                Self::write_pieces(strand, this, slice::from_ref(&piece)).await?;
                strand.store(out, this);
                Ok(())
            })
            .method("finalize", async move |this, strand, args, out| {
                unpack!(strand, args =>);
                let inner = Self::take_inner(strand, this).await?;
                let mac = inner.finalize(strand).await?;
                strand.store(out, mac.as_ref());
                Ok(())
            })
            .method("verify", async move |this, strand, args, out| {
                unpack!(strand, args => expected);
                let expected_bytes = match expected.view(strand.vm()) {
                    View::Bin(b) => b.to_vec(),
                    _ => return Err(Error::type_error(strand, "expected Bin")),
                };
                let inner = Self::take_inner(strand, this).await?;
                let valid = inner.verify(strand, &expected_bytes).await?;
                strand.store(out, valid);
                Ok(())
            });
        for name in ["write", "write_some"] {
            builder = builder.method(name, async move |this, strand, args, out| {
                let mut pieces = Vec::new();
                for arg in args {
                    match arg {
                        Arg::Pos(piece) => pieces.push(Piece::expect(strand, &piece)?),
                        Arg::Key(key, _) => return Err(Error::unexpected_key(strand, key)),
                    }
                }
                let total = Self::write_pieces(strand, this, &pieces).await?;
                strand.store(out, total);
                Ok(())
            });
        }
        builder
    }
}

async fn compute_one_shot<'v, 's>(
    strand: &mut Strand<'v, 's>,
    hash: HmacHash,
    key: Slot<'v, '_>,
    data: Slot<'v, '_>,
) -> Result<'v, 's, InnerHmac> {
    let key_bytes = as_secret_bytes(strand, &key)?;
    let zeros = [0u8; 128];
    let effective_key = if key_bytes.is_empty() {
        &zeros[..hash.block_size()]
    } else {
        &key_bytes
    };
    let mut inner = InnerHmac::new(strand, hash, effective_key).await?;
    if let Some(piece) = Piece::new(strand, &data) {
        let bytes = piece.bytes();
        #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
        if should_offload_bytes(bytes.len()) {
            let owned = bytes.to_vec();
            let inner = offload(move || {
                inner.update_raw(&owned)?;
                Ok(inner)
            })
            .await
            .map_err(|e| e.into_error(strand))?;
            return Ok(inner);
        }
        #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
        inner.update_raw(bytes).map_err(|e| e.into_error(strand))?;
        #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
        inner
            .update_raw(bytes)
            .map_err(|msg| Error::runtime(strand, msg))?;
        return Ok(inner);
    }
    let handle = io::get(strand, &data, |strand, caps| {
        if !caps.contains(IoCaps::READ) {
            return Err(Error::value(strand, "data must be readable"));
        }
        Ok(())
    })
    .map_err(|err| {
        if err.kind() == ErrorKind::Unsupported {
            Error::type_error(strand, "expected Str, Bin, or a readable Io")
        } else {
            err
        }
    })?;
    let mut reader = handle.into_read().expect("data is readable");
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    {
        let mut w = writer::HmacWriter::new(inner);
        loop {
            poll_fn(|cx| w.poll_room(cx))
                .await
                .map_err(|e| e.into_error(strand))?;
            let space = w.buf.space(BYTE_STREAM_CHUNK_SIZE);
            let read = reader.read(space).await.into_do_io(strand)?;
            if read == 0 {
                break;
            }
            w.buf.len += read;
        }
        w.into_inner().await.map_err(|e| e.into_error(strand))
    }
    #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
    {
        let mut buf = vec![0u8; BYTE_STREAM_CHUNK_SIZE];
        loop {
            let read = reader.read(&mut buf).await.into_do_io(strand)?;
            if read == 0 {
                break;
            }
            inner
                .update_raw(&buf[..read])
                .map_err(|msg| Error::runtime(strand, msg))?;
        }
        Ok(inner)
    }
}

pub(crate) async fn one_shot_hmac<'v, 's>(
    strand: &mut Strand<'v, 's>,
    hash: HmacHash,
    key: Slot<'v, '_>,
    data: Slot<'v, '_>,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let inner = compute_one_shot(strand, hash, key, data).await?;
    let mac = inner.finalize(strand).await?;
    strand.store(out, mac.as_ref());
    Ok(())
}

pub(crate) async fn one_shot_verify<'v, 's>(
    strand: &mut Strand<'v, 's>,
    hash: HmacHash,
    key: Slot<'v, '_>,
    data: Slot<'v, '_>,
    expected: Slot<'v, '_>,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let expected_bytes = match expected.view(strand.vm()) {
        View::Bin(b) => b.to_vec(),
        _ => return Err(Error::type_error(strand, "expected Bin")),
    };
    let inner = compute_one_shot(strand, hash, key, data).await?;
    let valid = inner.verify(strand, &expected_bytes).await?;
    strand.store(out, valid);
    Ok(())
}

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub(crate) fn ct_eq_mac(actual: &[u8], expected: &[u8]) -> bool {
    bool::from(actual.ct_eq(expected))
}

pub(crate) fn build_type<'v>(
    builder: &mut Register<'v>,
    state: Type<'v, HmacState>,
    name: &'static str,
    hash: HmacHash,
) -> Type<'v, HmacInstance> {
    builder
        .build_type::<HmacInstance>((), HmacSpec { name, hash })
        .nominal_supertype(state)
        .build()
}
