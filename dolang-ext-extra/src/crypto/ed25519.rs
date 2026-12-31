use std::hash::{Hash, Hasher};

use dolang::runtime::{
    AllocExt, Args, Error, Instance, Object, Result, Slot, State, Strand, Type, Value,
    object::{TypeBuilder, fmt},
    unpack,
    value::{View, fmt::Format},
    with_instance,
};
use subtle::ConstantTimeEq;
use zeroize::Zeroize;

use crate::{
    crypto::global::{Global, Tag},
    crypto_backend::ed25519::{InnerPrivateKey, InnerPublicKey},
};

/// The 8 canonically encoded small-order (8-torsion) points on Ed25519.
///
/// Several backends (`SubtleCrypto` in Chromium/BoringSSL, OpenSSL's default
/// RFC 8032 verifier, and others) do not reject small-order `A` or `R` points,
/// so we reject them uniformly here before delegating to the backend.
const SMALL_ORDER_POINTS: [[u8; 32]; 8] = [
    // (0, 1) — order 1 (identity)
    [
        0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00,
    ],
    // (0, -1) — order 2
    [
        0xec, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, 0x7f,
    ],
    // (sqrt(-1), 0) — order 4
    [
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00,
    ],
    // (-sqrt(-1), 0) — order 4
    [
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x80,
    ],
    // order 8
    [
        0x26, 0xe8, 0x95, 0x8f, 0xc2, 0xb2, 0x27, 0xb0, 0x45, 0xc3, 0xf4, 0x89, 0xf2, 0xef, 0x98,
        0xf0, 0xd5, 0xdf, 0xac, 0x05, 0xd3, 0xc6, 0x33, 0x39, 0xb1, 0x38, 0x02, 0x88, 0x6d, 0x53,
        0xfc, 0x05,
    ],
    // order 8
    [
        0x26, 0xe8, 0x95, 0x8f, 0xc2, 0xb2, 0x27, 0xb0, 0x45, 0xc3, 0xf4, 0x89, 0xf2, 0xef, 0x98,
        0xf0, 0xd5, 0xdf, 0xac, 0x05, 0xd3, 0xc6, 0x33, 0x39, 0xb1, 0x38, 0x02, 0x88, 0x6d, 0x53,
        0xfc, 0x85,
    ],
    // order 8
    [
        0xc7, 0x17, 0x6a, 0x70, 0x3d, 0x4d, 0xd8, 0x4f, 0xba, 0x3c, 0x0b, 0x76, 0x0d, 0x10, 0x67,
        0x0f, 0x2a, 0x20, 0x53, 0xfa, 0x2c, 0x39, 0xcc, 0xc6, 0x4e, 0xc7, 0xfd, 0x77, 0x92, 0xac,
        0x03, 0x7a,
    ],
    // order 8
    [
        0xc7, 0x17, 0x6a, 0x70, 0x3d, 0x4d, 0xd8, 0x4f, 0xba, 0x3c, 0x0b, 0x76, 0x0d, 0x10, 0x67,
        0x0f, 0x2a, 0x20, 0x53, 0xfa, 0x2c, 0x39, 0xcc, 0xc6, 0x4e, 0xc7, 0xfd, 0x77, 0x92, 0xac,
        0x03, 0xfa,
    ],
];

fn is_small_order(point: &[u8]) -> bool {
    SMALL_ORDER_POINTS.iter().any(|p| p.as_slice() == point)
}

pub(crate) struct PublicKey;

pub(crate) struct PublicKeyAnnex<'v> {
    inner: InnerPublicKey,
    global: State<'v, Global<'v>>,
}

pub(crate) struct PrivateKey;

pub(crate) struct PrivateKeyAnnex<'v> {
    inner: InnerPrivateKey,
    global: State<'v, Global<'v>>,
}

fn check_raw_format<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, Global<'v>>,
    format: Option<&Value<'v>>,
) -> Result<'v, 's, ()> {
    let Some(format) = format else {
        return Ok(());
    };
    match format.view(strand.vm()) {
        View::Sym(sym) if sym == global.syms.raw => Ok(()),
        View::Sym(_) => Err(Error::value(strand, "format: expected :RAW:")),
        _ => Err(Error::type_error(strand, "format: expected Sym")),
    }
}

fn bin_bytes<'v, 's>(strand: &mut Strand<'v, 's>, value: &Value<'v>) -> Result<'v, 's, Vec<u8>> {
    match value.view(strand.vm()) {
        View::Bin(bin) => Ok(bin.to_vec()),
        _ => Err(Error::type_error(strand, "expected Bin")),
    }
}

fn create_public_key<'v, 'a>(
    global: State<'v, Global<'v>>,
    strand: &mut Strand<'v, '_>,
    inner: InnerPublicKey,
    out: Slot<'v, 'a>,
) {
    global.types.ed25519_public_key.create_with_annex(
        strand,
        PublicKey,
        PublicKeyAnnex { inner, global },
        out,
    );
}

fn create_private_key<'v, 'a>(
    global: State<'v, Global<'v>>,
    strand: &mut Strand<'v, '_>,
    inner: InnerPrivateKey,
    out: Slot<'v, 'a>,
) {
    global.types.ed25519_private_key.create_with_annex(
        strand,
        PrivateKey,
        PrivateKeyAnnex { inner, global },
        out,
    );
}

fn format_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

impl<'v> Object<'v> for PublicKey {
    const NAME: &'v str = "PublicKey";
    const MODULE: &'v str = "crypto.ed25519";
    type Annex = PublicKeyAnnex<'v>;
    type Type = ();
    type TypeAnnex = ();

    async fn new<'a, 's>(
        _this: Type<'v, Self>,
        strand: &'a mut Strand<'v, 's>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let global = strand.state::<Tag>();
        let format_sym = global.syms.format;
        unpack!(strand, args => data, ?format_sym: format);
        check_raw_format(strand, global, format.as_deref())?;
        let bytes = bin_bytes(strand, &data)?;
        let arr: [u8; 32] = bytes
            .try_into()
            .map_err(|_| Error::data(strand, "Ed25519 public key must be exactly 32 bytes"))?;
        let inner = InnerPublicKey::from_bytes(strand, arr).await?;
        create_public_key(global, strand, inner, out);
        Ok(())
    }

    fn display<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        fmt!(
            strand,
            w,
            "<crypto.ed25519.PublicKey {}>",
            format_hex(this.annex().inner.as_bytes())
        )
    }

    fn debug<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        Self::display(this, strand, w)
    }

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .method("to_bin", async move |this, strand, args, out| {
                let global = this.annex().global;
                let format_sym = global.syms.format;
                unpack!(strand, args => ?format_sym: format);
                check_raw_format(strand, global, format.as_deref())?;
                strand.store(out, this.annex().inner.as_bytes().as_slice());
                Ok(())
            })
            .method("verify", async move |this, strand, args, out| {
                unpack!(strand, args => message, signature);
                match message.view(strand.vm()) {
                    View::Str(_) | View::Bin(_) => {}
                    _ => return Err(Error::type_error(strand, "expected Str or Bin")),
                }
                let sig_bytes = bin_bytes(strand, &signature)?;
                let sig_arr: [u8; 64] = sig_bytes.try_into().map_err(|_| {
                    Error::data(strand, "Ed25519 signature must be exactly 64 bytes")
                })?;
                if is_small_order(this.annex().inner.as_bytes()) || is_small_order(&sig_arr[..32]) {
                    strand.store(out, false);
                    return Ok(());
                }
                let valid = this.annex().inner.verify(strand, &message, sig_arr).await?;
                strand.store(out, valid);
                Ok(())
            })
    }

    fn eq<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
    ) -> Result<'v, 's, bool> {
        if let Some(other) = this.annex().global.types.ed25519_public_key.cast(other) {
            Ok(with_instance!(strand, other, |other| {
                bool::from(
                    this.annex()
                        .inner
                        .as_bytes()
                        .ct_eq(other.annex().inner.as_bytes()),
                )
            }))
        } else {
            Err(Error::unsupported(strand, "`==`"))
        }
    }

    fn hash<'a, 's>(
        this: Instance<'v, 'a, Self>,
        _strand: &'a mut Strand<'v, 's>,
        hasher: &mut impl Hasher,
    ) -> Result<'v, 's, ()> {
        this.annex().inner.as_bytes().hash(hasher);
        Ok(())
    }
}

impl<'v> Object<'v> for PrivateKey {
    const NAME: &'v str = "PrivateKey";
    const MODULE: &'v str = "crypto.ed25519";
    type Annex = PrivateKeyAnnex<'v>;
    type Type = ();
    type TypeAnnex = ();

    async fn new<'a, 's>(
        _this: Type<'v, Self>,
        strand: &'a mut Strand<'v, 's>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let global = strand.state::<Tag>();
        let format_sym = global.syms.format;
        unpack!(strand, args => data, ?format_sym: format);
        check_raw_format(strand, global, format.as_deref())?;
        let mut bytes = bin_bytes(strand, &data)?;
        if bytes.len() != 32 {
            bytes.zeroize();
            return Err(Error::data(
                strand,
                "Ed25519 private key must be exactly 32 bytes",
            ));
        }
        let mut seed = [0u8; 32];
        seed.copy_from_slice(&bytes);
        bytes.zeroize();
        let inner = InnerPrivateKey::from_seed(strand, &mut seed).await;
        seed.zeroize();
        create_private_key(global, strand, inner?, out);
        Ok(())
    }

    fn display<'a, 's>(
        _this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        fmt!(strand, w, "<crypto.ed25519.PrivateKey>")
    }

    fn debug<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        Self::display(this, strand, w)
    }

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .type_method("generate", async move |_this, strand, args, out| {
                unpack!(strand, args =>);
                let inner = InnerPrivateKey::generate(strand).await?;
                let global = strand.state::<Tag>();
                create_private_key(global, strand, inner, out);
                Ok(())
            })
            .method("public_key", async move |this, strand, args, out| {
                unpack!(strand, args =>);
                let global = this.annex().global;
                let pub_key = this.annex().inner.public_key();
                create_public_key(global, strand, pub_key, out);
                Ok(())
            })
            .method("sign", async move |this, strand, args, out| {
                unpack!(strand, args => message);
                let sig = this.annex().inner.sign(strand, &message).await?;
                strand.store(out, sig.as_slice());
                Ok(())
            })
            .method("to_bin", async move |this, strand, args, out| {
                let global = this.annex().global;
                let format_sym = global.syms.format;
                unpack!(strand, args => ?format_sym: format);
                check_raw_format(strand, global, format.as_deref())?;
                strand.store(out, this.annex().inner.as_bytes().as_slice());
                Ok(())
            })
    }

    fn eq<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
    ) -> Result<'v, 's, bool> {
        if let Some(other) = this.annex().global.types.ed25519_private_key.cast(other) {
            Ok(with_instance!(strand, other, |other| {
                bool::from(
                    this.annex()
                        .inner
                        .as_bytes()
                        .ct_eq(other.annex().inner.as_bytes()),
                )
            }))
        } else {
            Err(Error::unsupported(strand, "`==`"))
        }
    }

    fn hash<'a, 's>(
        this: Instance<'v, 'a, Self>,
        _strand: &'a mut Strand<'v, 's>,
        hasher: &mut impl Hasher,
    ) -> Result<'v, 's, ()> {
        // Hash the deterministically derived public key (with domain separation)
        // so equal private keys have equal hashes without exposing secret bytes
        // to the non-cryptographic hasher.
        b"crypto.ed25519.PrivateKey".hash(hasher);
        this.annex().inner.public_key_bytes().hash(hasher);
        Ok(())
    }
}
