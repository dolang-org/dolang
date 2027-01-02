use std::hash::{Hash, Hasher};

use dolang::runtime::{
    AllocExt, Args, Error, Instance, Object, Result, Slot, State, Strand, Type, Value,
    object::{TypeBuilder, fmt},
    unpack,
    value::{View, fmt::Format},
    with_instance,
};
use subtle::ConstantTimeEq;
use zeroize::{Zeroize, Zeroizing};

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
use crate::{crypto::module::as_bytes_vec, crypto_backend::offload::should_offload_bytes};
use crate::{
    crypto::{
        global::{Global, Tag},
        key_format::{
            KeyFormat, PEM_LABEL_ENCRYPTED_PRIVATE, PEM_LABEL_PRIVATE, PEM_LABEL_PUBLIC,
            bytes_as_utf8, decode_ed25519_pkcs8, decode_ed25519_spki,
            decode_openssh_ed25519_private, decode_openssh_ed25519_public, decode_pem,
            decode_pem_any, decrypt_pkcs8_der, encode_ed25519_pkcs8, encode_ed25519_spki,
            encode_openssh_ed25519_private, encode_openssh_ed25519_public, encode_pem,
            encrypt_pkcs8_der, format_hex, key_input_bytes, parse_export_comment, parse_key_format,
            parse_passphrase, resolve_pkcs8_der,
        },
        module::message_len,
    },
    crypto_backend::{
        ed25519::{InnerPrivateKey, InnerPublicKey},
        offload::KeySlot,
        random_bytes,
    },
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

fn is_non_canonical_or_small_order(point: &[u8]) -> bool {
    if point.len() != 32 {
        return true;
    }
    // Reject non-canonical y >= p = 2^255 - 19 (little-endian: 0xed, 0xff..0xff, 0x7f).
    // Bit 7 of byte 31 is the x sign bit, so mask it off when checking y.
    if (point[31] & 0x7f) == 0x7f && point[1..31] == [0xff; 30] && point[0] >= 0xed {
        return true;
    }
    // Reject non-canonical negative-zero encodings of (0, 1) and (0, -1).
    let neg_zero_1 = point[0] == 0x01 && point[1..31] == [0x00; 30] && point[31] == 0x80;
    let neg_zero_neg1 = point[0] == 0xec && point[1..31] == [0xff; 30] && point[31] == 0xff;
    if neg_zero_1 || neg_zero_neg1 {
        return true;
    }
    SMALL_ORDER_POINTS.iter().any(|p| p.as_slice() == point)
}

pub(crate) struct PublicKey {
    inner: KeySlot<InnerPublicKey>,
}

pub(crate) struct PublicKeyAnnex<'v> {
    global: State<'v, Global<'v>>,
}

pub(crate) struct PrivateKey {
    inner: KeySlot<InnerPrivateKey>,
}

pub(crate) struct PrivateKeyAnnex<'v> {
    global: State<'v, Global<'v>>,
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
        PublicKey {
            inner: KeySlot::new(inner),
        },
        PublicKeyAnnex { global },
        out,
    );
}

pub(crate) async fn create_public_key_from_spki<'v, 'a, 's>(
    global: State<'v, Global<'v>>,
    strand: &'a mut Strand<'v, 's>,
    spki_der: &[u8],
    out: Slot<'v, 'a>,
) -> Result<'v, 's, ()> {
    let arr = decode_ed25519_spki(spki_der).map_err(|e| e.into_error(strand))?;
    let inner = InnerPublicKey::from_bytes(strand, arr).await?;
    create_public_key(global, strand, inner, out);
    Ok(())
}

pub(crate) fn private_spki_der<'v, 's>(
    inst: Instance<'v, '_, PrivateKey>,
    strand: &mut Strand<'v, 's>,
) -> Result<'v, 's, Vec<u8>> {
    let pub_bytes = inst
        .borrow(strand)?
        .inner
        .try_with(strand, |k| k.public_key_bytes())?;
    Ok(encode_ed25519_spki(&pub_bytes))
}

pub(crate) fn public_spki_der<'v, 's>(
    inst: Instance<'v, '_, PublicKey>,
    strand: &mut Strand<'v, 's>,
) -> Result<'v, 's, Vec<u8>> {
    let pub_bytes = inst
        .borrow(strand)?
        .inner
        .try_with(strand, |k| *k.as_bytes())?;
    Ok(encode_ed25519_spki(&pub_bytes))
}

pub(crate) async fn sign_tbs_bytes<'v, 'a, 's>(
    inst: Instance<'v, 'a, PrivateKey>,
    strand: &'a mut Strand<'v, 's>,
    tbs: &[u8],
) -> Result<'v, 's, Vec<u8>> {
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    let sig = {
        let guard = inst.borrow(strand)?;
        guard
            .inner
            .try_with(strand, |k| k.sign_bytes(tbs))?
            .map_err(|e| e.into_error(strand))?
    };
    #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
    let sig = {
        let guard = inst.borrow(strand)?;
        guard.inner.get().sign_bytes(strand, tbs).await?
    };
    Ok(sig.to_vec())
}

pub(crate) async fn verify_spki_signature<'v, 's>(
    strand: &mut Strand<'v, 's>,
    spki_der: &[u8],
    tbs: &[u8],
    sig: &[u8],
) -> Result<'v, 's, bool> {
    let Ok(pub_bytes) = decode_ed25519_spki(spki_der) else {
        return Ok(false);
    };
    let Ok(sig_arr): std::result::Result<[u8; 64], _> = sig.try_into() else {
        return Ok(false);
    };
    if is_non_canonical_or_small_order(&pub_bytes)
        || is_non_canonical_or_small_order(&sig_arr[..32])
    {
        return Ok(false);
    }
    let key = InnerPublicKey::from_bytes(strand, pub_bytes).await?;
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    {
        key.verify_bytes(tbs, sig_arr)
            .map_err(|e| e.into_error(strand))
    }
    #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
    {
        key.verify_bytes(strand, tbs, sig_arr).await
    }
}

fn create_private_key<'v, 'a>(
    global: State<'v, Global<'v>>,
    strand: &mut Strand<'v, '_>,
    inner: InnerPrivateKey,
    out: Slot<'v, 'a>,
) {
    global.types.ed25519_private_key.create_with_annex(
        strand,
        PrivateKey {
            inner: KeySlot::new(inner),
        },
        PrivateKeyAnnex { global },
        out,
    );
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
        let format = parse_key_format(strand, global, format.as_deref(), KeyFormat::Raw)?;
        let bytes = key_input_bytes(strand, &data, format)?;
        let arr: [u8; 32] = match format {
            KeyFormat::Raw => bytes
                .as_slice()
                .try_into()
                .map_err(|_| Error::data(strand, "Ed25519 public key must be exactly 32 bytes"))?,
            KeyFormat::Der => decode_ed25519_spki(&bytes).map_err(|e| e.into_error(strand))?,
            KeyFormat::Pem => {
                let text = bytes_as_utf8(strand, &bytes)?;
                let der = decode_pem(text, PEM_LABEL_PUBLIC).map_err(|e| e.into_error(strand))?;
                decode_ed25519_spki(&der).map_err(|e| e.into_error(strand))?
            }
            KeyFormat::Openssh => {
                let text = bytes_as_utf8(strand, &bytes)?;
                decode_openssh_ed25519_public(text).map_err(|e| e.into_error(strand))?
            }
        };
        let inner = InnerPublicKey::from_bytes(strand, arr).await?;
        create_public_key(global, strand, inner, out);
        Ok(())
    }

    fn display<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        let raw = this
            .borrow(strand)?
            .inner
            .try_with(strand, |k| *k.as_bytes())?;
        fmt!(strand, w, "<crypto.ed25519.PublicKey {}>", format_hex(&raw))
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
            .method("export", async move |this, strand, args, out| {
                let global = this.annex().global;
                let format_sym = global.syms.format;
                let comment_sym = global.syms.comment;
                unpack!(strand, args => ?format_sym: format, ?comment_sym: comment);
                let format = parse_key_format(strand, global, format.as_deref(), KeyFormat::Raw)?;
                let comment = parse_export_comment(strand, comment.as_deref(), format, true)?;
                let raw = this
                    .borrow(strand)?
                    .inner
                    .try_with(strand, |k| *k.as_bytes())?;
                match format {
                    KeyFormat::Raw => strand.store(out, raw.as_slice()),
                    KeyFormat::Der => {
                        let der = encode_ed25519_spki(&raw);
                        strand.store(out, der.as_slice());
                    }
                    KeyFormat::Pem => {
                        let der = encode_ed25519_spki(&raw);
                        let pem = encode_pem(PEM_LABEL_PUBLIC, &der, 64);
                        strand.store(out, pem.as_str());
                    }
                    KeyFormat::Openssh => {
                        let text = encode_openssh_ed25519_public(&raw, comment.as_deref());
                        strand.store(out, text.as_str());
                    }
                }
                Ok(())
            })
            .method("verify", async move |this, strand, args, out| {
                unpack!(strand, args => message, signature);
                let msg_len = message_len(strand, &message)?;
                let sig_bytes = bin_bytes(strand, &signature)?;
                let sig_arr: [u8; 64] = sig_bytes.try_into().map_err(|_| {
                    Error::data(strand, "Ed25519 signature must be exactly 64 bytes")
                })?;
                if is_non_canonical_or_small_order(&sig_arr[..32]) {
                    strand.store(out, false);
                    return Ok(());
                }
                #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
                let valid = if should_offload_bytes(msg_len) {
                    let msg = as_bytes_vec(strand, &message)?;
                    let mut guard = this.borrow_mut(strand)?;
                    let pub_bytes = guard.inner.try_with(strand, |k| *k.as_bytes())?;
                    if is_non_canonical_or_small_order(&pub_bytes) {
                        strand.store(out, false);
                        return Ok(());
                    }
                    guard
                        .inner
                        .offload(strand, move |k| k.verify_bytes(&msg, sig_arr))
                        .await?
                } else {
                    let guard = this.borrow(strand)?;
                    let pub_bytes = guard.inner.try_with(strand, |k| *k.as_bytes())?;
                    if is_non_canonical_or_small_order(&pub_bytes) {
                        strand.store(out, false);
                        return Ok(());
                    }
                    guard.inner.try_with_strand(strand, |strand, k| {
                        k.verify_inline(strand, &message, sig_arr)
                    })?
                };
                #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
                let valid = {
                    let _ = msg_len;
                    let guard = this.borrow(strand)?;
                    if is_non_canonical_or_small_order(guard.inner.get().as_bytes()) {
                        strand.store(out, false);
                        return Ok(());
                    }
                    guard.inner.get().verify(strand, &message, sig_arr).await?
                };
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
            let a = this.borrow(strand)?;
            with_instance!(strand, other, |other| {
                let b = other.borrow(strand)?;
                if a.inner.ptr_eq(&b.inner) {
                    return a.inner.try_with(strand, |_| true);
                }
                let a_bytes = a.inner.try_with(strand, |k| *k.as_bytes())?;
                b.inner
                    .try_with(strand, |k| bool::from(a_bytes.ct_eq(k.as_bytes())))
            })
        } else {
            Err(Error::unsupported(strand, "`==`"))
        }
    }

    fn hash<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        hasher: &mut impl Hasher,
    ) -> Result<'v, 's, ()> {
        this.borrow(strand)?
            .inner
            .try_with(strand, |k| k.as_bytes().hash(hasher))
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
        let password_sym = global.syms.passphrase;
        unpack!(strand, args => data, ?format_sym: format, ?password_sym: password);
        let format = parse_key_format(strand, global, format.as_deref(), KeyFormat::Raw)?;
        let password = parse_passphrase(strand, password.as_deref(), format)?;
        let bytes = key_input_bytes(strand, &data, format)?;
        let mut decoded = match format {
            KeyFormat::Raw => {
                if bytes.len() != 32 {
                    return Err(Error::data(
                        strand,
                        "Ed25519 private key must be exactly 32 bytes",
                    ));
                }
                let mut seed = zeroize::Zeroizing::new([0u8; 32]);
                seed.copy_from_slice(&bytes);
                crate::crypto::key_format::DecodedEd25519Private {
                    seed,
                    public_key: None,
                }
            }
            KeyFormat::Der => {
                let pkcs8 =
                    resolve_pkcs8_der(strand, &bytes, password.as_deref().map(Vec::as_slice))
                        .await?;
                decode_ed25519_pkcs8(&pkcs8).map_err(|e| e.into_error(strand))?
            }
            KeyFormat::Pem => {
                let text = bytes_as_utf8(strand, &bytes)?;
                let (label, der) = decode_pem_any(
                    text,
                    &[PEM_LABEL_PRIVATE, PEM_LABEL_ENCRYPTED_PRIVATE],
                    false,
                )
                .map_err(|e| e.into_error(strand))?;
                let pkcs8 = if label == PEM_LABEL_ENCRYPTED_PRIVATE {
                    let Some(pw) = password.as_deref() else {
                        return Err(Error::data(
                            strand,
                            "encrypted PKCS#8 private key requires a passphrase",
                        ));
                    };
                    decrypt_pkcs8_der(strand, &der, pw).await?
                } else {
                    if password.is_some() {
                        return Err(Error::data(
                            strand,
                            "unexpected passphrase for unencrypted private key",
                        ));
                    }
                    der
                };
                decode_ed25519_pkcs8(&pkcs8).map_err(|e| e.into_error(strand))?
            }
            KeyFormat::Openssh => {
                let text = bytes_as_utf8(strand, &bytes)?;
                decode_openssh_ed25519_private(strand, text, password.as_deref().map(Vec::as_slice))
                    .await?
            }
        };
        let inner = InnerPrivateKey::from_seed(strand, &mut decoded.seed).await?;
        decoded.seed.zeroize();
        if let Some(expected_pub) = decoded.public_key
            && !bool::from(inner.public_key_bytes().ct_eq(&expected_pub))
        {
            return Err(Error::data(
                strand,
                "public key in encoded private key does not match private seed",
            ));
        }
        create_private_key(global, strand, inner, out);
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
                let pub_key = this
                    .borrow(strand)?
                    .inner
                    .try_with(strand, |k| k.public_key())?;
                create_public_key(global, strand, pub_key, out);
                Ok(())
            })
            .method("sign", async move |this, strand, args, out| {
                unpack!(strand, args => message);
                let msg_len = message_len(strand, &message)?;
                #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
                let sig = if should_offload_bytes(msg_len) {
                    let msg = as_bytes_vec(strand, &message)?;
                    let mut guard = this.borrow_mut(strand)?;
                    guard
                        .inner
                        .offload(strand, move |k| k.sign_bytes(&msg))
                        .await?
                } else {
                    let guard = this.borrow(strand)?;
                    guard
                        .inner
                        .try_with_strand(strand, |strand, k| k.sign_inline(strand, &message))?
                };
                #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
                let sig = {
                    let _ = msg_len;
                    let guard = this.borrow(strand)?;
                    guard.inner.get().sign(strand, &message).await?
                };
                strand.store(out, sig.as_slice());
                Ok(())
            })
            .method("export", async move |this, strand, args, out| {
                let global = this.annex().global;
                let format_sym = global.syms.format;
                let comment_sym = global.syms.comment;
                let password_sym = global.syms.passphrase;
                unpack!(strand, args => ?format_sym: format, ?comment_sym: comment, ?password_sym: password);
                let format = parse_key_format(strand, global, format.as_deref(), KeyFormat::Raw)?;
                let comment = parse_export_comment(strand, comment.as_deref(), format, false)?;
                let password = parse_passphrase(strand, password.as_deref(), format)?;
                let (seed, pub_key) = this
                    .borrow(strand)?
                    .inner
                    .try_with(strand, |k| (Zeroizing::new(*k.as_bytes()), k.public_key_bytes()))?;
                match format {
                    KeyFormat::Raw => strand.store(out, seed.as_slice()),
                    KeyFormat::Der => {
                        let der = encode_ed25519_pkcs8(&seed);
                        if let Some(pw) = password.as_deref() {
                            let enc = encrypt_pkcs8_der(strand, der.as_slice(), pw).await?;
                            strand.store(out, enc.as_slice());
                        } else {
                            strand.store(out, der.as_slice());
                        }
                    }
                    KeyFormat::Pem => {
                        let der = encode_ed25519_pkcs8(&seed);
                        if let Some(pw) = password.as_deref() {
                            let enc = encrypt_pkcs8_der(strand, der.as_slice(), pw).await?;
                            let pem = encode_pem(PEM_LABEL_ENCRYPTED_PRIVATE, &enc, 64);
                            strand.store(out, pem.as_str());
                        } else {
                            let pem = Zeroizing::new(encode_pem(
                                PEM_LABEL_PRIVATE,
                                der.as_slice(),
                                64,
                            ));
                            strand.store(out, pem.as_str());
                        }
                    }
                    KeyFormat::Openssh => {
                        let mut check_bytes = [0u8; 4];
                        random_bytes(strand, &mut check_bytes)?;
                        let checkint = u32::from_be_bytes(check_bytes);
                        let text = encode_openssh_ed25519_private(
                            strand,
                            &seed,
                            &pub_key,
                            checkint,
                            comment.as_deref().unwrap_or(""),
                            password.as_deref().map(Vec::as_slice),
                        )
                        .await?;
                        strand.store(out, text.as_str());
                    }
                }
                Ok(())
            })
    }

    fn eq<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
    ) -> Result<'v, 's, bool> {
        if let Some(other) = this.annex().global.types.ed25519_private_key.cast(other) {
            let a = this.borrow(strand)?;
            with_instance!(strand, other, |other| {
                let b = other.borrow(strand)?;
                if a.inner.ptr_eq(&b.inner) {
                    return a.inner.try_with(strand, |_| true);
                }
                let a_bytes = Zeroizing::new(a.inner.try_with(strand, |k| *k.as_bytes())?);
                b.inner
                    .try_with(strand, |k| bool::from(a_bytes.ct_eq(k.as_bytes())))
            })
        } else {
            Err(Error::unsupported(strand, "`==`"))
        }
    }

    fn hash<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        hasher: &mut impl Hasher,
    ) -> Result<'v, 's, ()> {
        // Hash the deterministically derived public key (with domain separation)
        // so equal private keys have equal hashes without exposing secret bytes
        // to the non-cryptographic hasher.
        this.borrow(strand)?.inner.try_with(strand, |k| {
            b"crypto.ed25519.PrivateKey".hash(hasher);
            k.public_key_bytes().hash(hasher);
        })
    }
}
