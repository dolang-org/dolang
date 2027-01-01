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
    inner: Shared<InnerHmac>,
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
        shared
            .close()
            .await
            .ok_or_else(|| Self::already_finalized(strand))
    }
}

struct Lend<'a>(&'a Shared<InnerHmac>);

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
        this.create(
            strand,
            Self {
                inner: Shared::new(inner),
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
        inner
            .update_raw(piece.bytes())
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
