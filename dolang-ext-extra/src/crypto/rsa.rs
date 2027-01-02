use std::hash::{Hash, Hasher};

use dolang::runtime::{
    AllocExt, Args, Error, Instance, Object, Result, Slot, State, Strand, Type, Value,
    object::{TypeBuilder, fmt},
    unpack,
    value::{View, fmt::Format},
    with_instance,
};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
use crate::{crypto::module::as_bytes_vec, crypto_backend::offload::should_offload_bytes};
use crate::{
    crypto::{
        global::{Global, Tag},
        key_format::{
            KeyFormat, PEM_LABEL_ENCRYPTED_PRIVATE, PEM_LABEL_PRIVATE, PEM_LABEL_PUBLIC,
            PEM_LABEL_RSA_PRIVATE, PEM_LABEL_RSA_PUBLIC, bytes_as_utf8, decode_openssh_rsa_private,
            decode_openssh_rsa_public, decode_pem_any, decode_rsa_pkcs1_private,
            decode_rsa_pkcs1_public, decode_rsa_pkcs8, decode_rsa_spki, decrypt_pkcs8_der,
            encode_openssh_rsa_private, encode_openssh_rsa_public, encode_pem, encrypt_pkcs8_der,
            key_input_bytes, parse_export_comment, parse_password, resolve_pkcs8_der,
        },
        module::message_len,
    },
    crypto_backend::{
        offload::KeySlot,
        random_bytes,
        rsa::{InnerPrivateKey, InnerPublicKey},
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SignatureScheme {
    Pkcs1V15,
    Pss,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HashAlgorithm {
    Sha256,
    Sha384,
    Sha512,
}

impl HashAlgorithm {
    #[cfg(any(
        target_os = "windows",
        all(target_arch = "wasm32", target_os = "unknown")
    ))]
    pub(crate) const fn digest_len(self) -> usize {
        match self {
            Self::Sha256 => 32,
            Self::Sha384 => 48,
            Self::Sha512 => 64,
        }
    }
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

fn parse_rsa_key_format<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, Global<'v>>,
    format: Option<&Value<'v>>,
) -> Result<'v, 's, KeyFormat> {
    let Some(format) = format else {
        return Ok(KeyFormat::Der);
    };
    match format.view(strand.vm()) {
        View::Sym(sym) if sym == global.syms.der => Ok(KeyFormat::Der),
        View::Sym(sym) if sym == global.syms.pem => Ok(KeyFormat::Pem),
        View::Sym(sym) if sym == global.syms.openssh => Ok(KeyFormat::Openssh),
        View::Sym(_) => Err(Error::value(
            strand,
            "format: expected :DER:, :PEM:, or :OPENSSH:",
        )),
        _ => Err(Error::type_error(strand, "format: expected Sym")),
    }
}

fn parse_scheme<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, Global<'v>>,
    scheme: Option<&Value<'v>>,
) -> Result<'v, 's, SignatureScheme> {
    let Some(scheme) = scheme else {
        return Ok(SignatureScheme::Pkcs1V15);
    };
    match scheme.view(strand.vm()) {
        View::Sym(sym) if sym == global.syms.pkcs1_v1_5 => Ok(SignatureScheme::Pkcs1V15),
        View::Sym(sym) if sym == global.syms.pss => Ok(SignatureScheme::Pss),
        View::Sym(_) => Err(Error::value(
            strand,
            "scheme: expected :PKCS1_V1_5: or :PSS:",
        )),
        _ => Err(Error::type_error(strand, "scheme: expected Sym")),
    }
}

pub(crate) fn parse_hash<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, Global<'v>>,
    hash: Option<&Value<'v>>,
) -> Result<'v, 's, HashAlgorithm> {
    let Some(hash) = hash else {
        return Ok(HashAlgorithm::Sha256);
    };
    match hash.view(strand.vm()) {
        View::Sym(sym) if sym == global.syms.sha256 => Ok(HashAlgorithm::Sha256),
        View::Sym(sym) if sym == global.syms.sha384 => Ok(HashAlgorithm::Sha384),
        View::Sym(sym) if sym == global.syms.sha512 => Ok(HashAlgorithm::Sha512),
        View::Sym(_) => Err(Error::value(
            strand,
            "hash: expected :SHA256:, :SHA384:, or :SHA512:",
        )),
        _ => Err(Error::type_error(strand, "hash: expected Sym")),
    }
}

fn parse_key_bits<'v, 's>(
    strand: &mut Strand<'v, 's>,
    bits: Option<&Value<'v>>,
) -> Result<'v, 's, u32> {
    let Some(bits) = bits else {
        return Ok(2048);
    };
    match bits.view(strand.vm()) {
        View::Int(2048) => Ok(2048),
        View::Int(3072) => Ok(3072),
        View::Int(4096) => Ok(4096),
        View::Int(_) => Err(Error::value(strand, "bits: expected 2048, 3072, or 4096")),
        _ => Err(Error::type_error(strand, "bits: expected Int")),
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
    global.types.rsa_public_key.create_with_annex(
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
    let components = decode_rsa_spki(spki_der).map_err(|e| e.into_error(strand))?;
    let inner = InnerPublicKey::from_components(strand, components).await?;
    create_public_key(global, strand, inner, out);
    Ok(())
}

pub(crate) fn private_spki_der<'v, 's>(
    inst: Instance<'v, '_, PrivateKey>,
    strand: &mut Strand<'v, 's>,
) -> Result<'v, 's, Vec<u8>> {
    inst.borrow(strand)?
        .inner
        .try_with(strand, |k| k.spki_der().to_vec())
}

pub(crate) fn public_spki_der<'v, 's>(
    inst: Instance<'v, '_, PublicKey>,
    strand: &mut Strand<'v, 's>,
) -> Result<'v, 's, Vec<u8>> {
    inst.borrow(strand)?
        .inner
        .try_with(strand, |k| k.spki_der().to_vec())
}

pub(crate) async fn sign_tbs_bytes<'v, 'a, 's>(
    inst: Instance<'v, 'a, PrivateKey>,
    strand: &'a mut Strand<'v, 's>,
    tbs: Vec<u8>,
) -> Result<'v, 's, Vec<u8>> {
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    {
        let guard = inst.borrow_mut(strand)?;
        guard
            .inner
            .offload(strand, move |k| {
                k.sign_bytes(&tbs, SignatureScheme::Pkcs1V15, HashAlgorithm::Sha256)
            })
            .await
    }
    #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
    {
        let guard = inst.borrow(strand)?;
        guard
            .inner
            .get()
            .sign_bytes(
                strand,
                &tbs,
                SignatureScheme::Pkcs1V15,
                HashAlgorithm::Sha256,
            )
            .await
    }
}

pub(crate) async fn verify_spki_signature<'v, 's>(
    strand: &mut Strand<'v, 's>,
    spki_der: &[u8],
    tbs: &[u8],
    sig: &[u8],
    hash: HashAlgorithm,
) -> Result<'v, 's, bool> {
    let Ok(components) = decode_rsa_spki(spki_der) else {
        return Ok(false);
    };
    let key = InnerPublicKey::from_components(strand, components).await?;
    let expected_len = key.bits().div_ceil(8) as usize;
    if sig.len() != expected_len {
        return Ok(false);
    }
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    {
        key.verify_bytes(tbs, sig, SignatureScheme::Pkcs1V15, hash)
            .map_err(|e| e.into_error(strand))
    }
    #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
    {
        key.verify_bytes(strand, tbs, sig, SignatureScheme::Pkcs1V15, hash)
            .await
    }
}

fn create_private_key<'v, 'a>(
    global: State<'v, Global<'v>>,
    strand: &mut Strand<'v, '_>,
    inner: InnerPrivateKey,
    out: Slot<'v, 'a>,
) {
    global.types.rsa_private_key.create_with_annex(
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
    const MODULE: &'v str = "crypto.rsa";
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
        let format = parse_rsa_key_format(strand, global, format.as_deref())?;
        let bytes = key_input_bytes(strand, &data, format)?;
        let components = match format {
            KeyFormat::Der => decode_rsa_spki(&bytes).map_err(|e| e.into_error(strand))?,
            KeyFormat::Pem => {
                let text = bytes_as_utf8(strand, &bytes)?;
                let (label, der) =
                    decode_pem_any(text, &[PEM_LABEL_PUBLIC, PEM_LABEL_RSA_PUBLIC], false)
                        .map_err(|e| e.into_error(strand))?;
                if label == PEM_LABEL_PUBLIC {
                    decode_rsa_spki(&der).map_err(|e| e.into_error(strand))?
                } else {
                    decode_rsa_pkcs1_public(&der).map_err(|e| e.into_error(strand))?
                }
            }
            KeyFormat::Openssh => {
                let text = bytes_as_utf8(strand, &bytes)?;
                decode_openssh_rsa_public(text).map_err(|e| e.into_error(strand))?
            }
            KeyFormat::Raw => unreachable!(),
        };
        let inner = InnerPublicKey::from_components(strand, components).await?;
        create_public_key(global, strand, inner, out);
        Ok(())
    }

    fn display<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        let bits = this.borrow(strand)?.inner.try_with(strand, |k| k.bits())?;
        fmt!(strand, w, "<crypto.rsa.PublicKey {bits}-bit>")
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
            .method("bits", async move |this, strand, args, out| {
                unpack!(strand, args =>);
                let bits = this.borrow(strand)?.inner.try_with(strand, |k| k.bits())?;
                strand.store(out, i64::from(bits));
                Ok(())
            })
            .method("export", async move |this, strand, args, out| {
                let global = this.annex().global;
                let format_sym = global.syms.format;
                let comment_sym = global.syms.comment;
                unpack!(strand, args => ?format_sym: format, ?comment_sym: comment);
                let format = parse_rsa_key_format(strand, global, format.as_deref())?;
                let comment = parse_export_comment(strand, comment.as_deref(), format, true)?;
                let spki = this
                    .borrow(strand)?
                    .inner
                    .try_with(strand, |k| k.spki_der().to_vec())?;
                match format {
                    KeyFormat::Der => strand.store(out, spki.as_slice()),
                    KeyFormat::Pem => {
                        let pem = encode_pem(PEM_LABEL_PUBLIC, &spki, 64);
                        strand.store(out, pem.as_str());
                    }
                    KeyFormat::Openssh => {
                        let comp = decode_rsa_spki(&spki).map_err(|e| e.into_error(strand))?;
                        let text = encode_openssh_rsa_public(&comp.n, &comp.e, comment.as_deref());
                        strand.store(out, text.as_str());
                    }
                    KeyFormat::Raw => unreachable!(),
                }
                Ok(())
            })
            .method("verify", async move |this, strand, args, out| {
                let global = this.annex().global;
                let scheme_sym = global.syms.scheme;
                let hash_sym = global.syms.hash;
                unpack!(strand, args => message, signature, ?scheme_sym: scheme, ?hash_sym: hash);
                let scheme = parse_scheme(strand, global, scheme.as_deref())?;
                let hash = parse_hash(strand, global, hash.as_deref())?;
                let msg_len = message_len(strand, &message)?;
                let sig_bytes = bin_bytes(strand, &signature)?;
                #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
                let valid = if should_offload_bytes(msg_len) {
                    let msg = as_bytes_vec(strand, &message)?;
                    let guard = this.borrow_mut(strand)?;
                    let expected_len = guard
                        .inner
                        .try_with(strand, |k| k.bits().div_ceil(8) as usize)?;
                    if sig_bytes.len() != expected_len {
                        strand.store(out, false);
                        return Ok(());
                    }
                    guard
                        .inner
                        .offload(strand, move |k| {
                            k.verify_bytes(&msg, &sig_bytes, scheme, hash)
                        })
                        .await?
                } else {
                    let guard = this.borrow(strand)?;
                    let expected_len = guard
                        .inner
                        .try_with(strand, |k| k.bits().div_ceil(8) as usize)?;
                    if sig_bytes.len() != expected_len {
                        strand.store(out, false);
                        return Ok(());
                    }
                    guard.inner.try_with_strand(strand, |strand, k| {
                        k.verify_inline(strand, &message, &sig_bytes, scheme, hash)
                    })?
                };
                #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
                let valid = {
                    let _ = msg_len;
                    let guard = this.borrow(strand)?;
                    let expected_len = guard.inner.get().bits().div_ceil(8) as usize;
                    if sig_bytes.len() != expected_len {
                        strand.store(out, false);
                        return Ok(());
                    }
                    guard
                        .inner
                        .get()
                        .verify(strand, &message, &sig_bytes, scheme, hash)
                        .await?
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
        if let Some(other) = this.annex().global.types.rsa_public_key.cast(other) {
            let a = this.borrow(strand)?;
            with_instance!(strand, other, |other| {
                let b = other.borrow(strand)?;
                if a.inner.ptr_eq(&b.inner) {
                    return a.inner.try_with(strand, |_| true);
                }
                let a_der = a.inner.try_with(strand, |k| k.spki_der().to_vec())?;
                b.inner.try_with(strand, |k| {
                    let b_der = k.spki_der();
                    a_der.len() == b_der.len() && bool::from(a_der.as_slice().ct_eq(b_der))
                })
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
            .try_with(strand, |k| k.spki_der().hash(hasher))
    }
}

impl<'v> Object<'v> for PrivateKey {
    const NAME: &'v str = "PrivateKey";
    const MODULE: &'v str = "crypto.rsa";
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
        let password_sym = global.syms.password;
        unpack!(strand, args => data, ?format_sym: format, ?password_sym: password);
        let format = parse_rsa_key_format(strand, global, format.as_deref())?;
        let password = parse_password(strand, password.as_deref(), format)?;
        let bytes = key_input_bytes(strand, &data, format)?;
        let inner = match format {
            KeyFormat::Der => {
                let pkcs8 =
                    resolve_pkcs8_der(strand, &bytes, password.as_deref().map(Vec::as_slice))
                        .await?;
                let comp = decode_rsa_pkcs8(&pkcs8).map_err(|e| e.into_error(strand))?;
                InnerPrivateKey::from_components(strand, comp).await?
            }
            KeyFormat::Pem => {
                let text = bytes_as_utf8(strand, &bytes)?;
                let (label, der) = decode_pem_any(
                    text,
                    &[
                        PEM_LABEL_PRIVATE,
                        PEM_LABEL_ENCRYPTED_PRIVATE,
                        PEM_LABEL_RSA_PRIVATE,
                    ],
                    false,
                )
                .map_err(|e| e.into_error(strand))?;
                let comp = if label == PEM_LABEL_ENCRYPTED_PRIVATE {
                    let Some(pw) = password.as_deref() else {
                        return Err(Error::data(
                            strand,
                            "encrypted PKCS#8 private key requires a password",
                        ));
                    };
                    let pkcs8 = decrypt_pkcs8_der(strand, &der, pw).await?;
                    decode_rsa_pkcs8(&pkcs8).map_err(|e| e.into_error(strand))?
                } else {
                    if password.is_some() {
                        return Err(Error::data(
                            strand,
                            "unexpected password for unencrypted private key",
                        ));
                    }
                    if label == PEM_LABEL_PRIVATE {
                        decode_rsa_pkcs8(&der).map_err(|e| e.into_error(strand))?
                    } else {
                        decode_rsa_pkcs1_private(&der).map_err(|e| e.into_error(strand))?
                    }
                };
                InnerPrivateKey::from_components(strand, comp).await?
            }
            KeyFormat::Openssh => {
                let text = bytes_as_utf8(strand, &bytes)?;
                let decoded = decode_openssh_rsa_private(
                    strand,
                    text,
                    password.as_deref().map(Vec::as_slice),
                )
                .await?;
                InnerPrivateKey::from_openssh(strand, decoded).await?
            }
            KeyFormat::Raw => unreachable!(),
        };
        create_private_key(global, strand, inner, out);
        Ok(())
    }

    fn display<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        let bits = this.borrow(strand)?.inner.try_with(strand, |k| k.bits())?;
        fmt!(strand, w, "<crypto.rsa.PrivateKey {bits}-bit>")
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
                let global = strand.state::<Tag>();
                let bits_sym = global.syms.bits;
                unpack!(strand, args => ?bits_sym: bits);
                let bits = parse_key_bits(strand, bits.as_deref())?;
                let inner = InnerPrivateKey::generate(strand, bits).await?;
                create_private_key(global, strand, inner, out);
                Ok(())
            })
            .method("bits", async move |this, strand, args, out| {
                unpack!(strand, args =>);
                let bits = this.borrow(strand)?.inner.try_with(strand, |k| k.bits())?;
                strand.store(out, i64::from(bits));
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
                let scheme_sym = global.syms.scheme;
                let hash_sym = global.syms.hash;
                unpack!(strand, args => message, ?scheme_sym: scheme, ?hash_sym: hash);
                let scheme = parse_scheme(strand, global, scheme.as_deref())?;
                let hash = parse_hash(strand, global, hash.as_deref())?;
                #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
                let sig = {
                    let msg = as_bytes_vec(strand, &message)?;
                    let guard = this.borrow_mut(strand)?;
                    guard
                        .inner
                        .offload(strand, move |k| k.sign_bytes(&msg, scheme, hash))
                        .await?
                };
                #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
                let sig = {
                    match message.view(strand.vm()) {
                        View::Str(_) | View::Bin(_) => {}
                        _ => return Err(Error::type_error(strand, "expected Str or Bin")),
                    }
                    let guard = this.borrow(strand)?;
                    guard
                        .inner
                        .get()
                        .sign(strand, &message, scheme, hash)
                        .await?
                };
                strand.store(out, sig.as_slice());
                Ok(())
            })
            .method("export", async move |this, strand, args, out| {
                let global = this.annex().global;
                let format_sym = global.syms.format;
                let comment_sym = global.syms.comment;
                let password_sym = global.syms.password;
                unpack!(strand, args => ?format_sym: format, ?comment_sym: comment, ?password_sym: password);
                let format = parse_rsa_key_format(strand, global, format.as_deref())?;
                let comment = parse_export_comment(strand, comment.as_deref(), format, false)?;
                let password = parse_password(strand, password.as_deref(), format)?;
                let pkcs8 = Zeroizing::new(
                    this.borrow(strand)?
                        .inner
                        .try_with(strand, |k| k.pkcs8_der().to_vec())?,
                );
                match format {
                    KeyFormat::Der => {
                        if let Some(pw) = password.as_deref() {
                            let enc = encrypt_pkcs8_der(strand, &pkcs8, pw).await?;
                            strand.store(out, enc.as_slice());
                        } else {
                            strand.store(out, pkcs8.as_slice());
                        }
                    }
                    KeyFormat::Pem => {
                        if let Some(pw) = password.as_deref() {
                            let enc = encrypt_pkcs8_der(strand, &pkcs8, pw).await?;
                            let pem = encode_pem(PEM_LABEL_ENCRYPTED_PRIVATE, &enc, 64);
                            strand.store(out, pem.as_str());
                        } else {
                            let pem = Zeroizing::new(encode_pem(PEM_LABEL_PRIVATE, &pkcs8, 64));
                            strand.store(out, pem.as_str());
                        }
                    }
                    KeyFormat::Openssh => {
                        let comp = decode_rsa_pkcs8(&pkcs8).map_err(|e| e.into_error(strand))?;
                        let mut check_bytes = [0u8; 4];
                        random_bytes(strand, &mut check_bytes)?;
                        let checkint = u32::from_be_bytes(check_bytes);
                        let text = encode_openssh_rsa_private(
                            strand,
                            &comp,
                            checkint,
                            comment.as_deref().unwrap_or(""),
                            password.as_deref().map(Vec::as_slice),
                        )
                        .await?;
                        strand.store(out, text.as_str());
                    }
                    KeyFormat::Raw => unreachable!(),
                }
                Ok(())
            })
    }

    fn eq<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
    ) -> Result<'v, 's, bool> {
        if let Some(other) = this.annex().global.types.rsa_private_key.cast(other) {
            let a = this.borrow(strand)?;
            with_instance!(strand, other, |other| {
                let b = other.borrow(strand)?;
                if a.inner.ptr_eq(&b.inner) {
                    return a.inner.try_with(strand, |_| true);
                }
                let a_der = Zeroizing::new(a.inner.try_with(strand, |k| k.pkcs8_der().to_vec())?);
                b.inner.try_with(strand, |k| {
                    let b_der = k.pkcs8_der();
                    a_der.len() == b_der.len() && bool::from(a_der.as_slice().ct_eq(b_der))
                })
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
        // Hash the public key SPKI DER (with domain separation) so equal
        // private keys share a hash without exposing secret bytes.
        this.borrow(strand)?.inner.try_with(strand, |k| {
            b"crypto.rsa.PrivateKey".hash(hasher);
            k.spki_der().hash(hasher);
        })
    }
}
