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

use crate::{
    crypto::{
        aes_gcm::{NONCE_LEN, TAG_LEN},
        error::auth_error,
        global::{Global, Tag},
        hkdf::HkdfHash,
        key_format::{
            DecodedEd25519Private, KeyFormat, PEM_LABEL_ENCRYPTED_PRIVATE, PEM_LABEL_PRIVATE,
            PEM_LABEL_PUBLIC, bytes_as_utf8, decode_pem, decode_pem_any, decode_x25519_pkcs8,
            decode_x25519_spki, decrypt_pkcs8_der, encode_pem, encode_x25519_pkcs8,
            encode_x25519_spki, encrypt_pkcs8_der, format_hex, key_input_bytes, parse_password,
            resolve_pkcs8_der,
        },
        module::as_bytes_vec,
    },
    crypto_backend::{
        aes_gcm as aes_gcm_backend, hkdf as hkdf_backend,
        x25519::{InnerPrivateKey, InnerPublicKey},
    },
};

const KEY_LEN: usize = 32;
const HPKE_MIN_SEALED_LEN: usize = KEY_LEN + TAG_LEN;

// RFC 9180 HPKE Base mode constants:
// KEM  = 0x0020 (DHKEM(X25519, HKDF-SHA256))
// KDF  = 0x0001 (HKDF-SHA256)
// AEAD = 0x0002 (AES-256-GCM)
const HPKE_VERSION: &[u8] = b"HPKE-v1";
const KEM_SUITE_ID: &[u8] = b"KEM\x00\x20";
const HPKE_SUITE_ID: &[u8] = b"HPKE\x00\x20\x00\x01\x00\x02";
const HPKE_MODE_BASE: u8 = 0x00;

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

fn parse_x25519_key_format<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, Global<'v>>,
    format: Option<&Value<'v>>,
) -> Result<'v, 's, KeyFormat> {
    let Some(format) = format else {
        return Ok(KeyFormat::Raw);
    };
    match format.view(strand.vm()) {
        View::Sym(sym) if sym == global.syms.raw => Ok(KeyFormat::Raw),
        View::Sym(sym) if sym == global.syms.der => Ok(KeyFormat::Der),
        View::Sym(sym) if sym == global.syms.pem => Ok(KeyFormat::Pem),
        View::Sym(_) => Err(Error::value(
            strand,
            "format: expected :RAW:, :DER:, or :PEM:",
        )),
        _ => Err(Error::type_error(strand, "format: expected Sym")),
    }
}

fn optional_bytes<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: Option<&Slot<'v, '_>>,
) -> Result<'v, 's, Vec<u8>> {
    match value {
        Some(v) => as_bytes_vec(strand, v),
        None => Ok(Vec::new()),
    }
}

fn bin_bytes<'v, 's>(strand: &mut Strand<'v, 's>, value: &Value<'v>) -> Result<'v, 's, Vec<u8>> {
    match value.view(strand.vm()) {
        View::Bin(b) => Ok(b.to_vec()),
        _ => Err(Error::type_error(strand, "expected Bin")),
    }
}

async fn labeled_extract<'v, 's>(
    strand: &mut Strand<'v, 's>,
    suite_id: &[u8],
    salt: &[u8],
    label: &[u8],
    ikm: &[u8],
) -> Result<'v, 's, Zeroizing<Vec<u8>>> {
    let mut labeled_ikm = Zeroizing::new(Vec::with_capacity(
        HPKE_VERSION.len() + suite_id.len() + label.len() + ikm.len(),
    ));
    labeled_ikm.extend_from_slice(HPKE_VERSION);
    labeled_ikm.extend_from_slice(suite_id);
    labeled_ikm.extend_from_slice(label);
    labeled_ikm.extend_from_slice(ikm);
    let prk = hkdf_backend::extract(strand, HkdfHash::Sha256, &labeled_ikm, salt).await?;
    Ok(Zeroizing::new(prk))
}

async fn labeled_expand<'v, 's>(
    strand: &mut Strand<'v, 's>,
    suite_id: &[u8],
    prk: &[u8],
    label: &[u8],
    info: &[u8],
    out_len: usize,
) -> Result<'v, 's, Zeroizing<Vec<u8>>> {
    let len_be = (out_len as u16).to_be_bytes();
    let mut labeled_info =
        Vec::with_capacity(2 + HPKE_VERSION.len() + suite_id.len() + label.len() + info.len());
    labeled_info.extend_from_slice(&len_be);
    labeled_info.extend_from_slice(HPKE_VERSION);
    labeled_info.extend_from_slice(suite_id);
    labeled_info.extend_from_slice(label);
    labeled_info.extend_from_slice(info);
    let okm = hkdf_backend::expand(strand, HkdfHash::Sha256, prk, &labeled_info, out_len).await?;
    Ok(Zeroizing::new(okm))
}

async fn hpke_derive_key_and_nonce<'v, 's>(
    strand: &mut Strand<'v, 's>,
    dh: &[u8; KEY_LEN],
    enc: &[u8; KEY_LEN],
    recipient_pub: &[u8; KEY_LEN],
    info: &[u8],
) -> Result<'v, 's, (Zeroizing<[u8; 32]>, Zeroizing<[u8; NONCE_LEN]>)> {
    let mut kem_context = [0u8; KEY_LEN * 2];
    kem_context[..KEY_LEN].copy_from_slice(enc);
    kem_context[KEY_LEN..].copy_from_slice(recipient_pub);

    let eae_prk = labeled_extract(strand, KEM_SUITE_ID, b"", b"eae_prk", dh).await?;
    let shared_secret = labeled_expand(
        strand,
        KEM_SUITE_ID,
        &eae_prk,
        b"shared_secret",
        &kem_context,
        32,
    )
    .await?;

    let psk_id_hash = labeled_extract(strand, HPKE_SUITE_ID, b"", b"psk_id_hash", b"").await?;
    let info_hash = labeled_extract(strand, HPKE_SUITE_ID, b"", b"info_hash", info).await?;

    let mut ks_context = Vec::with_capacity(1 + 32 + 32);
    ks_context.push(HPKE_MODE_BASE);
    ks_context.extend_from_slice(&psk_id_hash);
    ks_context.extend_from_slice(&info_hash);

    let secret = labeled_extract(strand, HPKE_SUITE_ID, &shared_secret, b"secret", b"").await?;
    let key_vec = labeled_expand(strand, HPKE_SUITE_ID, &secret, b"key", &ks_context, 32).await?;
    let nonce_vec = labeled_expand(
        strand,
        HPKE_SUITE_ID,
        &secret,
        b"base_nonce",
        &ks_context,
        NONCE_LEN,
    )
    .await?;

    let mut key = Zeroizing::new([0u8; 32]);
    key.copy_from_slice(&key_vec);
    let mut nonce = Zeroizing::new([0u8; NONCE_LEN]);
    nonce.copy_from_slice(&nonce_vec);
    Ok((key, nonce))
}

fn create_public_key<'v, 'a>(
    global: State<'v, Global<'v>>,
    strand: &mut Strand<'v, '_>,
    inner: InnerPublicKey,
    out: Slot<'v, 'a>,
) {
    global.types.x25519_public_key.create_with_annex(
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
    global.types.x25519_private_key.create_with_annex(
        strand,
        PrivateKey,
        PrivateKeyAnnex { inner, global },
        out,
    );
}

impl<'v> Object<'v> for PublicKey {
    const NAME: &'v str = "PublicKey";
    const MODULE: &'v str = "crypto.x25519";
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
        let format = parse_x25519_key_format(strand, global, format.as_deref())?;
        let bytes = key_input_bytes(strand, &data, format)?;
        let arr: [u8; KEY_LEN] = match format {
            KeyFormat::Raw => bytes
                .as_slice()
                .try_into()
                .map_err(|_| Error::data(strand, "X25519 public key must be exactly 32 bytes"))?,
            KeyFormat::Der => decode_x25519_spki(&bytes).map_err(|e| e.into_error(strand))?,
            KeyFormat::Pem => {
                let text = bytes_as_utf8(strand, &bytes)?;
                let der = decode_pem(text, PEM_LABEL_PUBLIC).map_err(|e| e.into_error(strand))?;
                decode_x25519_spki(&der).map_err(|e| e.into_error(strand))?
            }
            KeyFormat::Openssh => unreachable!(),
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
        fmt!(
            strand,
            w,
            "<crypto.x25519.PublicKey {}>",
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
            .method("export", async move |this, strand, args, out| {
                let global = this.annex().global;
                let format_sym = global.syms.format;
                unpack!(strand, args => ?format_sym: format);
                let format = parse_x25519_key_format(strand, global, format.as_deref())?;
                let raw = *this.annex().inner.as_bytes();
                match format {
                    KeyFormat::Raw => strand.store(out, raw.as_slice()),
                    KeyFormat::Der => {
                        let der = encode_x25519_spki(&raw);
                        strand.store(out, der.as_slice());
                    }
                    KeyFormat::Pem => {
                        let der = encode_x25519_spki(&raw);
                        let pem = encode_pem(PEM_LABEL_PUBLIC, &der, 64);
                        strand.store(out, pem.as_str());
                    }
                    KeyFormat::Openssh => unreachable!(),
                }
                Ok(())
            })
            .method("seal", async move |this, strand, args, out| {
                let global = this.annex().global;
                let aad_sym = global.syms.aad;
                let info_sym = global.syms.info;
                unpack!(strand, args => plaintext, ?aad_sym: aad, ?info_sym: info);
                let pt = Zeroizing::new(as_bytes_vec(strand, &plaintext)?);
                let aad_bytes = optional_bytes(strand, aad.as_ref())?;
                let info_bytes = optional_bytes(strand, info.as_ref())?;

                let ephemeral = InnerPrivateKey::generate(strand).await?;
                let enc = ephemeral.public_key_bytes();
                let dh = ephemeral.shared_secret(strand, &this.annex().inner).await?;
                let (key, nonce) = hpke_derive_key_and_nonce(
                    strand,
                    &dh,
                    &enc,
                    this.annex().inner.as_bytes(),
                    &info_bytes,
                )
                .await?;
                let aes_sealed =
                    aes_gcm_backend::encrypt(strand, key.as_slice(), &nonce, &aad_bytes, &pt)
                        .await?;
                let mut sealed = Vec::with_capacity(KEY_LEN + aes_sealed.len() - NONCE_LEN);
                sealed.extend_from_slice(&enc);
                sealed.extend_from_slice(&aes_sealed[NONCE_LEN..]);
                strand.store(out, sealed.as_slice());
                Ok(())
            })
    }

    fn eq<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
    ) -> Result<'v, 's, bool> {
        if let Some(other) = this.annex().global.types.x25519_public_key.cast(other) {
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
    const MODULE: &'v str = "crypto.x25519";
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
        let format = parse_x25519_key_format(strand, global, format.as_deref())?;
        let password = parse_password(strand, password.as_deref(), format)?;
        let bytes = key_input_bytes(strand, &data, format)?;
        let mut decoded = match format {
            KeyFormat::Raw => {
                if bytes.len() != KEY_LEN {
                    return Err(Error::data(
                        strand,
                        "X25519 private key must be exactly 32 bytes",
                    ));
                }
                let mut seed = Zeroizing::new([0u8; KEY_LEN]);
                seed.copy_from_slice(&bytes);
                DecodedEd25519Private {
                    seed,
                    public_key: None,
                }
            }
            KeyFormat::Der => {
                let pkcs8 =
                    resolve_pkcs8_der(strand, &bytes, password.as_deref().map(Vec::as_slice))
                        .await?;
                decode_x25519_pkcs8(&pkcs8).map_err(|e| e.into_error(strand))?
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
                            "encrypted PKCS#8 private key requires a password",
                        ));
                    };
                    decrypt_pkcs8_der(strand, &der, pw).await?
                } else {
                    if password.is_some() {
                        return Err(Error::data(
                            strand,
                            "unexpected password for unencrypted private key",
                        ));
                    }
                    der
                };
                decode_x25519_pkcs8(&pkcs8).map_err(|e| e.into_error(strand))?
            }
            KeyFormat::Openssh => unreachable!(),
        };
        let inner = InnerPrivateKey::from_bytes(strand, &mut decoded.seed).await?;
        decoded.seed.zeroize();
        if let Some(expected_pub) = decoded.public_key
            && !bool::from(inner.public_key_bytes().ct_eq(&expected_pub))
        {
            return Err(Error::data(
                strand,
                "public key in encoded private key does not match private key",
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
        fmt!(strand, w, "<crypto.x25519.PrivateKey>")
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
            .method("shared_secret", async move |this, strand, args, out| {
                unpack!(strand, args => peer);
                let global = this.annex().global;
                let Some(peer_cast) = global.types.x25519_public_key.cast(&peer) else {
                    return Err(Error::type_error(strand, "expected crypto.x25519.PublicKey"));
                };
                let secret = with_instance!(strand, peer_cast, |peer_inst| {
                    this.annex()
                        .inner
                        .shared_secret(strand, &peer_inst.annex().inner)
                        .await?
                });
                strand.store(out, secret.as_slice());
                Ok(())
            })
            .method("open", async move |this, strand, args, out| {
                let global = this.annex().global;
                let aad_sym = global.syms.aad;
                let info_sym = global.syms.info;
                unpack!(strand, args => sealed, ?aad_sym: aad, ?info_sym: info);
                let sealed_bytes = bin_bytes(strand, &sealed)?;
                if sealed_bytes.len() < HPKE_MIN_SEALED_LEN {
                    return Err(Error::data(
                        strand,
                        "X25519 sealed data must be at least 48 bytes (32-byte ephemeral key + 16-byte tag)",
                    ));
                }
                let aad_bytes = optional_bytes(strand, aad.as_ref())?;
                let info_bytes = optional_bytes(strand, info.as_ref())?;

                let mut enc = [0u8; KEY_LEN];
                enc.copy_from_slice(&sealed_bytes[..KEY_LEN]);
                let Ok(peer) = InnerPublicKey::from_bytes(strand, enc).await else {
                    return Err(auth_error(strand, "HPKE decryption failed"));
                };
                let Ok(dh) = this.annex().inner.shared_secret(strand, &peer).await else {
                    return Err(auth_error(strand, "HPKE decryption failed"));
                };
                let (key, nonce) = hpke_derive_key_and_nonce(
                    strand,
                    &dh,
                    &enc,
                    &this.annex().inner.public_key_bytes(),
                    &info_bytes,
                )
                .await?;
                let mut aes_buf = Vec::with_capacity(NONCE_LEN + sealed_bytes.len() - KEY_LEN);
                aes_buf.extend_from_slice(&*nonce);
                aes_buf.extend_from_slice(&sealed_bytes[KEY_LEN..]);
                let mut pt =
                    aes_gcm_backend::decrypt(strand, key.as_slice(), &aad_bytes, &aes_buf).await?;
                strand.store(out, pt.as_slice());
                pt.zeroize();
                Ok(())
            })
            .method("export", async move |this, strand, args, out| {
                let global = this.annex().global;
                let format_sym = global.syms.format;
                let password_sym = global.syms.password;
                unpack!(strand, args => ?format_sym: format, ?password_sym: password);
                let format = parse_x25519_key_format(strand, global, format.as_deref())?;
                let password = parse_password(strand, password.as_deref(), format)?;
                match format {
                    KeyFormat::Raw => strand.store(out, this.annex().inner.as_bytes().as_slice()),
                    KeyFormat::Der => {
                        let der = encode_x25519_pkcs8(this.annex().inner.as_bytes());
                        if let Some(pw) = password.as_deref() {
                            let enc = encrypt_pkcs8_der(strand, der.as_slice(), pw).await?;
                            strand.store(out, enc.as_slice());
                        } else {
                            strand.store(out, der.as_slice());
                        }
                    }
                    KeyFormat::Pem => {
                        let der = encode_x25519_pkcs8(this.annex().inner.as_bytes());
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
                    KeyFormat::Openssh => unreachable!(),
                }
                Ok(())
            })
    }

    fn eq<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
    ) -> Result<'v, 's, bool> {
        if let Some(other) = this.annex().global.types.x25519_private_key.cast(other) {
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
        b"crypto.x25519.PrivateKey".hash(hasher);
        this.annex().inner.public_key_bytes().hash(hasher);
        Ok(())
    }
}
