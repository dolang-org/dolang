use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use der::{
    AnyRef, Decode, Encode, EncodeValue, FixedTag, Length, Reader, SliceReader, Tag, TagMode,
    TagNumber, Writer,
    asn1::{BitStringRef, ContextSpecific, Null, ObjectIdentifier, OctetStringRef, UintRef},
};
use dolang::runtime::{Error, Result, State, Strand, Value, value::View, with_slots};
use pkcs8::{
    EncryptedPrivateKeyInfo, PrivateKeyInfo,
    pkcs5::{self, pbes2},
    spki::{AlgorithmIdentifierRef, SubjectPublicKeyInfoRef},
};
use subtle::ConstantTimeEq;
use zeroize::{Zeroize, Zeroizing};

use crate::{
    crypto::{
        global::{Global, Tag as GlobalTag},
        module::as_secret_bytes,
        pbkdf2::Pbkdf2Hash,
    },
    crypto_backend::{
        aes_cbc, aes_ctr, aes_gcm,
        offload::{BackendError, offload},
        pbkdf2, random_bytes,
    },
};

/// Shared key encoding format vocabulary across asymmetric key modules.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyFormat {
    Raw,
    Der,
    Pem,
    Openssh,
}

impl KeyFormat {
    pub(crate) const fn is_text(self) -> bool {
        matches!(self, Self::Pem | Self::Openssh)
    }
}

pub(crate) enum KeyDecodeError {
    Data(String),
    Unsupported(String),
}

impl KeyDecodeError {
    pub(crate) fn into_error<'v, 's>(self, strand: &mut Strand<'v, 's>) -> Error<'v, 's> {
        match self {
            Self::Data(msg) => Error::data(strand, msg),
            Self::Unsupported(msg) => Error::unsupported(strand, msg),
        }
    }
}

/// Parses an optional `:format` symbol argument.
pub(crate) fn parse_key_format<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, Global<'v>>,
    format: Option<&Value<'v>>,
    default: KeyFormat,
) -> Result<'v, 's, KeyFormat> {
    let Some(format) = format else {
        return Ok(default);
    };
    match format.view(strand.vm()) {
        View::Sym(sym) if sym == global.syms.raw => Ok(KeyFormat::Raw),
        View::Sym(sym) if sym == global.syms.der => Ok(KeyFormat::Der),
        View::Sym(sym) if sym == global.syms.pem => Ok(KeyFormat::Pem),
        View::Sym(sym) if sym == global.syms.openssh => Ok(KeyFormat::Openssh),
        View::Sym(_) => Err(Error::value(
            strand,
            "format: expected :RAW:, :DER:, :PEM:, or :OPENSSH:",
        )),
        _ => Err(Error::type_error(strand, "format: expected Sym")),
    }
}

/// Extracts input bytes for key decoding, enforcing `Bin` for binary formats
/// and accepting `Str` or UTF-8 `Bin` for text formats.
pub(crate) fn key_input_bytes<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: &Value<'v>,
    format: KeyFormat,
) -> Result<'v, 's, Zeroizing<Vec<u8>>> {
    match (format.is_text(), value.view(strand.vm())) {
        (_, View::Bin(bin)) => Ok(Zeroizing::new(bin.to_vec())),
        (true, View::Str(s)) => Ok(Zeroizing::new(
            strand.access(|x| s.as_str(x).as_bytes().to_vec()),
        )),
        (false, _) => Err(Error::type_error(strand, "expected Bin")),
        (true, _) => Err(Error::type_error(strand, "expected Str or Bin")),
    }
}

/// Interprets text-format input bytes as UTF-8, raising `DataError` otherwise.
pub(crate) fn bytes_as_utf8<'v, 's, 'b>(
    strand: &mut Strand<'v, 's>,
    bytes: &'b [u8],
) -> Result<'v, 's, &'b str> {
    // Do not include raw bytes in the error message (may be secret key data).
    std::str::from_utf8(bytes)
        .map_err(|_| Error::data(strand, "encoded key is not valid UTF-8 text"))
}

const MAX_SSH_COMMENT_LEN: usize = 65_536;

/// Validates an optional `:comment` argument for `export`.
pub(crate) fn parse_export_comment<'v, 's>(
    strand: &mut Strand<'v, 's>,
    comment: Option<&Value<'v>>,
    format: KeyFormat,
    single_line: bool,
) -> Result<'v, 's, Option<String>> {
    let Some(comment) = comment else {
        return Ok(None);
    };
    if format != KeyFormat::Openssh {
        return Err(Error::value(
            strand,
            "comment: only supported for format: :OPENSSH:",
        ));
    }
    let text = match comment.view(strand.vm()) {
        View::Str(s) => strand.access(|x| s.as_str(x).to_owned()),
        _ => return Err(Error::type_error(strand, "comment: expected Str")),
    };
    if text.len() > MAX_SSH_COMMENT_LEN {
        return Err(Error::value(
            strand,
            format!("comment: exceeds maximum length of {MAX_SSH_COMMENT_LEN} bytes"),
        ));
    }
    if single_line && (text.contains('\r') || text.contains('\n')) {
        return Err(Error::value(
            strand,
            "comment: must not contain newline characters",
        ));
    }
    Ok(Some(text))
}

/// Validates an optional `:passphrase` argument for private key import/export.
pub(crate) fn parse_passphrase<'v, 's>(
    strand: &mut Strand<'v, 's>,
    passphrase: Option<&Value<'v>>,
    format: KeyFormat,
) -> Result<'v, 's, Option<Zeroizing<Vec<u8>>>> {
    let Some(passphrase) = passphrase else {
        return Ok(None);
    };
    if format == KeyFormat::Raw {
        return Err(Error::value(
            strand,
            "passphrase: not supported for format: :RAW:",
        ));
    }
    as_secret_bytes(strand, passphrase).map(Some)
}

const PBES2_DEFAULT_ITERATIONS: u32 = 600_000;
const PBES2_MAX_IMPORT_ITERATIONS: u32 = 10_000_000;
const PBES2_SALT_LEN: usize = 16;
const AES_CBC_IV_LEN: usize = 16;
const AES128_KEY_LEN: usize = 16;
const AES256_KEY_LEN: usize = 32;

/// Encrypts plaintext PKCS#8 `PrivateKeyInfo` DER into an RFC 8018 PBES2
/// `EncryptedPrivateKeyInfo` DER using PBKDF2-HMAC-SHA256 (600,000 iterations)
/// and AES-256-CBC.
pub(crate) async fn encrypt_pkcs8_der<'v, 's>(
    strand: &mut Strand<'v, 's>,
    pkcs8_der: &[u8],
    password: &[u8],
) -> Result<'v, 's, Vec<u8>> {
    let mut salt = [0u8; PBES2_SALT_LEN];
    let mut iv = [0u8; AES_CBC_IV_LEN];
    random_bytes(strand, &mut salt)?;
    random_bytes(strand, &mut iv)?;

    let key = Zeroizing::new(
        pbkdf2::derive(
            strand,
            Pbkdf2Hash::Sha256,
            password,
            &salt,
            PBES2_DEFAULT_ITERATIONS,
            AES256_KEY_LEN,
        )
        .await?,
    );
    let ciphertext = aes_cbc::encrypt(strand, &key, &iv, pkcs8_der).await?;
    let params = pbes2::Parameters::pbkdf2_sha256_aes256cbc(PBES2_DEFAULT_ITERATIONS, &salt, &iv)
        .map_err(|e| {
        Error::runtime(strand, format!("failed to construct PBES2 parameters: {e}"))
    })?;
    let enc_info = EncryptedPrivateKeyInfo {
        encryption_algorithm: params.into(),
        encrypted_data: &ciphertext,
    };
    enc_info.to_der().map_err(|e| {
        Error::runtime(
            strand,
            format!("failed to encode encrypted PKCS#8 DER: {e}"),
        )
    })
}

/// Returns `true` if `der` is a structurally valid `EncryptedPrivateKeyInfo`
/// envelope (`SEQUENCE { AlgorithmIdentifier, OCTET STRING }`) with a valid
/// outer algorithm OID (used to distinguish unsupported OIDs from malformed DER).
fn is_valid_encrypted_pkcs8_envelope(der: &[u8]) -> bool {
    let Ok(mut reader) = SliceReader::new(der) else {
        return false;
    };
    let ok = reader.sequence(|seq| {
        let _alg = AlgorithmIdentifierRef::decode(seq)?;
        let _data = OctetStringRef::decode(seq)?;
        Ok(())
    });
    ok.is_ok() && reader.is_finished()
}

/// Decrypts an RFC 8018 PBES2 `EncryptedPrivateKeyInfo` DER into plaintext
/// PKCS#8 `PrivateKeyInfo` DER.
pub(crate) async fn decrypt_pkcs8_der<'v, 's>(
    strand: &mut Strand<'v, 's>,
    der: &[u8],
    password: &[u8],
) -> Result<'v, 's, Zeroizing<Vec<u8>>> {
    let enc_info = EncryptedPrivateKeyInfo::from_der(der).map_err(|e| match e.kind() {
        der::ErrorKind::OidUnknown { oid } => Error::unsupported(
            strand,
            format!("unsupported PKCS#8 encryption algorithm OID {oid}"),
        ),
        der::ErrorKind::Value {
            tag: der::Tag::ObjectIdentifier,
        } if is_valid_encrypted_pkcs8_envelope(der) => {
            Error::unsupported(strand, "unsupported PKCS#8 encryption algorithm")
        }
        _ => Error::data(strand, format!("invalid encrypted PKCS#8 DER: {e}")),
    })?;

    let pbes2_params = match enc_info.encryption_algorithm {
        pkcs5::EncryptionScheme::Pbes2(params) => params,
        _ => {
            return Err(Error::unsupported(
                strand,
                "unsupported PKCS#8 encryption scheme (only PBES2 is supported)",
            ));
        }
    };

    let pbkdf2_params = match pbes2_params.kdf {
        pbes2::Kdf::Pbkdf2(params) => params,
        pbes2::Kdf::Scrypt(_) => {
            return Err(Error::unsupported(
                strand,
                "unsupported PBES2 KDF: scrypt is not supported",
            ));
        }
        _ => {
            return Err(Error::unsupported(
                strand,
                "unsupported PBES2 KDF (only PBKDF2 is supported)",
            ));
        }
    };

    if pbkdf2_params.iteration_count == 0 {
        return Err(Error::data(
            strand,
            "PBES2 PBKDF2 iteration count must be at least 1",
        ));
    }
    if pbkdf2_params.iteration_count > PBES2_MAX_IMPORT_ITERATIONS {
        return Err(Error::unsupported(
            strand,
            format!(
                "PBES2 PBKDF2 iteration count {} exceeds maximum supported ({PBES2_MAX_IMPORT_ITERATIONS})",
                pbkdf2_params.iteration_count
            ),
        ));
    }

    let hash = match pbkdf2_params.prf {
        pbes2::Pbkdf2Prf::HmacWithSha1 => Pbkdf2Hash::Sha1,
        pbes2::Pbkdf2Prf::HmacWithSha256 => Pbkdf2Hash::Sha256,
        pbes2::Pbkdf2Prf::HmacWithSha384 => Pbkdf2Hash::Sha384,
        pbes2::Pbkdf2Prf::HmacWithSha512 => Pbkdf2Hash::Sha512,
        other => {
            return Err(Error::unsupported(
                strand,
                format!("unsupported PBES2 PBKDF2 PRF {other:?}"),
            ));
        }
    };

    let (key_len, iv) = match pbes2_params.encryption {
        pbes2::EncryptionScheme::Aes128Cbc { iv } => (AES128_KEY_LEN, *iv),
        pbes2::EncryptionScheme::Aes256Cbc { iv } => (AES256_KEY_LEN, *iv),
        pbes2::EncryptionScheme::Aes192Cbc { .. } => {
            return Err(Error::unsupported(
                strand,
                "unsupported PBES2 cipher: AES-192-CBC is not supported",
            ));
        }
        _ => {
            return Err(Error::unsupported(
                strand,
                "unsupported PBES2 cipher (only AES-128-CBC and AES-256-CBC are supported)",
            ));
        }
    };

    if let Some(specified_len) = pbkdf2_params.key_length
        && usize::from(specified_len) != key_len
    {
        return Err(Error::data(
            strand,
            format!(
                "PBES2 PBKDF2 keyLength ({specified_len}) does not match cipher key length ({key_len})"
            ),
        ));
    }

    if enc_info.encrypted_data.is_empty() || !enc_info.encrypted_data.len().is_multiple_of(16) {
        return Err(Error::data(
            strand,
            "encrypted PKCS#8 ciphertext must be a non-empty multiple of 16 bytes",
        ));
    }

    let key = Zeroizing::new(
        pbkdf2::derive(
            strand,
            hash,
            password,
            pbkdf2_params.salt,
            pbkdf2_params.iteration_count,
            key_len,
        )
        .await?,
    );

    match aes_cbc::decrypt(strand, &key, &iv, enc_info.encrypted_data).await? {
        Some(plaintext) => Ok(plaintext),
        None => Err(Error::data(
            strand,
            "failed to decrypt PKCS#8 private key (wrong passphrase or corrupted data)",
        )),
    }
}

/// Inspects a PKCS#8 DER document (`PrivateKeyInfo` vs `EncryptedPrivateKeyInfo`)
/// and decrypts it when encrypted, enforcing `:password` presence/absence.
pub(crate) async fn resolve_pkcs8_der<'v, 's>(
    strand: &mut Strand<'v, 's>,
    der: &[u8],
    password: Option<&[u8]>,
) -> Result<'v, 's, Zeroizing<Vec<u8>>> {
    let first_tag = (|| -> der::Result<Option<Tag>> {
        let mut root = SliceReader::new(der)?;
        let tag = root.sequence(|seq| {
            let tag = seq.peek_tag().ok();
            seq.read_slice(seq.remaining_len())?;
            Ok(tag)
        })?;
        root.finish(tag)
    })()
    .map_err(|e| Error::data(strand, format!("invalid PKCS#8 DER: {e}")))?;

    match first_tag {
        Some(Tag::Sequence) => {
            let Some(pw) = password else {
                return Err(Error::data(
                    strand,
                    "encrypted PKCS#8 private key requires a passphrase",
                ));
            };
            decrypt_pkcs8_der(strand, der, pw).await
        }
        Some(Tag::Integer) => {
            if password.is_some() {
                return Err(Error::data(
                    strand,
                    "unexpected passphrase for unencrypted private key",
                ));
            }
            Ok(Zeroizing::new(der.to_vec()))
        }
        _ => Err(Error::data(strand, "invalid PKCS#8 DER structure")),
    }
}

// ---------------------------------------------------------------------------
// ASN.1 DER helpers
// ---------------------------------------------------------------------------

fn der_data_err(label: &str, err: der::Error) -> KeyDecodeError {
    KeyDecodeError::Data(format!("invalid DER {label}: {err}"))
}

fn uint_ref(bytes: &[u8]) -> UintRef<'_> {
    let mag = strip_leading_zeros(bytes);
    UintRef::new(if mag.is_empty() { &[0] } else { mag }).expect("valid DER unsigned integer")
}

fn decode_uint_be_32<'a>(
    reader: &mut impl Reader<'a>,
    label: &str,
) -> std::result::Result<[u8; 32], KeyDecodeError> {
    let uint = UintRef::decode(reader).map_err(|e| der_data_err(label, e))?;
    let mag = uint.as_bytes();
    if mag.len() > 32 {
        return Err(KeyDecodeError::Data(format!(
            "DER integer {label} exceeds 32 bytes"
        )));
    }
    let mut out = [0u8; 32];
    out[32 - mag.len()..].copy_from_slice(mag);
    Ok(out)
}

pub(crate) fn format_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

/// Parses an optional `:format` symbol argument for ECDSA signatures (`:RAW:` or `:DER:`).
pub(crate) fn parse_signature_format<'v, 's>(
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
        View::Sym(_) => Err(Error::value(strand, "format: expected :RAW: or :DER:")),
        _ => Err(Error::type_error(strand, "format: expected Sym")),
    }
}

// ---------------------------------------------------------------------------
// RFC 8410 Curve25519 (Ed25519 & X25519) DER (SPKI / PKCS#8)
// ---------------------------------------------------------------------------

/// OID `1.3.101.110` (`id-X25519`, RFC 8410).
const OID_X25519: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.3.101.110");

/// OID `1.3.101.112` (`id-Ed25519`, RFC 8410).
const OID_ED25519: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.3.101.112");

fn curve25519_alg_id(oid: ObjectIdentifier) -> AlgorithmIdentifierRef<'static> {
    AlgorithmIdentifierRef {
        oid,
        parameters: None,
    }
}

fn check_curve25519_alg_id(
    alg: AlgorithmIdentifierRef<'_>,
    expected_oid: ObjectIdentifier,
    alg_name: &str,
) -> std::result::Result<(), KeyDecodeError> {
    if alg.oid != expected_oid {
        return Err(KeyDecodeError::Data(format!(
            "DER AlgorithmIdentifier is not {alg_name}"
        )));
    }
    if alg.parameters.is_some() {
        return Err(KeyDecodeError::Data(format!(
            "{alg_name} DER AlgorithmIdentifier must omit parameters"
        )));
    }
    Ok(())
}

fn encode_curve25519_spki(oid: ObjectIdentifier, pub_key: &[u8; 32]) -> Vec<u8> {
    let spki = SubjectPublicKeyInfoRef {
        algorithm: curve25519_alg_id(oid),
        subject_public_key: BitStringRef::from_bytes(pub_key).expect("valid bit string"),
    };
    spki.to_der().expect("valid Curve25519 SPKI")
}

fn decode_curve25519_spki(
    der: &[u8],
    expected_oid: ObjectIdentifier,
    alg_name: &str,
) -> std::result::Result<[u8; 32], KeyDecodeError> {
    let spki = SubjectPublicKeyInfoRef::from_der(der).map_err(|e| der_data_err("SPKI", e))?;
    check_curve25519_alg_id(spki.algorithm, expected_oid, alg_name)?;
    let key_bytes = spki
        .subject_public_key
        .as_bytes()
        .ok_or_else(|| KeyDecodeError::Data("DER BIT STRING must have 0 unused bits".into()))?;
    key_bytes.try_into().map_err(|_| {
        KeyDecodeError::Data(format!(
            "{alg_name} SPKI public key must be exactly 32 bytes"
        ))
    })
}

fn encode_curve25519_pkcs8(oid: ObjectIdentifier, raw: &[u8; 32]) -> Zeroizing<Vec<u8>> {
    let inner = Zeroizing::new(
        OctetStringRef::new(raw)
            .expect("valid octet string")
            .to_der()
            .expect("valid CurvePrivateKey"),
    );
    let info = PrivateKeyInfo::new(curve25519_alg_id(oid), &inner);
    Zeroizing::new(info.to_der().expect("valid Curve25519 PKCS#8"))
}

/// Decoded Ed25519 private key material and optional embedded public key.
pub(crate) struct DecodedEd25519Private {
    pub(crate) seed: Zeroizing<[u8; 32]>,
    pub(crate) public_key: Option<[u8; 32]>,
}

fn decode_curve25519_pkcs8(
    der: &[u8],
    expected_oid: ObjectIdentifier,
    alg_name: &str,
) -> std::result::Result<DecodedEd25519Private, KeyDecodeError> {
    let info = PrivateKeyInfo::from_der(der).map_err(|e| der_data_err("PKCS#8", e))?;
    check_curve25519_alg_id(info.algorithm, expected_oid, alg_name)?;

    let seed_octets = OctetStringRef::from_der(info.private_key)
        .map_err(|e| der_data_err("CurvePrivateKey", e))?;
    let seed_slice = seed_octets.as_bytes();
    let mut seed = Zeroizing::new([0u8; 32]);
    if seed_slice.len() != 32 {
        return Err(KeyDecodeError::Data(format!(
            "{alg_name} PKCS#8 private key must be exactly 32 bytes"
        )));
    }
    seed.copy_from_slice(seed_slice);

    let embedded_pub = match info.public_key {
        Some(pub_bytes) => {
            let arr: [u8; 32] = pub_bytes.try_into().map_err(|_| {
                KeyDecodeError::Data(format!(
                    "{alg_name} PKCS#8 embedded public key must be exactly 32 bytes"
                ))
            })?;
            Some(arr)
        }
        None => None,
    };

    Ok(DecodedEd25519Private {
        seed,
        public_key: embedded_pub,
    })
}

pub(crate) fn encode_ed25519_spki(pub_key: &[u8; 32]) -> Vec<u8> {
    encode_curve25519_spki(OID_ED25519, pub_key)
}

pub(crate) fn decode_ed25519_spki(der: &[u8]) -> std::result::Result<[u8; 32], KeyDecodeError> {
    decode_curve25519_spki(der, OID_ED25519, "Ed25519")
}

pub(crate) fn encode_ed25519_pkcs8(seed: &[u8; 32]) -> Zeroizing<Vec<u8>> {
    encode_curve25519_pkcs8(OID_ED25519, seed)
}

pub(crate) fn decode_ed25519_pkcs8(
    der: &[u8],
) -> std::result::Result<DecodedEd25519Private, KeyDecodeError> {
    decode_curve25519_pkcs8(der, OID_ED25519, "Ed25519")
}

pub(crate) fn encode_x25519_spki(pub_key: &[u8; 32]) -> Vec<u8> {
    encode_curve25519_spki(OID_X25519, pub_key)
}

pub(crate) fn decode_x25519_spki(der: &[u8]) -> std::result::Result<[u8; 32], KeyDecodeError> {
    decode_curve25519_spki(der, OID_X25519, "X25519")
}

pub(crate) fn encode_x25519_pkcs8(scalar: &[u8; 32]) -> Zeroizing<Vec<u8>> {
    encode_curve25519_pkcs8(OID_X25519, scalar)
}

pub(crate) fn decode_x25519_pkcs8(
    der: &[u8],
) -> std::result::Result<DecodedEd25519Private, KeyDecodeError> {
    decode_curve25519_pkcs8(der, OID_X25519, "X25519")
}

// ---------------------------------------------------------------------------
// RFC 7468 PEM framing
// ---------------------------------------------------------------------------

pub(crate) const PEM_LABEL_PUBLIC: &str = "PUBLIC KEY";
pub(crate) const PEM_LABEL_PRIVATE: &str = "PRIVATE KEY";
pub(crate) const PEM_LABEL_ENCRYPTED_PRIVATE: &str = "ENCRYPTED PRIVATE KEY";
pub(crate) const PEM_LABEL_CERTIFICATE: &str = "CERTIFICATE";
pub(crate) const PEM_LABEL_CSR: &str = "CERTIFICATE REQUEST";
pub(crate) const PEM_LABEL_NEW_CSR: &str = "NEW CERTIFICATE REQUEST";
const PEM_LABEL_OPENSSH_PRIVATE: &str = "OPENSSH PRIVATE KEY";

pub(crate) fn encode_pem(label: &str, der: &[u8], line_len: usize) -> String {
    let b64 = Zeroizing::new(BASE64.encode(der));
    let mut out =
        String::with_capacity(b64.len() + label.len() * 2 + 32 + (b64.len() / line_len) + 2);
    out.push_str("-----BEGIN ");
    out.push_str(label);
    out.push_str("-----\n");
    for chunk in b64.as_bytes().chunks(line_len) {
        out.push_str(std::str::from_utf8(chunk).expect("base64 is ASCII"));
        out.push('\n');
    }
    out.push_str("-----END ");
    out.push_str(label);
    out.push_str("-----\n");
    out
}

pub(crate) fn decode_pem_any(
    text: &str,
    expected_labels: &[&'static str],
    reject_encrypted_private: bool,
) -> std::result::Result<(&'static str, Zeroizing<Vec<u8>>), KeyDecodeError> {
    let trimmed = text.trim_matches(|c: char| c.is_ascii_whitespace());
    let Some(after_begin) = trimmed.strip_prefix("-----BEGIN ") else {
        return Err(KeyDecodeError::Data("missing PEM BEGIN marker".into()));
    };
    let Some((begin_label, rest)) = after_begin.split_once("-----") else {
        return Err(KeyDecodeError::Data("malformed PEM BEGIN marker".into()));
    };
    let rest = if let Some(r) = rest.strip_prefix("\r\n") {
        r
    } else if let Some(r) = rest.strip_prefix('\n') {
        r
    } else {
        return Err(KeyDecodeError::Data(
            "expected newline after PEM BEGIN marker".into(),
        ));
    };

    let Some(body_and_end) = rest.strip_suffix("-----") else {
        return Err(KeyDecodeError::Data("missing PEM END marker".into()));
    };
    let Some((body, end_label)) = body_and_end.rsplit_once("-----END ") else {
        return Err(KeyDecodeError::Data("missing PEM END marker".into()));
    };
    if !body.is_empty() && !body.ends_with('\n') {
        return Err(KeyDecodeError::Data(
            "expected newline before PEM END marker".into(),
        ));
    }
    if begin_label != end_label {
        return Err(KeyDecodeError::Data(format!(
            "mismatched PEM markers: BEGIN {begin_label}, END {end_label}"
        )));
    }
    for line in body.lines() {
        let trimmed_line = line.trim();
        if trimmed_line.is_empty() {
            break;
        }
        if trimmed_line.starts_with("Proc-Type:") || trimmed_line.starts_with("DEK-Info:") {
            return Err(KeyDecodeError::Unsupported(
                "legacy PEM encryption (Proc-Type: 4,ENCRYPTED) is not supported".into(),
            ));
        }
        if !trimmed_line.contains(':') {
            break;
        }
    }
    if reject_encrypted_private && begin_label == PEM_LABEL_ENCRYPTED_PRIVATE {
        return Err(KeyDecodeError::Unsupported(
            "encrypted PKCS#8 private keys are not supported".into(),
        ));
    }
    let Some(&matched_label) = expected_labels.iter().find(|&&l| l == begin_label) else {
        return Err(KeyDecodeError::Data(format!(
            "unexpected PEM label {begin_label:?}, expected {}",
            expected_labels.join(" or ")
        )));
    };

    let mut clean = Zeroizing::new(Vec::with_capacity(body.len()));
    for &b in body.as_bytes() {
        if !matches!(b, b' ' | b'\t' | b'\r' | b'\n' | 0x0b | 0x0c) {
            clean.push(b);
        }
    }
    let mut decoded = Zeroizing::new(Vec::new());
    BASE64
        .decode_vec(&*clean, &mut decoded)
        .map_err(|_| KeyDecodeError::Data("invalid base64 in PEM body".into()))?;
    Ok((matched_label, decoded))
}

pub(crate) fn decode_pem(
    text: &str,
    expected_label: &'static str,
) -> std::result::Result<Zeroizing<Vec<u8>>, KeyDecodeError> {
    let (_, der) = decode_pem_any(text, &[expected_label], expected_label == PEM_LABEL_PRIVATE)?;
    Ok(der)
}

/// Decodes a multi-block PEM bundle (such as a certificate chain or CA bundle).
///
/// Leading, trailing, and inter-block non-PEM comment lines are ignored (as in
/// RFC 7468 / OpenSSL certificate bundles). Every PEM block present must have
/// `expected_label` and valid base64, and at least one block must be present.
pub(crate) fn decode_pem_bundle(
    text: &str,
    expected_label: &'static str,
) -> std::result::Result<Vec<Vec<u8>>, KeyDecodeError> {
    let mut blocks = Vec::new();
    let mut rest = text;
    while let Some(begin_pos) = rest.find("-----BEGIN ") {
        // Ensure the BEGIN marker starts at the beginning of a line.
        if begin_pos > 0 && !rest[..begin_pos].ends_with('\n') {
            return Err(KeyDecodeError::Data(
                "PEM BEGIN marker must start on its own line".into(),
            ));
        }
        let from_begin = &rest[begin_pos..];
        let Some(end_rel) = from_begin.find("-----END ") else {
            return Err(KeyDecodeError::Data("missing PEM END marker".into()));
        };
        let after_end_prefix = &from_begin[end_rel + "-----END ".len()..];
        let Some(end_close) = after_end_prefix.find("-----") else {
            return Err(KeyDecodeError::Data("malformed PEM END marker".into()));
        };
        let block_end = end_rel + "-----END ".len() + end_close + "-----".len();
        let trailing = &from_begin[block_end..];
        let advance = if trailing.starts_with("\r\n") {
            block_end + 2
        } else if trailing.starts_with('\n') {
            block_end + 1
        } else if trailing.is_empty() {
            block_end
        } else {
            return Err(KeyDecodeError::Data(
                "expected newline after PEM END marker".into(),
            ));
        };
        let block = &from_begin[..block_end];
        let der = decode_pem(block, expected_label)?;
        blocks.push(der.to_vec());
        rest = &from_begin[advance..];
    }
    if blocks.is_empty() {
        return Err(KeyDecodeError::Data("no PEM blocks found".into()));
    }
    Ok(blocks)
}

// ---------------------------------------------------------------------------
// OpenSSH wire framing (RFC 4251 / RFC 8709 / PROTOCOL.key)
// ---------------------------------------------------------------------------

const SSH_ED25519_NAME: &[u8] = b"ssh-ed25519";
const OPENSSH_KEY_V1_MAGIC: &[u8] = b"openssh-key-v1\0";
const OPENSSH_NONE: &[u8] = b"none";
const OPENSSH_KDF_BCRYPT: &[u8] = b"bcrypt";
const OPENSSH_CIPHER_AES128_CTR: &[u8] = b"aes128-ctr";
const OPENSSH_CIPHER_AES256_CTR: &[u8] = b"aes256-ctr";
const OPENSSH_CIPHER_AES128_GCM: &[u8] = b"aes128-gcm@openssh.com";
const OPENSSH_CIPHER_AES256_GCM: &[u8] = b"aes256-gcm@openssh.com";
const OPENSSH_BCRYPT_SALT_LEN: usize = 16;
const OPENSSH_DEFAULT_BCRYPT_ROUNDS: u32 = 32;
const OPENSSH_MAX_IMPORT_BCRYPT_ROUNDS: u32 = 1_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpenSshCipher {
    Aes128Ctr,
    Aes256Ctr,
    Aes128Gcm,
    Aes256Gcm,
}

impl OpenSshCipher {
    fn from_name(name: &[u8]) -> Option<Self> {
        match name {
            OPENSSH_CIPHER_AES128_CTR => Some(Self::Aes128Ctr),
            OPENSSH_CIPHER_AES256_CTR => Some(Self::Aes256Ctr),
            OPENSSH_CIPHER_AES128_GCM => Some(Self::Aes128Gcm),
            OPENSSH_CIPHER_AES256_GCM => Some(Self::Aes256Gcm),
            _ => None,
        }
    }

    const fn block_size(self) -> usize {
        16
    }

    const fn key_len(self) -> usize {
        match self {
            Self::Aes128Ctr | Self::Aes128Gcm => 16,
            Self::Aes256Ctr | Self::Aes256Gcm => 32,
        }
    }

    const fn iv_len(self) -> usize {
        match self {
            Self::Aes128Ctr | Self::Aes256Ctr => 16,
            Self::Aes128Gcm | Self::Aes256Gcm => 12,
        }
    }

    const fn auth_len(self) -> usize {
        match self {
            Self::Aes128Ctr | Self::Aes256Ctr => 0,
            Self::Aes128Gcm | Self::Aes256Gcm => 16,
        }
    }
}

async fn derive_bcrypt_pbkdf<'v, 's>(
    strand: &mut Strand<'v, 's>,
    password: &[u8],
    salt: &[u8],
    rounds: u32,
    out_len: usize,
) -> Result<'v, 's, Zeroizing<Vec<u8>>> {
    let pw = Zeroizing::new(password.to_vec());
    let salt_owned = salt.to_vec();
    offload(move || {
        let mut out = Zeroizing::new(vec![0u8; out_len]);
        bcrypt_pbkdf::bcrypt_pbkdf(&pw, &salt_owned, rounds, &mut out)
            .map(|()| out)
            .map_err(|e| BackendError::runtime(format!("bcrypt-pbkdf derivation failed: {e}")))
    })
    .await
    .map_err(|e| e.into_error(strand))
}

async fn encode_openssh_private_container<'v, 's>(
    strand: &mut Strand<'v, 's>,
    pub_blob: &[u8],
    priv_body: &[u8],
    checkint: u32,
    comment: &str,
    password: Option<&[u8]>,
) -> Result<'v, 's, Zeroizing<String>> {
    let block_size = if password.is_some() { 16 } else { 8 };
    let unpadded_len = 8 + priv_body.len() + 4 + comment.len();
    let pad = (block_size - (unpadded_len % block_size)) % block_size;
    let mut priv_writer = SshWriter::with_capacity(unpadded_len + pad);
    priv_writer.write_u32(checkint);
    priv_writer.write_u32(checkint);
    priv_writer.buf.extend_from_slice(priv_body);
    priv_writer.write_bytes(comment.as_bytes());
    let mut priv_blob = priv_writer.into_inner();
    for i in 1..=pad {
        priv_blob.push(i as u8);
    }

    let payload = if let Some(pw) = password {
        if pw.is_empty() {
            return Err(Error::value(
                strand,
                "passphrase: must not be empty for encrypted OpenSSH private keys",
            ));
        }
        let mut salt = [0u8; OPENSSH_BCRYPT_SALT_LEN];
        random_bytes(strand, &mut salt)?;
        let mut kdf_opts_writer = SshWriter::with_capacity(4 + salt.len() + 4);
        kdf_opts_writer.write_bytes(&salt);
        kdf_opts_writer.write_u32(OPENSSH_DEFAULT_BCRYPT_ROUNDS);
        let kdf_opts = kdf_opts_writer.into_inner();

        let key_iv =
            derive_bcrypt_pbkdf(strand, pw, &salt, OPENSSH_DEFAULT_BCRYPT_ROUNDS, 32 + 16).await?;
        let key = &key_iv[..32];
        let iv: &[u8; 16] = key_iv[32..48].try_into().expect("16-byte IV");
        let encrypted = aes_ctr::apply(strand, key, iv, &priv_blob).await?;

        let cap = OPENSSH_KEY_V1_MAGIC.len()
            + 4
            + OPENSSH_CIPHER_AES256_CTR.len()
            + 4
            + OPENSSH_KDF_BCRYPT.len()
            + 4
            + kdf_opts.len()
            + 4
            + 4
            + pub_blob.len()
            + 4
            + encrypted.len();
        let mut p = SshWriter::with_capacity(cap);
        p.buf.extend_from_slice(OPENSSH_KEY_V1_MAGIC);
        p.write_bytes(OPENSSH_CIPHER_AES256_CTR);
        p.write_bytes(OPENSSH_KDF_BCRYPT);
        p.write_bytes(&kdf_opts);
        p.write_u32(1);
        p.write_bytes(pub_blob);
        p.write_bytes(&encrypted);
        p
    } else {
        let cap = OPENSSH_KEY_V1_MAGIC.len()
            + 4
            + OPENSSH_NONE.len()
            + 4
            + OPENSSH_NONE.len()
            + 4
            + 4
            + 4
            + pub_blob.len()
            + 4
            + priv_blob.len();
        let mut p = SshWriter::with_capacity(cap);
        p.buf.extend_from_slice(OPENSSH_KEY_V1_MAGIC);
        p.write_bytes(OPENSSH_NONE);
        p.write_bytes(OPENSSH_NONE);
        p.write_bytes(&[]);
        p.write_u32(1);
        p.write_bytes(pub_blob);
        p.write_bytes(&priv_blob);
        p
    };
    let payload_bytes = payload.into_inner();
    Ok(Zeroizing::new(encode_pem(
        PEM_LABEL_OPENSSH_PRIVATE,
        &payload_bytes,
        70,
    )))
}

struct DecodedOpenSshContainer {
    pub_blob: Vec<u8>,
    priv_blob: Zeroizing<Vec<u8>>,
    block_size: usize,
}

async fn decode_openssh_private_container<'v, 's>(
    strand: &mut Strand<'v, 's>,
    text: &str,
    password: Option<&[u8]>,
) -> Result<'v, 's, DecodedOpenSshContainer> {
    let payload = decode_pem(text, PEM_LABEL_OPENSSH_PRIVATE).map_err(|e| e.into_error(strand))?;
    let Some(rest) = payload.strip_prefix(OPENSSH_KEY_V1_MAGIC) else {
        return Err(Error::data(strand, "invalid OpenSSH key magic"));
    };
    let mut r = SshReader::new(rest);
    let cipher_bytes = r.read_bytes().map_err(|e| e.into_error(strand))?;
    let kdf_bytes = r.read_bytes().map_err(|e| e.into_error(strand))?;
    let kdf_opts = r.read_bytes().map_err(|e| e.into_error(strand))?;
    let num_keys = r.read_u32().map_err(|e| e.into_error(strand))?;
    if num_keys != 1 {
        return Err(Error::data(
            strand,
            format!("expected 1 key in OpenSSH private key file, got {num_keys}"),
        ));
    }
    let pub_blob = r.read_bytes().map_err(|e| e.into_error(strand))?.to_vec();
    let enc_priv_blob = r.read_bytes().map_err(|e| e.into_error(strand))?;

    if cipher_bytes == OPENSSH_NONE && kdf_bytes == OPENSSH_NONE {
        if !kdf_opts.is_empty() {
            return Err(Error::data(
                strand,
                "unexpected kdf options for unencrypted OpenSSH key",
            ));
        }
        if password.is_some() {
            return Err(Error::data(
                strand,
                "unexpected passphrase for unencrypted private key",
            ));
        }
        r.finish("private key container")
            .map_err(|e| e.into_error(strand))?;
        if !enc_priv_blob.len().is_multiple_of(8) {
            return Err(Error::data(
                strand,
                "OpenSSH private key block is not aligned to cipher block size",
            ));
        }
        return Ok(DecodedOpenSshContainer {
            pub_blob,
            priv_blob: Zeroizing::new(enc_priv_blob.to_vec()),
            block_size: 8,
        });
    }

    if cipher_bytes == OPENSSH_NONE || kdf_bytes == OPENSSH_NONE {
        return Err(Error::data(
            strand,
            "invalid OpenSSH private key cipher/KDF combination",
        ));
    }

    let Some(pw) = password else {
        return Err(Error::data(
            strand,
            "encrypted OpenSSH private key requires a passphrase",
        ));
    };

    let Some(cipher) = OpenSshCipher::from_name(cipher_bytes) else {
        let name = String::from_utf8_lossy(cipher_bytes);
        return Err(Error::unsupported(
            strand,
            format!("unsupported OpenSSH private key cipher {name:?}"),
        ));
    };

    if kdf_bytes != OPENSSH_KDF_BCRYPT {
        let name = String::from_utf8_lossy(kdf_bytes);
        return Err(Error::unsupported(
            strand,
            format!("unsupported OpenSSH private key KDF {name:?}"),
        ));
    }

    let mut kr = SshReader::new(kdf_opts);
    let salt = kr.read_bytes().map_err(|e| e.into_error(strand))?;
    let rounds = kr.read_u32().map_err(|e| e.into_error(strand))?;
    kr.finish("bcrypt KDF options")
        .map_err(|e| e.into_error(strand))?;

    if salt.is_empty() {
        return Err(Error::data(
            strand,
            "OpenSSH bcrypt KDF salt must not be empty",
        ));
    }
    if rounds == 0 {
        return Err(Error::data(
            strand,
            "OpenSSH bcrypt KDF rounds must be at least 1",
        ));
    }
    if rounds > OPENSSH_MAX_IMPORT_BCRYPT_ROUNDS {
        return Err(Error::unsupported(
            strand,
            format!(
                "OpenSSH bcrypt KDF rounds ({rounds}) exceeds maximum supported ({OPENSSH_MAX_IMPORT_BCRYPT_ROUNDS})"
            ),
        ));
    }

    let auth_tag = if cipher.auth_len() == 0 {
        r.finish("private key container")
            .map_err(|e| e.into_error(strand))?;
        None
    } else {
        let rem = r.remaining();
        if rem.len() != cipher.auth_len() {
            return Err(Error::data(
                strand,
                "missing or invalid OpenSSH AEAD authentication tag",
            ));
        }
        Some(rem)
    };

    let block_size = cipher.block_size();
    if enc_priv_blob.is_empty() || !enc_priv_blob.len().is_multiple_of(block_size) {
        return Err(Error::data(
            strand,
            "OpenSSH private key block is not aligned to cipher block size",
        ));
    }

    if pw.is_empty() {
        return Err(Error::data(
            strand,
            "failed to decrypt OpenSSH private key (wrong passphrase or corrupted data)",
        ));
    }

    let key_iv =
        derive_bcrypt_pbkdf(strand, pw, salt, rounds, cipher.key_len() + cipher.iv_len()).await?;
    let key = &key_iv[..cipher.key_len()];
    let iv = &key_iv[cipher.key_len()..];

    let priv_blob = match cipher {
        OpenSshCipher::Aes128Ctr | OpenSshCipher::Aes256Ctr => {
            let iv_arr: &[u8; 16] = iv.try_into().expect("16-byte CTR IV");
            aes_ctr::apply(strand, key, iv_arr, enc_priv_blob).await?
        }
        OpenSshCipher::Aes128Gcm | OpenSshCipher::Aes256Gcm => {
            let tag = auth_tag.expect("AEAD tag validated");
            let mut sealed = Vec::with_capacity(iv.len() + enc_priv_blob.len() + tag.len());
            sealed.extend_from_slice(iv);
            sealed.extend_from_slice(enc_priv_blob);
            sealed.extend_from_slice(tag);
            match aes_gcm::decrypt(strand, key, b"", &sealed).await {
                Ok(pt) => pt,
                Err(mut err) => {
                    if err.catchable() {
                        let global = strand.state::<GlobalTag>();
                        let is_auth = with_slots!(strand, |mut slot| {
                            err.get_value(strand, &mut slot);
                            global.types.auth_error.cast(&slot).is_some()
                        });
                        if is_auth {
                            return Err(Error::data(
                                strand,
                                "failed to decrypt OpenSSH private key (wrong passphrase or corrupted data)",
                            ));
                        }
                    }
                    return Err(err);
                }
            }
        }
    };

    if priv_blob.len() < 8 || !bool::from(priv_blob[..4].ct_eq(&priv_blob[4..8])) {
        return Err(Error::data(
            strand,
            "failed to decrypt OpenSSH private key (wrong passphrase or corrupted data)",
        ));
    }

    Ok(DecodedOpenSshContainer {
        pub_blob,
        priv_blob,
        block_size,
    })
}

fn finish_openssh_private_section(
    pr: &mut SshReader<'_>,
    block_size: usize,
) -> std::result::Result<(), KeyDecodeError> {
    let _comment = pr.read_bytes()?;
    let padding = pr.remaining();
    if padding.len() >= block_size {
        return Err(KeyDecodeError::Data(
            "invalid OpenSSH private key padding length".into(),
        ));
    }
    for (i, &b) in padding.iter().enumerate() {
        if b != (i + 1) as u8 {
            return Err(KeyDecodeError::Data(
                "invalid OpenSSH private key padding".into(),
            ));
        }
    }
    Ok(())
}

struct SshReader<'a> {
    buf: &'a [u8],
}

impl<'a> SshReader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf }
    }

    fn remaining(&self) -> &'a [u8] {
        self.buf
    }

    fn read_u32(&mut self) -> std::result::Result<u32, KeyDecodeError> {
        if self.buf.len() < 4 {
            return Err(KeyDecodeError::Data("truncated OpenSSH integer".into()));
        }
        let (head, rest) = self.buf.split_at(4);
        self.buf = rest;
        Ok(u32::from_be_bytes([head[0], head[1], head[2], head[3]]))
    }

    fn read_bytes(&mut self) -> std::result::Result<&'a [u8], KeyDecodeError> {
        let len = self.read_u32()? as usize;
        if self.buf.len() < len {
            return Err(KeyDecodeError::Data("truncated OpenSSH string".into()));
        }
        let (val, rest) = self.buf.split_at(len);
        self.buf = rest;
        Ok(val)
    }

    fn finish(self, label: &str) -> std::result::Result<(), KeyDecodeError> {
        if self.buf.is_empty() {
            Ok(())
        } else {
            Err(KeyDecodeError::Data(format!(
                "trailing bytes in OpenSSH {label}"
            )))
        }
    }
}

struct SshWriter {
    buf: Zeroizing<Vec<u8>>,
}

impl SshWriter {
    fn new() -> Self {
        Self {
            buf: Zeroizing::new(Vec::new()),
        }
    }

    fn with_capacity(cap: usize) -> Self {
        Self {
            buf: Zeroizing::new(Vec::with_capacity(cap)),
        }
    }

    fn write_u32(&mut self, value: u32) {
        self.buf.extend_from_slice(&value.to_be_bytes());
    }

    fn write_bytes(&mut self, data: &[u8]) {
        let len = u32::try_from(data.len()).expect("OpenSSH field length exceeds u32::MAX");
        self.write_u32(len);
        self.buf.extend_from_slice(data);
    }

    fn into_inner(self) -> Zeroizing<Vec<u8>> {
        self.buf
    }
}

fn encode_ssh_ed25519_pub_blob(pub_key: &[u8; 32]) -> Vec<u8> {
    let mut w = SshWriter::new();
    w.write_bytes(SSH_ED25519_NAME);
    w.write_bytes(pub_key);
    w.into_inner().to_vec()
}

fn decode_ssh_ed25519_pub_blob(blob: &[u8]) -> std::result::Result<[u8; 32], KeyDecodeError> {
    let mut r = SshReader::new(blob);
    let alg = r.read_bytes()?;
    if alg != SSH_ED25519_NAME {
        return Err(KeyDecodeError::Data(
            "OpenSSH key algorithm is not ssh-ed25519".into(),
        ));
    }
    let key_bytes = r.read_bytes()?;
    r.finish("public key")?;
    key_bytes.try_into().map_err(|_| {
        KeyDecodeError::Data("OpenSSH Ed25519 public key must be exactly 32 bytes".into())
    })
}

pub(crate) fn encode_openssh_ed25519_public(pub_key: &[u8; 32], comment: Option<&str>) -> String {
    let blob = encode_ssh_ed25519_pub_blob(pub_key);
    let b64 = BASE64.encode(blob);
    match comment {
        Some(c) if !c.is_empty() => format!("ssh-ed25519 {b64} {c}"),
        _ => format!("ssh-ed25519 {b64}"),
    }
}

pub(crate) fn decode_openssh_ed25519_public(
    text: &str,
) -> std::result::Result<[u8; 32], KeyDecodeError> {
    let trimmed = text.trim_matches(|c: char| c.is_ascii_whitespace());
    if trimmed.is_empty() {
        return Err(KeyDecodeError::Data("empty OpenSSH public key".into()));
    }
    if trimmed.contains('\n') || trimmed.contains('\r') {
        return Err(KeyDecodeError::Data(
            "OpenSSH public key must be a single line".into(),
        ));
    }
    let mut parts = trimmed.split_ascii_whitespace();
    let alg = parts.next().unwrap_or("");
    if alg != "ssh-ed25519" {
        return Err(KeyDecodeError::Data(format!(
            "expected ssh-ed25519 public key, got {alg:?}"
        )));
    }
    let Some(b64) = parts.next() else {
        return Err(KeyDecodeError::Data(
            "missing base64 data in OpenSSH public key".into(),
        ));
    };
    let blob = BASE64
        .decode(b64)
        .map_err(|_| KeyDecodeError::Data("invalid base64 in OpenSSH public key".into()))?;
    decode_ssh_ed25519_pub_blob(&blob)
}

pub(crate) async fn encode_openssh_ed25519_private<'v, 's>(
    strand: &mut Strand<'v, 's>,
    seed: &[u8; 32],
    pub_key: &[u8; 32],
    checkint: u32,
    comment: &str,
    password: Option<&[u8]>,
) -> Result<'v, 's, Zeroizing<String>> {
    let pub_blob = encode_ssh_ed25519_pub_blob(pub_key);

    let mut body =
        SshWriter::with_capacity(4 + SSH_ED25519_NAME.len() + 4 + pub_key.len() + 4 + 64);
    body.write_bytes(SSH_ED25519_NAME);
    body.write_bytes(pub_key);
    let mut key64 = Zeroizing::new([0u8; 64]);
    key64[..32].copy_from_slice(seed);
    key64[32..].copy_from_slice(pub_key);
    body.write_bytes(key64.as_slice());
    key64.zeroize();
    let priv_body = body.into_inner();

    encode_openssh_private_container(strand, &pub_blob, &priv_body, checkint, comment, password)
        .await
}

pub(crate) async fn decode_openssh_ed25519_private<'v, 's>(
    strand: &mut Strand<'v, 's>,
    text: &str,
    password: Option<&[u8]>,
) -> Result<'v, 's, DecodedEd25519Private> {
    let container = decode_openssh_private_container(strand, text, password).await?;
    let pub1 =
        decode_ssh_ed25519_pub_blob(&container.pub_blob).map_err(|e| e.into_error(strand))?;

    let decoded = (|| -> std::result::Result<DecodedEd25519Private, KeyDecodeError> {
        let mut pr = SshReader::new(&container.priv_blob);
        let check1 = pr.read_u32()?;
        let check2 = pr.read_u32()?;
        if check1 != check2 {
            return Err(KeyDecodeError::Data(
                "OpenSSH private key checkint mismatch".into(),
            ));
        }
        let alg = pr.read_bytes()?;
        if alg != SSH_ED25519_NAME {
            return Err(KeyDecodeError::Data(
                "OpenSSH private key algorithm is not ssh-ed25519".into(),
            ));
        }
        let pub2 = pr.read_bytes()?;
        if pub2.len() != 32 || !bool::from(pub2.ct_eq(&pub1)) {
            return Err(KeyDecodeError::Data(
                "OpenSSH private key public key mismatch".into(),
            ));
        }
        let key64 = pr.read_bytes()?;
        if key64.len() != 64 {
            return Err(KeyDecodeError::Data(
                "OpenSSH Ed25519 private key must be exactly 64 bytes".into(),
            ));
        }
        if !bool::from(key64[32..].ct_eq(&pub1)) {
            return Err(KeyDecodeError::Data(
                "OpenSSH Ed25519 private key does not match embedded public key".into(),
            ));
        }
        finish_openssh_private_section(&mut pr, container.block_size)?;

        let mut seed = Zeroizing::new([0u8; 32]);
        seed.copy_from_slice(&key64[..32]);
        Ok(DecodedEd25519Private {
            seed,
            public_key: Some(pub1),
        })
    })();
    decoded.map_err(|e| e.into_error(strand))
}

// ---------------------------------------------------------------------------
// NIST P-256 constants, DER (SPKI / PKCS#8 / ECDSA sig), and OpenSSH framing
// ---------------------------------------------------------------------------

pub(crate) const P256_SCALAR_LEN: usize = 32;
pub(crate) const P256_POINT_LEN: usize = 65;
pub(crate) const P256_COMPRESSED_POINT_LEN: usize = 33;
pub(crate) const P256_SIG_LEN: usize = 64;

/// NIST P-256 group order `n` (big-endian).
pub(crate) const P256_ORDER: [u8; 32] = [
    0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    0xbc, 0xe6, 0xfa, 0xad, 0xa7, 0x17, 0x9e, 0x84, 0xf3, 0xb9, 0xca, 0xc2, 0xfc, 0x63, 0x25, 0x51,
];

/// OID `1.2.840.10045.2.1` (`id-ecPublicKey`, RFC 5480).
const OID_EC_PUBLIC_KEY: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.10045.2.1");
/// OID `1.2.840.10045.3.1.7` (`prime256v1` / `secp256r1`, RFC 5480).
const OID_P256: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.10045.3.1.7");

const SSH_P256_NAME: &[u8] = b"ecdsa-sha2-nistp256";
const SSH_P256_CURVE: &[u8] = b"nistp256";

/// Returns `true` iff `1 <= x < P256_ORDER`, computed in constant time.
pub(crate) fn is_valid_p256_scalar(x: &[u8; 32]) -> bool {
    let mut nonzero = 0u8;
    // Compare big-endian `x` against `P256_ORDER` without branching.
    let mut lt = 0u8;
    let mut gt = 0u8;
    for i in 0..32 {
        let a = x[i];
        let b = P256_ORDER[i];
        nonzero |= a;
        let undecided = (lt | gt) ^ 1;
        let is_lt = (((a as i16) - (b as i16)) >> 8) as u8 & 1;
        let is_gt = (((b as i16) - (a as i16)) >> 8) as u8 & 1;
        lt |= undecided & is_lt;
        gt |= undecided & is_gt;
    }
    nonzero != 0 && lt == 1
}

fn p256_alg_id() -> AlgorithmIdentifierRef<'static> {
    AlgorithmIdentifierRef {
        oid: OID_EC_PUBLIC_KEY,
        parameters: Some(
            AnyRef::new(Tag::ObjectIdentifier, OID_P256.as_bytes()).expect("valid P-256 OID"),
        ),
    }
}

fn check_p256_alg_id(alg: AlgorithmIdentifierRef<'_>) -> std::result::Result<(), KeyDecodeError> {
    if alg.oid != OID_EC_PUBLIC_KEY {
        return Err(KeyDecodeError::Data(
            "DER AlgorithmIdentifier is not id-ecPublicKey".into(),
        ));
    }
    let curve = alg
        .parameters_oid()
        .map_err(|_| KeyDecodeError::Data("DER EC curve is not P-256".into()))?;
    if curve != OID_P256 {
        return Err(KeyDecodeError::Data("DER EC curve is not P-256".into()));
    }
    Ok(())
}

fn check_uncompressed_p256_point(
    bytes: &[u8],
    label: &str,
) -> std::result::Result<[u8; P256_POINT_LEN], KeyDecodeError> {
    let arr: [u8; P256_POINT_LEN] = bytes.try_into().map_err(|_| {
        KeyDecodeError::Data(format!("{label} must be a 65-byte uncompressed point"))
    })?;
    if arr[0] != 0x04 {
        return Err(KeyDecodeError::Data(format!(
            "{label} must be an uncompressed SEC1 point (0x04 prefix)"
        )));
    }
    Ok(arr)
}

pub(crate) fn encode_p256_spki(pub_key: &[u8; P256_POINT_LEN]) -> Vec<u8> {
    let spki = SubjectPublicKeyInfoRef {
        algorithm: p256_alg_id(),
        subject_public_key: BitStringRef::from_bytes(pub_key).expect("valid bit string"),
    };
    spki.to_der().expect("valid P-256 SPKI")
}

pub(crate) fn decode_p256_spki(
    der: &[u8],
) -> std::result::Result<[u8; P256_POINT_LEN], KeyDecodeError> {
    let spki = SubjectPublicKeyInfoRef::from_der(der).map_err(|e| der_data_err("SPKI", e))?;
    check_p256_alg_id(spki.algorithm)?;
    let key_bytes = spki
        .subject_public_key
        .as_bytes()
        .ok_or_else(|| KeyDecodeError::Data("DER BIT STRING must have 0 unused bits".into()))?;
    check_uncompressed_p256_point(key_bytes, "P-256 SPKI public key")
}

/// Decoded P-256 private key scalar and optional embedded uncompressed public key.
pub(crate) struct DecodedP256Private {
    pub(crate) scalar: Zeroizing<[u8; P256_SCALAR_LEN]>,
    pub(crate) public_key: Option<[u8; P256_POINT_LEN]>,
}

struct EcPrivateKeyRef<'a> {
    private_key: OctetStringRef<'a>,
    public_key: ContextSpecific<BitStringRef<'a>>,
}

impl FixedTag for EcPrivateKeyRef<'_> {
    const TAG: Tag = Tag::Sequence;
}

impl EncodeValue for EcPrivateKeyRef<'_> {
    fn value_len(&self) -> der::Result<Length> {
        1u8.encoded_len()? + self.private_key.encoded_len()? + self.public_key.encoded_len()?
    }

    fn encode_value(&self, encoder: &mut impl Writer) -> der::Result<()> {
        1u8.encode(encoder)?;
        self.private_key.encode(encoder)?;
        self.public_key.encode(encoder)
    }
}

/// Encodes a P-256 private key as RFC 5208 / RFC 5915 PKCS#8 v1 `PrivateKeyInfo`
/// with `[1] publicKey` embedded (omitting redundant `[0] parameters`), matching
/// OpenSSL 3 output and ensuring compatibility with CNG and `SubtleCrypto`.
pub(crate) fn encode_p256_pkcs8(
    scalar: &[u8; P256_SCALAR_LEN],
    pub_key: &[u8; P256_POINT_LEN],
) -> Zeroizing<Vec<u8>> {
    let ec_priv = EcPrivateKeyRef {
        private_key: OctetStringRef::new(scalar).expect("valid octet string"),
        public_key: ContextSpecific {
            tag_number: TagNumber::N1,
            tag_mode: TagMode::Explicit,
            value: BitStringRef::from_bytes(pub_key).expect("valid bit string"),
        },
    };
    let ec_priv_bytes = Zeroizing::new(ec_priv.to_der().expect("valid ECPrivateKey"));
    let info = PrivateKeyInfo::new(p256_alg_id(), &ec_priv_bytes);
    Zeroizing::new(info.to_der().expect("valid P-256 PKCS#8"))
}

pub(crate) fn decode_p256_pkcs8(
    der: &[u8],
) -> std::result::Result<DecodedP256Private, KeyDecodeError> {
    let info = PrivateKeyInfo::from_der(der).map_err(|e| der_data_err("PKCS#8", e))?;
    check_p256_alg_id(info.algorithm)?;

    let mut ec_reader =
        SliceReader::new(info.private_key).map_err(|e| der_data_err("ECPrivateKey", e))?;
    let (ec_ver, priv_slice, ec_curve, inner_pub_bits) = ec_reader
        .sequence(|ec| {
            let ver = u8::decode(ec)?;
            let priv_octets = OctetStringRef::decode(ec)?;
            let params: Option<ContextSpecific<ObjectIdentifier>> =
                ContextSpecific::decode_explicit(ec, TagNumber::N0)?;
            let pub_ctx: Option<ContextSpecific<BitStringRef<'_>>> =
                ContextSpecific::decode_explicit(ec, TagNumber::N1)?;
            Ok((
                ver,
                priv_octets.as_bytes(),
                params.map(|c| c.value),
                pub_ctx.map(|c| c.value),
            ))
        })
        .and_then(|v| ec_reader.finish(v))
        .map_err(|e| der_data_err("ECPrivateKey", e))?;

    if ec_ver != 1 {
        return Err(KeyDecodeError::Data(format!(
            "unsupported ECPrivateKey version {ec_ver}"
        )));
    }
    if priv_slice.len() != P256_SCALAR_LEN {
        return Err(KeyDecodeError::Data(
            "P-256 PKCS#8 private key must be exactly 32 bytes".into(),
        ));
    }
    let mut scalar = Zeroizing::new([0u8; P256_SCALAR_LEN]);
    scalar.copy_from_slice(priv_slice);
    if !is_valid_p256_scalar(&scalar) {
        return Err(KeyDecodeError::Data(
            "P-256 private scalar is out of range".into(),
        ));
    }
    if let Some(curve) = ec_curve
        && curve != OID_P256
    {
        return Err(KeyDecodeError::Data(
            "ECPrivateKey curve parameter is not P-256".into(),
        ));
    }

    let mut embedded_pub = match inner_pub_bits {
        Some(bits) => {
            let pub_bytes = bits.as_bytes().ok_or_else(|| {
                KeyDecodeError::Data("DER BIT STRING must have 0 unused bits".into())
            })?;
            Some(check_uncompressed_p256_point(
                pub_bytes,
                "P-256 PKCS#8 embedded public key",
            )?)
        }
        None => None,
    };

    if let Some(outer_bytes) = info.public_key {
        let outer_pub =
            check_uncompressed_p256_point(outer_bytes, "P-256 OneAsymmetricKey public key")?;
        if let Some(inner_pub) = embedded_pub {
            if !bool::from(inner_pub.ct_eq(&outer_pub)) {
                return Err(KeyDecodeError::Data(
                    "P-256 PKCS#8 embedded public keys do not match".into(),
                ));
            }
        } else {
            embedded_pub = Some(outer_pub);
        }
    }

    Ok(DecodedP256Private {
        scalar,
        public_key: embedded_pub,
    })
}

fn encode_ssh_p256_pub_blob(pub_key: &[u8; P256_POINT_LEN]) -> Vec<u8> {
    let mut w = SshWriter::new();
    w.write_bytes(SSH_P256_NAME);
    w.write_bytes(SSH_P256_CURVE);
    w.write_bytes(pub_key);
    w.into_inner().to_vec()
}

fn decode_ssh_p256_pub_blob(
    blob: &[u8],
) -> std::result::Result<[u8; P256_POINT_LEN], KeyDecodeError> {
    let mut r = SshReader::new(blob);
    let alg = r.read_bytes()?;
    if alg != SSH_P256_NAME {
        return Err(KeyDecodeError::Data(
            "OpenSSH key algorithm is not ecdsa-sha2-nistp256".into(),
        ));
    }
    let curve = r.read_bytes()?;
    if curve != SSH_P256_CURVE {
        return Err(KeyDecodeError::Data(
            "OpenSSH EC key curve is not nistp256".into(),
        ));
    }
    let q = r.read_bytes()?;
    r.finish("public key")?;
    check_uncompressed_p256_point(q, "OpenSSH P-256 public key")
}

pub(crate) fn encode_openssh_p256_public(
    pub_key: &[u8; P256_POINT_LEN],
    comment: Option<&str>,
) -> String {
    let blob = encode_ssh_p256_pub_blob(pub_key);
    let b64 = BASE64.encode(blob);
    match comment {
        Some(c) if !c.is_empty() => format!("ecdsa-sha2-nistp256 {b64} {c}"),
        _ => format!("ecdsa-sha2-nistp256 {b64}"),
    }
}

pub(crate) fn decode_openssh_p256_public(
    text: &str,
) -> std::result::Result<[u8; P256_POINT_LEN], KeyDecodeError> {
    let trimmed = text.trim_matches(|c: char| c.is_ascii_whitespace());
    if trimmed.is_empty() {
        return Err(KeyDecodeError::Data("empty OpenSSH public key".into()));
    }
    if trimmed.contains('\n') || trimmed.contains('\r') {
        return Err(KeyDecodeError::Data(
            "OpenSSH public key must be a single line".into(),
        ));
    }
    let mut parts = trimmed.split_ascii_whitespace();
    let alg = parts.next().unwrap_or("");
    if alg != "ecdsa-sha2-nistp256" {
        return Err(KeyDecodeError::Data(format!(
            "expected ecdsa-sha2-nistp256 public key, got {alg:?}"
        )));
    }
    let Some(b64) = parts.next() else {
        return Err(KeyDecodeError::Data(
            "missing base64 data in OpenSSH public key".into(),
        ));
    };
    let blob = BASE64
        .decode(b64)
        .map_err(|_| KeyDecodeError::Data("invalid base64 in OpenSSH public key".into()))?;
    decode_ssh_p256_pub_blob(&blob)
}

fn encode_ssh_mpint_be(bytes: &[u8; P256_SCALAR_LEN]) -> Zeroizing<Vec<u8>> {
    let first = bytes.iter().position(|&b| b != 0).unwrap_or(bytes.len());
    let mag = &bytes[first..];
    let mut out = Zeroizing::new(Vec::with_capacity(mag.len() + 1));
    if mag.first().is_some_and(|&b| b & 0x80 != 0) {
        out.push(0);
    }
    out.extend_from_slice(mag);
    out
}

fn decode_ssh_mpint_32(
    mpint: &[u8],
) -> std::result::Result<Zeroizing<[u8; P256_SCALAR_LEN]>, KeyDecodeError> {
    if mpint.is_empty() {
        return Err(KeyDecodeError::Data(
            "OpenSSH P-256 private scalar is zero".into(),
        ));
    }
    if mpint[0] & 0x80 != 0 {
        return Err(KeyDecodeError::Data(
            "OpenSSH P-256 private scalar must not be negative".into(),
        ));
    }
    if mpint.len() > 1 && mpint[0] == 0 && mpint[1] & 0x80 == 0 {
        return Err(KeyDecodeError::Data(
            "non-minimal OpenSSH mpint encoding for P-256 private scalar".into(),
        ));
    }
    let mag = if mpint.len() > 1 && mpint[0] == 0 {
        &mpint[1..]
    } else {
        mpint
    };
    if mag.len() > P256_SCALAR_LEN {
        return Err(KeyDecodeError::Data(
            "OpenSSH P-256 private scalar exceeds 32 bytes".into(),
        ));
    }
    let mut scalar = Zeroizing::new([0u8; P256_SCALAR_LEN]);
    scalar[P256_SCALAR_LEN - mag.len()..].copy_from_slice(mag);
    if !is_valid_p256_scalar(&scalar) {
        return Err(KeyDecodeError::Data(
            "OpenSSH P-256 private scalar is out of range".into(),
        ));
    }
    Ok(scalar)
}

pub(crate) async fn encode_openssh_p256_private<'v, 's>(
    strand: &mut Strand<'v, 's>,
    scalar: &[u8; P256_SCALAR_LEN],
    pub_key: &[u8; P256_POINT_LEN],
    checkint: u32,
    comment: &str,
    password: Option<&[u8]>,
) -> Result<'v, 's, Zeroizing<String>> {
    let pub_blob = encode_ssh_p256_pub_blob(pub_key);
    let mpint = encode_ssh_mpint_be(scalar);

    let mut body = SshWriter::with_capacity(
        4 + SSH_P256_NAME.len() + 4 + SSH_P256_CURVE.len() + 4 + pub_key.len() + 4 + mpint.len(),
    );
    body.write_bytes(SSH_P256_NAME);
    body.write_bytes(SSH_P256_CURVE);
    body.write_bytes(pub_key);
    body.write_bytes(&mpint);
    let priv_body = body.into_inner();

    encode_openssh_private_container(strand, &pub_blob, &priv_body, checkint, comment, password)
        .await
}

pub(crate) async fn decode_openssh_p256_private<'v, 's>(
    strand: &mut Strand<'v, 's>,
    text: &str,
    password: Option<&[u8]>,
) -> Result<'v, 's, DecodedP256Private> {
    let container = decode_openssh_private_container(strand, text, password).await?;
    let pub1 = decode_ssh_p256_pub_blob(&container.pub_blob).map_err(|e| e.into_error(strand))?;

    let decoded = (|| -> std::result::Result<DecodedP256Private, KeyDecodeError> {
        let mut pr = SshReader::new(&container.priv_blob);
        let check1 = pr.read_u32()?;
        let check2 = pr.read_u32()?;
        if check1 != check2 {
            return Err(KeyDecodeError::Data(
                "OpenSSH private key checkint mismatch".into(),
            ));
        }
        let alg = pr.read_bytes()?;
        if alg != SSH_P256_NAME {
            return Err(KeyDecodeError::Data(
                "OpenSSH private key algorithm is not ecdsa-sha2-nistp256".into(),
            ));
        }
        let curve = pr.read_bytes()?;
        if curve != SSH_P256_CURVE {
            return Err(KeyDecodeError::Data(
                "OpenSSH private key curve is not nistp256".into(),
            ));
        }
        let pub2 = pr.read_bytes()?;
        if pub2.len() != P256_POINT_LEN || !bool::from(pub2.ct_eq(&pub1)) {
            return Err(KeyDecodeError::Data(
                "OpenSSH private key public key mismatch".into(),
            ));
        }
        let mpint = pr.read_bytes()?;
        let scalar = decode_ssh_mpint_32(mpint)?;
        finish_openssh_private_section(&mut pr, container.block_size)?;

        Ok(DecodedP256Private {
            scalar,
            public_key: Some(pub1),
        })
    })();
    decoded.map_err(|e| e.into_error(strand))
}

struct EcdsaSigRef<'a> {
    r: UintRef<'a>,
    s: UintRef<'a>,
}

impl FixedTag for EcdsaSigRef<'_> {
    const TAG: Tag = Tag::Sequence;
}

impl EncodeValue for EcdsaSigRef<'_> {
    fn value_len(&self) -> der::Result<Length> {
        self.r.encoded_len()? + self.s.encoded_len()?
    }

    fn encode_value(&self, encoder: &mut impl Writer) -> der::Result<()> {
        self.r.encode(encoder)?;
        self.s.encode(encoder)
    }
}

/// Encodes a 64-byte IEEE P1363 P-256 signature (`r || s`) as ASN.1 DER `Ecdsa-Sig-Value`.
pub(crate) fn encode_p256_sig_der(raw: &[u8; P256_SIG_LEN]) -> Vec<u8> {
    let sig = EcdsaSigRef {
        r: uint_ref(&raw[..32]),
        s: uint_ref(&raw[32..]),
    };
    sig.to_der().expect("valid ECDSA DER signature")
}

/// Strictly decodes an ASN.1 DER `Ecdsa-Sig-Value` into 64-byte IEEE P1363 `r || s`.
///
/// Validates canonical DER framing and integer bounds (`<= 32` bytes, non-negative,
/// minimal encoding). Callers performing verification should additionally check
/// `is_valid_p256_scalar` on `r` and `s` so out-of-range values return `false`.
pub(crate) fn decode_p256_sig_der(
    der: &[u8],
) -> std::result::Result<[u8; P256_SIG_LEN], KeyDecodeError> {
    let mut root = SliceReader::new(der).map_err(|e| der_data_err("ECDSA signature", e))?;
    let mut out = [0u8; P256_SIG_LEN];
    let mut inner_err: Option<KeyDecodeError> = None;
    let res = root
        .sequence(|seq| {
            match decode_uint_be_32(seq, "r") {
                Ok(r) => out[..32].copy_from_slice(&r),
                Err(e) => {
                    inner_err = Some(e);
                    return Err(Tag::Integer.value_error());
                }
            }
            match decode_uint_be_32(seq, "s") {
                Ok(s) => out[32..].copy_from_slice(&s),
                Err(e) => {
                    inner_err = Some(e);
                    return Err(Tag::Integer.value_error());
                }
            }
            Ok(())
        })
        .and_then(|()| root.finish(()));
    if let Some(e) = inner_err {
        return Err(e);
    }
    res.map_err(|e| der_data_err("ECDSA signature", e))?;
    Ok(out)
}

// ---------------------------------------------------------------------------
// RSA constants, validation, DER (PKCS#1 / SPKI / PKCS#8), and OpenSSH framing
// ---------------------------------------------------------------------------

pub(crate) const RSA_MIN_BITS: usize = 2048;
pub(crate) const RSA_MAX_BITS: usize = 8192;

/// OID `1.2.840.113549.1.1.1` (`rsaEncryption`, RFC 8017).
const OID_RSA_ENCRYPTION: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.1");

pub(crate) const PEM_LABEL_RSA_PUBLIC: &str = "RSA PUBLIC KEY";
pub(crate) const PEM_LABEL_RSA_PRIVATE: &str = "RSA PRIVATE KEY";

const SSH_RSA_NAME: &[u8] = b"ssh-rsa";

pub(crate) struct RsaPublicComponents {
    pub(crate) n: Vec<u8>,
    pub(crate) e: Vec<u8>,
}

pub(crate) struct RsaPrivateComponents {
    pub(crate) n: Zeroizing<Vec<u8>>,
    pub(crate) e: Vec<u8>,
    pub(crate) d: Zeroizing<Vec<u8>>,
    pub(crate) p: Zeroizing<Vec<u8>>,
    pub(crate) q: Zeroizing<Vec<u8>>,
    pub(crate) dmp1: Zeroizing<Vec<u8>>,
    pub(crate) dmq1: Zeroizing<Vec<u8>>,
    pub(crate) iqmp: Zeroizing<Vec<u8>>,
}

pub(crate) struct DecodedRsaOpenSshPrivate {
    pub(crate) n: Zeroizing<Vec<u8>>,
    pub(crate) e: Vec<u8>,
    pub(crate) d: Zeroizing<Vec<u8>>,
    pub(crate) iqmp: Zeroizing<Vec<u8>>,
    pub(crate) p: Zeroizing<Vec<u8>>,
    pub(crate) q: Zeroizing<Vec<u8>>,
}

pub(crate) fn strip_leading_zeros(bytes: &[u8]) -> &[u8] {
    let first = bytes.iter().position(|&b| b != 0).unwrap_or(bytes.len());
    &bytes[first..]
}

fn is_zero_be(bytes: &[u8]) -> bool {
    strip_leading_zeros(bytes).is_empty()
}

pub(crate) fn cmp_unsigned_be(a: &[u8], b: &[u8]) -> std::cmp::Ordering {
    let a = strip_leading_zeros(a);
    let b = strip_leading_zeros(b);
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

const RSA_MAX_E_BYTES: usize = 8;

pub(crate) fn rsa_modulus_bits(n: &[u8]) -> usize {
    let mag = strip_leading_zeros(n);
    let Some(&first) = mag.first() else {
        return 0;
    };
    if mag.len() > RSA_MAX_BITS / 8 {
        return usize::MAX;
    }
    (mag.len() - 1) * 8 + (8 - first.leading_zeros() as usize)
}

pub(crate) fn validate_rsa_public(n: &[u8], e: &[u8]) -> std::result::Result<u32, KeyDecodeError> {
    let n = strip_leading_zeros(n);
    let e = strip_leading_zeros(e);
    let bits = rsa_modulus_bits(n);
    if bits < RSA_MIN_BITS {
        return Err(KeyDecodeError::Data(format!(
            "RSA modulus is {bits} bits; minimum supported size is {RSA_MIN_BITS} bits"
        )));
    }
    if bits > RSA_MAX_BITS {
        return Err(KeyDecodeError::Data(format!(
            "RSA modulus exceeds maximum supported size of {RSA_MAX_BITS} bits"
        )));
    }
    if n.last().is_none_or(|&b| b & 1 == 0) {
        return Err(KeyDecodeError::Data("RSA modulus must be odd".into()));
    }
    if e.is_empty() || e.last().is_none_or(|&b| b & 1 == 0) || (e.len() == 1 && e[0] < 3) {
        return Err(KeyDecodeError::Data(
            "RSA public exponent must be an odd integer >= 3".into(),
        ));
    }
    if e.len() > RSA_MAX_E_BYTES {
        return Err(KeyDecodeError::Data(format!(
            "RSA public exponent exceeds maximum supported size of {} bits",
            RSA_MAX_E_BYTES * 8
        )));
    }
    if cmp_unsigned_be(e, n) != std::cmp::Ordering::Less {
        return Err(KeyDecodeError::Data(
            "RSA public exponent must be smaller than modulus".into(),
        ));
    }
    Ok(bits as u32)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn validate_rsa_private_shape(
    n: &[u8],
    e: &[u8],
    d: &[u8],
    p: &[u8],
    q: &[u8],
    iqmp: &[u8],
    dmp1: Option<&[u8]>,
    dmq1: Option<&[u8]>,
) -> std::result::Result<u32, KeyDecodeError> {
    let bits = validate_rsa_public(n, e)?;
    let d_mag = strip_leading_zeros(d);
    let p_mag = strip_leading_zeros(p);
    let q_mag = strip_leading_zeros(q);
    let iqmp_mag = strip_leading_zeros(iqmp);
    if d_mag.is_empty() || p_mag.is_empty() || q_mag.is_empty() || iqmp_mag.is_empty() {
        return Err(KeyDecodeError::Data(
            "RSA private key components must be non-zero".into(),
        ));
    }
    if p_mag == [1] || q_mag == [1] {
        return Err(KeyDecodeError::Data(
            "RSA primes p and q must be > 1".into(),
        ));
    }
    if p_mag.last().is_none_or(|&b| b & 1 == 0) || q_mag.last().is_none_or(|&b| b & 1 == 0) {
        return Err(KeyDecodeError::Data(
            "RSA primes p and q must be odd".into(),
        ));
    }
    if cmp_unsigned_be(p_mag, n) != std::cmp::Ordering::Less
        || cmp_unsigned_be(q_mag, n) != std::cmp::Ordering::Less
    {
        return Err(KeyDecodeError::Data(
            "RSA primes p and q must be smaller than modulus".into(),
        ));
    }
    if p_mag.len() == q_mag.len() && bool::from(p_mag.ct_eq(q_mag)) {
        return Err(KeyDecodeError::Data(
            "RSA primes p and q must differ".into(),
        ));
    }
    if cmp_unsigned_be(d_mag, n) != std::cmp::Ordering::Less {
        return Err(KeyDecodeError::Data(
            "RSA private exponent d must be smaller than modulus".into(),
        ));
    }
    if cmp_unsigned_be(iqmp_mag, p_mag) != std::cmp::Ordering::Less {
        return Err(KeyDecodeError::Data(
            "RSA CRT coefficient iqmp must be smaller than p".into(),
        ));
    }
    if let Some(dmp1) = dmp1 {
        let dmp1_mag = strip_leading_zeros(dmp1);
        if dmp1_mag.is_empty() || cmp_unsigned_be(dmp1_mag, p_mag) != std::cmp::Ordering::Less {
            return Err(KeyDecodeError::Data(
                "RSA CRT exponent dmp1 must satisfy 0 < dmp1 < p".into(),
            ));
        }
    }
    if let Some(dmq1) = dmq1 {
        let dmq1_mag = strip_leading_zeros(dmq1);
        if dmq1_mag.is_empty() || cmp_unsigned_be(dmq1_mag, q_mag) != std::cmp::Ordering::Less {
            return Err(KeyDecodeError::Data(
                "RSA CRT exponent dmq1 must satisfy 0 < dmq1 < q".into(),
            ));
        }
    }
    Ok(bits)
}

fn rsa_alg_id() -> AlgorithmIdentifierRef<'static> {
    AlgorithmIdentifierRef {
        oid: OID_RSA_ENCRYPTION,
        parameters: Some(AnyRef::from(Null)),
    }
}

fn check_rsa_alg_id(alg: AlgorithmIdentifierRef<'_>) -> std::result::Result<(), KeyDecodeError> {
    if alg.oid != OID_RSA_ENCRYPTION {
        return Err(KeyDecodeError::Data(
            "DER AlgorithmIdentifier is not rsaEncryption".into(),
        ));
    }
    if alg.parameters != Some(AnyRef::from(Null)) {
        return Err(KeyDecodeError::Data(
            "RSA DER AlgorithmIdentifier must have NULL parameters".into(),
        ));
    }
    Ok(())
}

struct RsaPublicKeyRef<'a> {
    n: UintRef<'a>,
    e: UintRef<'a>,
}

impl FixedTag for RsaPublicKeyRef<'_> {
    const TAG: Tag = Tag::Sequence;
}

impl EncodeValue for RsaPublicKeyRef<'_> {
    fn value_len(&self) -> der::Result<Length> {
        self.n.encoded_len()? + self.e.encoded_len()?
    }

    fn encode_value(&self, encoder: &mut impl Writer) -> der::Result<()> {
        self.n.encode(encoder)?;
        self.e.encode(encoder)
    }
}

pub(crate) fn encode_rsa_pkcs1_public(n: &[u8], e: &[u8]) -> Vec<u8> {
    let key = RsaPublicKeyRef {
        n: uint_ref(n),
        e: uint_ref(e),
    };
    key.to_der().expect("valid RSAPublicKey")
}

pub(crate) fn decode_rsa_pkcs1_public(
    der: &[u8],
) -> std::result::Result<RsaPublicComponents, KeyDecodeError> {
    let mut root = SliceReader::new(der).map_err(|e| der_data_err("RSAPublicKey", e))?;
    let (n, e) = root
        .sequence(|seq| {
            let n = UintRef::decode(seq)?;
            let e = UintRef::decode(seq)?;
            Ok((n.as_bytes(), e.as_bytes()))
        })
        .and_then(|v| root.finish(v))
        .map_err(|e| der_data_err("RSAPublicKey", e))?;
    validate_rsa_public(n, e)?;
    Ok(RsaPublicComponents {
        n: strip_leading_zeros(n).to_vec(),
        e: strip_leading_zeros(e).to_vec(),
    })
}

pub(crate) fn encode_rsa_spki(n: &[u8], e: &[u8]) -> Vec<u8> {
    let pkcs1 = encode_rsa_pkcs1_public(n, e);
    let spki = SubjectPublicKeyInfoRef {
        algorithm: rsa_alg_id(),
        subject_public_key: BitStringRef::from_bytes(&pkcs1).expect("valid bit string"),
    };
    spki.to_der().expect("valid RSA SPKI")
}

pub(crate) fn decode_rsa_spki(
    der: &[u8],
) -> std::result::Result<RsaPublicComponents, KeyDecodeError> {
    let spki = SubjectPublicKeyInfoRef::from_der(der).map_err(|e| der_data_err("SPKI", e))?;
    check_rsa_alg_id(spki.algorithm)?;
    let pkcs1 = spki
        .subject_public_key
        .as_bytes()
        .ok_or_else(|| KeyDecodeError::Data("DER BIT STRING must have 0 unused bits".into()))?;
    decode_rsa_pkcs1_public(pkcs1)
}

struct RsaPrivateKeyRef<'a> {
    n: UintRef<'a>,
    e: UintRef<'a>,
    d: UintRef<'a>,
    p: UintRef<'a>,
    q: UintRef<'a>,
    dmp1: UintRef<'a>,
    dmq1: UintRef<'a>,
    iqmp: UintRef<'a>,
}

impl FixedTag for RsaPrivateKeyRef<'_> {
    const TAG: Tag = Tag::Sequence;
}

impl EncodeValue for RsaPrivateKeyRef<'_> {
    fn value_len(&self) -> der::Result<Length> {
        0u8.encoded_len()?
            + self.n.encoded_len()?
            + self.e.encoded_len()?
            + self.d.encoded_len()?
            + self.p.encoded_len()?
            + self.q.encoded_len()?
            + self.dmp1.encoded_len()?
            + self.dmq1.encoded_len()?
            + self.iqmp.encoded_len()?
    }

    fn encode_value(&self, encoder: &mut impl Writer) -> der::Result<()> {
        0u8.encode(encoder)?;
        self.n.encode(encoder)?;
        self.e.encode(encoder)?;
        self.d.encode(encoder)?;
        self.p.encode(encoder)?;
        self.q.encode(encoder)?;
        self.dmp1.encode(encoder)?;
        self.dmq1.encode(encoder)?;
        self.iqmp.encode(encoder)
    }
}

pub(crate) fn encode_rsa_pkcs1_private(c: &RsaPrivateComponents) -> Zeroizing<Vec<u8>> {
    let key = RsaPrivateKeyRef {
        n: uint_ref(&c.n),
        e: uint_ref(&c.e),
        d: uint_ref(&c.d),
        p: uint_ref(&c.p),
        q: uint_ref(&c.q),
        dmp1: uint_ref(&c.dmp1),
        dmq1: uint_ref(&c.dmq1),
        iqmp: uint_ref(&c.iqmp),
    };
    Zeroizing::new(key.to_der().expect("valid RSAPrivateKey"))
}

pub(crate) fn decode_rsa_pkcs1_private(
    der: &[u8],
) -> std::result::Result<RsaPrivateComponents, KeyDecodeError> {
    let mut root = SliceReader::new(der).map_err(|e| der_data_err("RSAPrivateKey", e))?;
    let mut multi_prime = false;
    let parsed = root
        .sequence(|seq| {
            let version = u8::decode(seq)?;
            if version != 0 {
                multi_prime = true;
                return Err(Tag::Integer.value_error());
            }
            let n = UintRef::decode(seq)?.as_bytes();
            let e = UintRef::decode(seq)?.as_bytes();
            let d = UintRef::decode(seq)?.as_bytes();
            let p = UintRef::decode(seq)?.as_bytes();
            let q = UintRef::decode(seq)?.as_bytes();
            let dmp1 = UintRef::decode(seq)?.as_bytes();
            let dmq1 = UintRef::decode(seq)?.as_bytes();
            let iqmp = UintRef::decode(seq)?.as_bytes();
            Ok((n, e, d, p, q, dmp1, dmq1, iqmp))
        })
        .and_then(|v| root.finish(v));
    if multi_prime {
        return Err(KeyDecodeError::Unsupported(
            "multi-prime RSA private keys are not supported".into(),
        ));
    }
    let (n, e, d, p, q, dmp1, dmq1, iqmp) = parsed.map_err(|e| der_data_err("RSAPrivateKey", e))?;
    validate_rsa_private_shape(n, e, d, p, q, iqmp, Some(dmp1), Some(dmq1))?;
    Ok(RsaPrivateComponents {
        n: Zeroizing::new(strip_leading_zeros(n).to_vec()),
        e: strip_leading_zeros(e).to_vec(),
        d: Zeroizing::new(strip_leading_zeros(d).to_vec()),
        p: Zeroizing::new(strip_leading_zeros(p).to_vec()),
        q: Zeroizing::new(strip_leading_zeros(q).to_vec()),
        dmp1: Zeroizing::new(strip_leading_zeros(dmp1).to_vec()),
        dmq1: Zeroizing::new(strip_leading_zeros(dmq1).to_vec()),
        iqmp: Zeroizing::new(strip_leading_zeros(iqmp).to_vec()),
    })
}

pub(crate) fn encode_rsa_pkcs8(c: &RsaPrivateComponents) -> Zeroizing<Vec<u8>> {
    let pkcs1 = encode_rsa_pkcs1_private(c);
    let info = PrivateKeyInfo::new(rsa_alg_id(), &pkcs1);
    Zeroizing::new(info.to_der().expect("valid RSA PKCS#8"))
}

pub(crate) fn decode_rsa_pkcs8(
    der: &[u8],
) -> std::result::Result<RsaPrivateComponents, KeyDecodeError> {
    let info = PrivateKeyInfo::from_der(der).map_err(|e| der_data_err("PKCS#8", e))?;
    check_rsa_alg_id(info.algorithm)?;
    let comp = decode_rsa_pkcs1_private(info.private_key)?;
    if let Some(pub_bytes) = info.public_key {
        let pub_comp = decode_rsa_pkcs1_public(pub_bytes)?;
        let n_match = strip_leading_zeros(&pub_comp.n) == strip_leading_zeros(&comp.n);
        let e_match = strip_leading_zeros(&pub_comp.e) == strip_leading_zeros(&comp.e);
        if !n_match || !e_match {
            return Err(KeyDecodeError::Data(
                "public key in PKCS#8 RSA private key does not match private key".into(),
            ));
        }
    }
    Ok(comp)
}

fn encode_ssh_mpint_var(w: &mut SshWriter, bytes: &[u8]) {
    let mag = strip_leading_zeros(bytes);
    if mag.is_empty() {
        w.write_bytes(&[]);
    } else if mag[0] & 0x80 != 0 {
        let mut buf = Zeroizing::new(Vec::with_capacity(mag.len() + 1));
        buf.push(0);
        buf.extend_from_slice(mag);
        w.write_bytes(&buf);
    } else {
        w.write_bytes(mag);
    }
}

fn decode_ssh_mpint_var(
    mpint: &[u8],
    label: &str,
) -> std::result::Result<Zeroizing<Vec<u8>>, KeyDecodeError> {
    if mpint.is_empty() {
        return Err(KeyDecodeError::Data(format!(
            "OpenSSH RSA {label} must not be zero"
        )));
    }
    if mpint[0] & 0x80 != 0 {
        return Err(KeyDecodeError::Data(format!(
            "OpenSSH RSA {label} must not be negative"
        )));
    }
    if mpint.len() > 1 && mpint[0] == 0 && mpint[1] & 0x80 == 0 {
        return Err(KeyDecodeError::Data(format!(
            "non-minimal OpenSSH mpint encoding for RSA {label}"
        )));
    }
    let mag = if mpint.len() > 1 && mpint[0] == 0 {
        &mpint[1..]
    } else {
        mpint
    };
    if is_zero_be(mag) {
        return Err(KeyDecodeError::Data(format!(
            "OpenSSH RSA {label} must not be zero"
        )));
    }
    Ok(Zeroizing::new(mag.to_vec()))
}

fn encode_ssh_rsa_pub_blob(n: &[u8], e: &[u8]) -> Vec<u8> {
    let mut w = SshWriter::new();
    w.write_bytes(SSH_RSA_NAME);
    encode_ssh_mpint_var(&mut w, e);
    encode_ssh_mpint_var(&mut w, n);
    w.into_inner().to_vec()
}

fn decode_ssh_rsa_pub_blob(
    blob: &[u8],
) -> std::result::Result<RsaPublicComponents, KeyDecodeError> {
    let mut r = SshReader::new(blob);
    let alg = r.read_bytes()?;
    if alg != SSH_RSA_NAME {
        return Err(KeyDecodeError::Data(
            "OpenSSH key algorithm is not ssh-rsa".into(),
        ));
    }
    let e = decode_ssh_mpint_var(r.read_bytes()?, "public exponent")?;
    let n = decode_ssh_mpint_var(r.read_bytes()?, "modulus")?;
    r.finish("public key")?;
    validate_rsa_public(&n, &e)?;
    Ok(RsaPublicComponents {
        n: n.to_vec(),
        e: e.to_vec(),
    })
}

pub(crate) fn encode_openssh_rsa_public(n: &[u8], e: &[u8], comment: Option<&str>) -> String {
    let blob = encode_ssh_rsa_pub_blob(n, e);
    let b64 = BASE64.encode(blob);
    match comment {
        Some(c) if !c.is_empty() => format!("ssh-rsa {b64} {c}"),
        _ => format!("ssh-rsa {b64}"),
    }
}

pub(crate) fn decode_openssh_rsa_public(
    text: &str,
) -> std::result::Result<RsaPublicComponents, KeyDecodeError> {
    let trimmed = text.trim_matches(|c: char| c.is_ascii_whitespace());
    if trimmed.is_empty() {
        return Err(KeyDecodeError::Data("empty OpenSSH public key".into()));
    }
    if trimmed.contains('\n') || trimmed.contains('\r') {
        return Err(KeyDecodeError::Data(
            "OpenSSH public key must be a single line".into(),
        ));
    }
    let mut parts = trimmed.split_ascii_whitespace();
    let alg = parts.next().unwrap_or("");
    if alg != "ssh-rsa" {
        return Err(KeyDecodeError::Data(format!(
            "expected ssh-rsa public key, got {alg:?}"
        )));
    }
    let Some(b64) = parts.next() else {
        return Err(KeyDecodeError::Data(
            "missing base64 data in OpenSSH public key".into(),
        ));
    };
    let blob = BASE64
        .decode(b64)
        .map_err(|_| KeyDecodeError::Data("invalid base64 in OpenSSH public key".into()))?;
    decode_ssh_rsa_pub_blob(&blob)
}

pub(crate) async fn encode_openssh_rsa_private<'v, 's>(
    strand: &mut Strand<'v, 's>,
    c: &RsaPrivateComponents,
    checkint: u32,
    comment: &str,
    password: Option<&[u8]>,
) -> Result<'v, 's, Zeroizing<String>> {
    let pub_blob = encode_ssh_rsa_pub_blob(&c.n, &c.e);

    let cap = 4
        + SSH_RSA_NAME.len()
        + (4 + 1 + c.n.len())
        + (4 + 1 + c.e.len())
        + (4 + 1 + c.d.len())
        + (4 + 1 + c.iqmp.len())
        + (4 + 1 + c.p.len())
        + (4 + 1 + c.q.len());
    let mut body = SshWriter::with_capacity(cap);
    body.write_bytes(SSH_RSA_NAME);
    encode_ssh_mpint_var(&mut body, &c.n);
    encode_ssh_mpint_var(&mut body, &c.e);
    encode_ssh_mpint_var(&mut body, &c.d);
    encode_ssh_mpint_var(&mut body, &c.iqmp);
    encode_ssh_mpint_var(&mut body, &c.p);
    encode_ssh_mpint_var(&mut body, &c.q);
    let priv_body = body.into_inner();

    encode_openssh_private_container(strand, &pub_blob, &priv_body, checkint, comment, password)
        .await
}

pub(crate) async fn decode_openssh_rsa_private<'v, 's>(
    strand: &mut Strand<'v, 's>,
    text: &str,
    password: Option<&[u8]>,
) -> Result<'v, 's, DecodedRsaOpenSshPrivate> {
    let container = decode_openssh_private_container(strand, text, password).await?;
    let pub1 = decode_ssh_rsa_pub_blob(&container.pub_blob).map_err(|e| e.into_error(strand))?;

    let decoded = (|| -> std::result::Result<DecodedRsaOpenSshPrivate, KeyDecodeError> {
        let mut pr = SshReader::new(&container.priv_blob);
        let check1 = pr.read_u32()?;
        let check2 = pr.read_u32()?;
        if check1 != check2 {
            return Err(KeyDecodeError::Data(
                "OpenSSH private key checkint mismatch".into(),
            ));
        }
        let alg = pr.read_bytes()?;
        if alg != SSH_RSA_NAME {
            return Err(KeyDecodeError::Data(
                "OpenSSH private key algorithm is not ssh-rsa".into(),
            ));
        }
        let n = decode_ssh_mpint_var(pr.read_bytes()?, "modulus")?;
        let e = decode_ssh_mpint_var(pr.read_bytes()?, "public exponent")?;
        if n.len() != pub1.n.len()
            || !bool::from(n.ct_eq(&pub1.n))
            || e.len() != pub1.e.len()
            || !bool::from(e.ct_eq(&pub1.e))
        {
            return Err(KeyDecodeError::Data(
                "OpenSSH private key public key mismatch".into(),
            ));
        }
        let d = decode_ssh_mpint_var(pr.read_bytes()?, "private exponent")?;
        let iqmp = decode_ssh_mpint_var(pr.read_bytes()?, "iqmp")?;
        let p = decode_ssh_mpint_var(pr.read_bytes()?, "prime p")?;
        let q = decode_ssh_mpint_var(pr.read_bytes()?, "prime q")?;
        finish_openssh_private_section(&mut pr, container.block_size)?;
        validate_rsa_private_shape(&n, &e, &d, &p, &q, &iqmp, None, None)?;
        Ok(DecodedRsaOpenSshPrivate {
            n,
            e: e.to_vec(),
            d,
            iqmp,
            p,
            q,
        })
    })();
    decoded.map_err(|e| e.into_error(strand))
}

/// Computes `d mod (prime - 1)` in constant time using `crypto-bigint`.
#[cfg(any(
    target_os = "windows",
    target_os = "macos",
    all(target_arch = "wasm32", target_os = "unknown")
))]
pub(crate) fn compute_rsa_crt_exponent(
    d: &[u8],
    prime: &[u8],
    precision_bytes: usize,
) -> std::result::Result<Zeroizing<Vec<u8>>, KeyDecodeError> {
    use crypto_bigint::{BoxedUint, Limb, NonZero};
    let d_mag = strip_leading_zeros(d);
    let p_mag = strip_leading_zeros(prime);
    let max_bytes = precision_bytes.max(d_mag.len()).max(p_mag.len()).max(1);
    let limb_bits = Limb::BITS as usize;
    let bits = max_bytes
        .checked_mul(8)
        .and_then(|b| b.checked_next_multiple_of(limb_bits))
        .and_then(|b| u32::try_from(b).ok())
        .ok_or_else(|| KeyDecodeError::Data("RSA private key component is too large".into()))?;
    let d_int = Zeroizing::new(
        BoxedUint::from_be_slice(d_mag, bits)
            .map_err(|_| KeyDecodeError::Data("invalid RSA private exponent".into()))?,
    );
    let p_int = Zeroizing::new(
        BoxedUint::from_be_slice(p_mag, bits)
            .map_err(|_| KeyDecodeError::Data("invalid RSA prime".into()))?,
    );
    let one = BoxedUint::one_with_precision(bits);
    let p_minus_1 = Zeroizing::new(p_int.wrapping_sub(&one));
    let Some(modulus) = NonZero::new((*p_minus_1).clone()).into_option() else {
        return Err(KeyDecodeError::Data("RSA prime must be > 1".into()));
    };
    let modulus = Zeroizing::new(modulus);
    let rem = Zeroizing::new(d_int.rem(&modulus));
    let bytes = Zeroizing::new(rem.to_be_bytes());
    let mag = strip_leading_zeros(&bytes);
    if mag.is_empty() {
        return Err(KeyDecodeError::Data(
            "RSA CRT exponent must be non-zero".into(),
        ));
    }
    Ok(Zeroizing::new(mag.to_vec()))
}

/// Validates RSA private key algebraic and CRT invariants in constant time:
/// - `p * q == n`
/// - `dmp1 == d mod (p - 1)` and `dmq1 == d mod (q - 1)`
/// - `(e * dmp1) mod (p - 1) == 1` and `(e * dmq1) mod (q - 1) == 1`
/// - `(iqmp * q) mod p == 1`
#[cfg(any(
    target_os = "windows",
    target_os = "macos",
    all(target_arch = "wasm32", target_os = "unknown")
))]
pub(crate) fn validate_rsa_private_math(
    comp: &RsaPrivateComponents,
) -> std::result::Result<(), KeyDecodeError> {
    use crypto_bigint::{BoxedUint, CtEq, Limb, NonZero, Resize};

    let eq = |a: &BoxedUint, b: &BoxedUint| CtEq::ct_eq(a, b).to_bool();

    validate_rsa_private_shape(
        &comp.n,
        &comp.e,
        &comp.d,
        &comp.p,
        &comp.q,
        &comp.iqmp,
        Some(&comp.dmp1),
        Some(&comp.dmq1),
    )?;

    let n_mag = strip_leading_zeros(&comp.n);
    let e_mag = strip_leading_zeros(&comp.e);
    let d_mag = strip_leading_zeros(&comp.d);
    let p_mag = strip_leading_zeros(&comp.p);
    let q_mag = strip_leading_zeros(&comp.q);
    let dmp1_mag = strip_leading_zeros(&comp.dmp1);
    let dmq1_mag = strip_leading_zeros(&comp.dmq1);
    let iqmp_mag = strip_leading_zeros(&comp.iqmp);

    let limb_bits = Limb::BITS as usize;
    let bits = n_mag
        .len()
        .max(1)
        .checked_mul(8)
        .and_then(|b| b.checked_next_multiple_of(limb_bits))
        .and_then(|b| u32::try_from(b).ok())
        .ok_or_else(|| KeyDecodeError::Data("RSA modulus is too large".into()))?;
    let wide_bits = bits
        .checked_mul(2)
        .ok_or_else(|| KeyDecodeError::Data("RSA modulus is too large".into()))?;

    let from_be = |bytes: &[u8], prec: u32, label: &str| {
        BoxedUint::from_be_slice(bytes, prec)
            .map(Zeroizing::new)
            .map_err(|_| KeyDecodeError::Data(format!("invalid RSA {label}")))
    };

    let n_wide = from_be(n_mag, wide_bits, "modulus")?;
    let e_int = from_be(e_mag, bits, "public exponent")?;
    let d_int = from_be(d_mag, bits, "private exponent")?;
    let p_int = from_be(p_mag, bits, "prime p")?;
    let q_int = from_be(q_mag, bits, "prime q")?;
    let dmp1_int = from_be(dmp1_mag, bits, "dmp1")?;
    let dmq1_int = from_be(dmq1_mag, bits, "dmq1")?;
    let iqmp_int = from_be(iqmp_mag, bits, "iqmp")?;

    // 1. p * q == n
    let pq = Zeroizing::new(&*p_int * &*q_int);
    if !eq(&pq, &n_wide) {
        return Err(KeyDecodeError::Data(
            "invalid RSA private key: p * q != n".into(),
        ));
    }

    let one = BoxedUint::one_with_precision(bits);
    let one_wide = BoxedUint::one_with_precision(wide_bits);
    let p_minus_1 = Zeroizing::new(p_int.wrapping_sub(&one));
    let q_minus_1 = Zeroizing::new(q_int.wrapping_sub(&one));

    let pm1_nz = Zeroizing::new(
        NonZero::new((*p_minus_1).clone())
            .into_option()
            .ok_or_else(|| KeyDecodeError::Data("RSA prime p must be > 1".into()))?,
    );
    let qm1_nz = Zeroizing::new(
        NonZero::new((*q_minus_1).clone())
            .into_option()
            .ok_or_else(|| KeyDecodeError::Data("RSA prime q must be > 1".into()))?,
    );

    // 2. dmp1 == d mod (p - 1) and dmq1 == d mod (q - 1)
    let exp_dmp1 = Zeroizing::new(d_int.rem(&pm1_nz));
    let exp_dmq1 = Zeroizing::new(d_int.rem(&qm1_nz));
    if !eq(&exp_dmp1, &dmp1_int) || !eq(&exp_dmq1, &dmq1_int) {
        return Err(KeyDecodeError::Data(
            "invalid RSA private key: CRT exponents do not match private exponent".into(),
        ));
    }

    // 3. (e * dmp1) mod (p - 1) == 1 and (e * dmq1) mod (q - 1) == 1
    let pm1_wide_nz = Zeroizing::new(
        NonZero::new((*p_minus_1).clone().resize(wide_bits))
            .into_option()
            .ok_or_else(|| KeyDecodeError::Data("RSA prime p must be > 1".into()))?,
    );
    let qm1_wide_nz = Zeroizing::new(
        NonZero::new((*q_minus_1).clone().resize(wide_bits))
            .into_option()
            .ok_or_else(|| KeyDecodeError::Data("RSA prime q must be > 1".into()))?,
    );
    let e_dmp1 = Zeroizing::new(&*e_int * &*dmp1_int);
    let e_dmq1 = Zeroizing::new(&*e_int * &*dmq1_int);
    let ed_p = Zeroizing::new(e_dmp1.rem(&pm1_wide_nz));
    let ed_q = Zeroizing::new(e_dmq1.rem(&qm1_wide_nz));
    if !eq(&ed_p, &one_wide) || !eq(&ed_q, &one_wide) {
        return Err(KeyDecodeError::Data(
            "invalid RSA private key: e * d != 1 mod lambda(n)".into(),
        ));
    }

    // 4. (iqmp * q) mod p == 1
    let p_wide_nz = Zeroizing::new(
        NonZero::new((*p_int).clone().resize(wide_bits))
            .into_option()
            .ok_or_else(|| KeyDecodeError::Data("RSA prime p must be > 1".into()))?,
    );
    let iqmp_q_prod = Zeroizing::new(&*iqmp_int * &*q_int);
    let iqmp_q = Zeroizing::new(iqmp_q_prod.rem(&p_wide_nz));
    if !eq(&iqmp_q, &one_wide) {
        return Err(KeyDecodeError::Data(
            "invalid RSA private key: iqmp * q != 1 mod p".into(),
        ));
    }

    Ok(())
}
