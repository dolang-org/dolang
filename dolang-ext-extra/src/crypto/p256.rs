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
            DecodedP256Private, KeyFormat, P256_COMPRESSED_POINT_LEN, P256_POINT_LEN,
            P256_SCALAR_LEN, P256_SIG_LEN, PEM_LABEL_ENCRYPTED_PRIVATE, PEM_LABEL_PRIVATE,
            PEM_LABEL_PUBLIC, bytes_as_utf8, decode_openssh_p256_private,
            decode_openssh_p256_public, decode_p256_pkcs8, decode_p256_sig_der, decode_p256_spki,
            decode_pem, decode_pem_any, decrypt_pkcs8_der, encode_openssh_p256_private,
            encode_openssh_p256_public, encode_p256_pkcs8, encode_p256_sig_der, encode_p256_spki,
            encode_pem, encrypt_pkcs8_der, format_hex, is_valid_p256_scalar, key_input_bytes,
            parse_export_comment, parse_key_format, parse_passphrase, parse_signature_format,
            resolve_pkcs8_der,
        },
        module::message_len,
    },
    crypto_backend::{
        offload::KeySlot,
        p256::{InnerPrivateKey, InnerPublicKey},
        random_bytes,
    },
};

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
    global.types.p256_public_key.create_with_annex(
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
    let point = decode_p256_spki(spki_der).map_err(|e| e.into_error(strand))?;
    let inner = InnerPublicKey::from_bytes(strand, &point).await?;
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
    Ok(encode_p256_spki(&pub_bytes))
}

pub(crate) fn public_spki_der<'v, 's>(
    inst: Instance<'v, '_, PublicKey>,
    strand: &mut Strand<'v, 's>,
) -> Result<'v, 's, Vec<u8>> {
    let pub_bytes = inst
        .borrow(strand)?
        .inner
        .try_with(strand, |k| *k.as_bytes())?;
    Ok(encode_p256_spki(&pub_bytes))
}

pub(crate) async fn sign_tbs_bytes_der<'v, 'a, 's>(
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
    Ok(encode_p256_sig_der(&sig))
}

pub(crate) async fn verify_spki_signature_der<'v, 's>(
    strand: &mut Strand<'v, 's>,
    spki_der: &[u8],
    tbs: &[u8],
    sig_der: &[u8],
) -> Result<'v, 's, bool> {
    let Ok(point) = decode_p256_spki(spki_der) else {
        return Ok(false);
    };
    let Ok(sig_arr) = decode_p256_sig_der(sig_der) else {
        return Ok(false);
    };
    if !is_valid_p256_scalar(sig_arr[..32].try_into().expect("32 bytes"))
        || !is_valid_p256_scalar(sig_arr[32..].try_into().expect("32 bytes"))
    {
        return Ok(false);
    }
    let key = InnerPublicKey::from_bytes(strand, &point).await?;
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
    global.types.p256_private_key.create_with_annex(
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
    const MODULE: &'v str = "crypto.p256";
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
        let inner = match format {
            KeyFormat::Raw => {
                if bytes.len() != P256_POINT_LEN && bytes.len() != P256_COMPRESSED_POINT_LEN {
                    return Err(Error::data(
                        strand,
                        "P-256 public key must be 65 bytes (uncompressed) or 33 bytes (compressed)",
                    ));
                }
                InnerPublicKey::from_bytes(strand, &bytes).await?
            }
            KeyFormat::Der => {
                let point = decode_p256_spki(&bytes).map_err(|e| e.into_error(strand))?;
                InnerPublicKey::from_bytes(strand, &point).await?
            }
            KeyFormat::Pem => {
                let text = bytes_as_utf8(strand, &bytes)?;
                let der = decode_pem(text, PEM_LABEL_PUBLIC).map_err(|e| e.into_error(strand))?;
                let point = decode_p256_spki(&der).map_err(|e| e.into_error(strand))?;
                InnerPublicKey::from_bytes(strand, &point).await?
            }
            KeyFormat::Openssh => {
                let text = bytes_as_utf8(strand, &bytes)?;
                let point = decode_openssh_p256_public(text).map_err(|e| e.into_error(strand))?;
                InnerPublicKey::from_bytes(strand, &point).await?
            }
        };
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
        fmt!(strand, w, "<crypto.p256.PublicKey {}>", format_hex(&raw))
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
                        let der = encode_p256_spki(&raw);
                        strand.store(out, der.as_slice());
                    }
                    KeyFormat::Pem => {
                        let der = encode_p256_spki(&raw);
                        let pem = encode_pem(PEM_LABEL_PUBLIC, &der, 64);
                        strand.store(out, pem.as_str());
                    }
                    KeyFormat::Openssh => {
                        let text = encode_openssh_p256_public(&raw, comment.as_deref());
                        strand.store(out, text.as_str());
                    }
                }
                Ok(())
            })
            .method("verify", async move |this, strand, args, out| {
                let global = this.annex().global;
                let format_sym = global.syms.format;
                unpack!(strand, args => message, signature, ?format_sym: format);
                let format = parse_signature_format(strand, global, format.as_deref())?;
                let msg_len = message_len(strand, &message)?;
                let sig_bytes = bin_bytes(strand, &signature)?;
                let sig_arr: [u8; P256_SIG_LEN] = match format {
                    KeyFormat::Raw => sig_bytes.try_into().map_err(|_| {
                        Error::data(strand, "P-256 signature must be exactly 64 bytes")
                    })?,
                    KeyFormat::Der => {
                        decode_p256_sig_der(&sig_bytes).map_err(|e| e.into_error(strand))?
                    }
                    KeyFormat::Pem | KeyFormat::Openssh => unreachable!(),
                };
                if !is_valid_p256_scalar(sig_arr[..32].try_into().expect("32 bytes"))
                    || !is_valid_p256_scalar(sig_arr[32..].try_into().expect("32 bytes"))
                {
                    strand.store(out, false);
                    return Ok(());
                }
                #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
                let valid = if should_offload_bytes(msg_len) {
                    let msg = as_bytes_vec(strand, &message)?;
                    let mut guard = this.borrow_mut(strand)?;
                    guard
                        .inner
                        .offload(strand, move |k| k.verify_bytes(&msg, sig_arr))
                        .await?
                } else {
                    let guard = this.borrow(strand)?;
                    guard.inner.try_with_strand(strand, |strand, k| {
                        k.verify_inline(strand, &message, sig_arr)
                    })?
                };
                #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
                let valid = {
                    let _ = msg_len;
                    let guard = this.borrow(strand)?;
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
        if let Some(other) = this.annex().global.types.p256_public_key.cast(other) {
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
    const MODULE: &'v str = "crypto.p256";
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
                if bytes.len() != P256_SCALAR_LEN {
                    return Err(Error::data(
                        strand,
                        "P-256 private key must be exactly 32 bytes",
                    ));
                }
                let mut scalar = Zeroizing::new([0u8; P256_SCALAR_LEN]);
                scalar.copy_from_slice(&bytes);
                if !crate::crypto::key_format::is_valid_p256_scalar(&scalar) {
                    return Err(Error::data(
                        strand,
                        "P-256 private scalar is out of range (must satisfy 1 <= d < n)",
                    ));
                }
                DecodedP256Private {
                    scalar,
                    public_key: None,
                }
            }
            KeyFormat::Der => {
                let pkcs8 =
                    resolve_pkcs8_der(strand, &bytes, password.as_deref().map(Vec::as_slice))
                        .await?;
                decode_p256_pkcs8(&pkcs8).map_err(|e| e.into_error(strand))?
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
                decode_p256_pkcs8(&pkcs8).map_err(|e| e.into_error(strand))?
            }
            KeyFormat::Openssh => {
                let text = bytes_as_utf8(strand, &bytes)?;
                decode_openssh_p256_private(strand, text, password.as_deref().map(Vec::as_slice))
                    .await?
            }
        };
        let inner =
            InnerPrivateKey::from_scalar(strand, &mut decoded.scalar, decoded.public_key).await?;
        decoded.scalar.zeroize();
        create_private_key(global, strand, inner, out);
        Ok(())
    }

    fn display<'a, 's>(
        _this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        fmt!(strand, w, "<crypto.p256.PrivateKey>")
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
                    .try_with_strand(strand, |strand, k| k.public_key(strand))?;
                create_public_key(global, strand, pub_key, out);
                Ok(())
            })
            .method("sign", async move |this, strand, args, out| {
                let global = this.annex().global;
                let format_sym = global.syms.format;
                unpack!(strand, args => message, ?format_sym: format);
                let format = parse_signature_format(strand, global, format.as_deref())?;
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
                match format {
                    KeyFormat::Raw => strand.store(out, sig.as_slice()),
                    KeyFormat::Der => {
                        let der = encode_p256_sig_der(&sig);
                        strand.store(out, der.as_slice());
                    }
                    KeyFormat::Pem | KeyFormat::Openssh => unreachable!(),
                }
                Ok(())
            })
            .method("shared_secret", async move |this, strand, args, out| {
                unpack!(strand, args => peer);
                let global = this.annex().global;
                let Some(peer_cast) = global.types.p256_public_key.cast(&peer) else {
                    return Err(Error::type_error(strand, "expected crypto.p256.PublicKey"));
                };
                let priv_guard = this.borrow(strand)?;
                let secret = with_instance!(strand, peer_cast, |peer_inst| {
                    let peer_guard = peer_inst.borrow(strand)?;
                    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
                    {
                        priv_guard
                            .inner
                            .try_with_strand(strand, |strand, priv_k| {
                                peer_guard.inner.try_with_strand(strand, |strand, pub_k| {
                                    priv_k.shared_secret_inline(strand, pub_k)
                                })
                            })?
                    }
                    #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
                    {
                        priv_guard
                            .inner
                            .get()
                            .shared_secret(strand, peer_guard.inner.get())
                            .await?
                    }
                });
                strand.store(out, secret.as_slice());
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
                let (scalar, pub_bytes) = this
                    .borrow(strand)?
                    .inner
                    .try_with(strand, |k| (Zeroizing::new(*k.as_bytes()), k.public_key_bytes()))?;
                match format {
                    KeyFormat::Raw => strand.store(out, scalar.as_slice()),
                    KeyFormat::Der => {
                        let der = encode_p256_pkcs8(&scalar, &pub_bytes);
                        if let Some(pw) = password.as_deref() {
                            let enc = encrypt_pkcs8_der(strand, der.as_slice(), pw).await?;
                            strand.store(out, enc.as_slice());
                        } else {
                            strand.store(out, der.as_slice());
                        }
                    }
                    KeyFormat::Pem => {
                        let der = encode_p256_pkcs8(&scalar, &pub_bytes);
                        if let Some(pw) = password.as_deref() {
                            let enc = encrypt_pkcs8_der(strand, der.as_slice(), pw).await?;
                            let pem = encode_pem(PEM_LABEL_ENCRYPTED_PRIVATE, &enc, 64);
                            strand.store(out, pem.as_str());
                        } else {
                            let pem =
                                Zeroizing::new(encode_pem(PEM_LABEL_PRIVATE, der.as_slice(), 64));
                            strand.store(out, pem.as_str());
                        }
                    }
                    KeyFormat::Openssh => {
                        let mut check_bytes = [0u8; 4];
                        random_bytes(strand, &mut check_bytes)?;
                        let checkint = u32::from_be_bytes(check_bytes);
                        let text = encode_openssh_p256_private(
                            strand,
                            &scalar,
                            &pub_bytes,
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
        if let Some(other) = this.annex().global.types.p256_private_key.cast(other) {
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
            b"crypto.p256.PrivateKey".hash(hasher);
            k.public_key_bytes().hash(hasher);
        })
    }
}
