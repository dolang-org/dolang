use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use der::{Decode, Encode};
use dolang::runtime::{Error, Result, State, Strand, Value, value::View};
use pkcs8::{
    EncryptedPrivateKeyInfo,
    pkcs5::{self, pbes2},
};
use subtle::ConstantTimeEq;
use zeroize::{Zeroize, Zeroizing};

use crate::{
    crypto::{global::Global, module::as_secret_bytes, pbkdf2::Pbkdf2Hash},
    crypto_backend::{aes_cbc, pbkdf2, random_bytes},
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

/// Validates an optional `:password` argument for private key import/export.
pub(crate) fn parse_password<'v, 's>(
    strand: &mut Strand<'v, 's>,
    password: Option<&Value<'v>>,
    format: KeyFormat,
) -> Result<'v, 's, Option<Zeroizing<Vec<u8>>>> {
    let Some(password) = password else {
        return Ok(None);
    };
    if !matches!(format, KeyFormat::Der | KeyFormat::Pem) {
        return Err(Error::value(
            strand,
            "password: only supported for format: :DER: or :PEM:",
        ));
    }
    as_secret_bytes(strand, password).map(Some)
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
    let mut root = DerReader::new(der);
    let Ok(mut seq) = root.read_sequence() else {
        return false;
    };
    if root.finish("EncryptedPrivateKeyInfo").is_err() {
        return false;
    }
    let Ok(mut alg) = seq.read_sequence() else {
        return false;
    };
    let Ok(oid_bytes) = alg.read_oid() else {
        return false;
    };
    if der::asn1::ObjectIdentifier::from_bytes(oid_bytes).is_err() {
        return false;
    }
    seq.read_octet_string().is_ok() && seq.finish("EncryptedPrivateKeyInfo").is_ok()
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
            "failed to decrypt PKCS#8 private key (wrong password or corrupted data)",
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
    let mut root = DerReader::new(der);
    let inner = root.read_sequence().map_err(|e| e.into_error(strand))?;
    root.finish("PKCS#8").map_err(|e| e.into_error(strand))?;
    match inner.peek_tag() {
        Some(TAG_SEQUENCE) => {
            let Some(pw) = password else {
                return Err(Error::data(
                    strand,
                    "encrypted PKCS#8 private key requires a password",
                ));
            };
            decrypt_pkcs8_der(strand, der, pw).await
        }
        Some(TAG_INTEGER) => {
            if password.is_some() {
                return Err(Error::data(
                    strand,
                    "unexpected password for unencrypted private key",
                ));
            }
            Ok(Zeroizing::new(der.to_vec()))
        }
        _ => Err(Error::data(strand, "invalid PKCS#8 DER structure")),
    }
}

// ---------------------------------------------------------------------------
// Strict ASN.1 DER primitives
// ---------------------------------------------------------------------------

const TAG_INTEGER: u8 = 0x02;
const TAG_BIT_STRING: u8 = 0x03;
const TAG_OCTET_STRING: u8 = 0x04;
const TAG_NULL: u8 = 0x05;
const TAG_OID: u8 = 0x06;
const TAG_SEQUENCE: u8 = 0x30;
const TAG_CTX_0_CONSTRUCTED: u8 = 0xa0;
const TAG_CTX_1_CONSTRUCTED: u8 = 0xa1;
const TAG_CTX_1_PRIMITIVE: u8 = 0x81;

struct DerReader<'a> {
    buf: &'a [u8],
}

impl<'a> DerReader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf }
    }

    fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    fn peek_tag(&self) -> Option<u8> {
        self.buf.first().copied()
    }

    fn finish(self, label: &str) -> std::result::Result<(), KeyDecodeError> {
        if self.buf.is_empty() {
            Ok(())
        } else {
            Err(KeyDecodeError::Data(format!(
                "trailing bytes in DER {label}"
            )))
        }
    }

    fn read_tlv(&mut self, expected_tag: u8) -> std::result::Result<&'a [u8], KeyDecodeError> {
        let Some((&tag, rest)) = self.buf.split_first() else {
            return Err(KeyDecodeError::Data("unexpected end of DER input".into()));
        };
        if tag != expected_tag {
            return Err(KeyDecodeError::Data(format!(
                "unexpected DER tag 0x{tag:02x}, expected 0x{expected_tag:02x}"
            )));
        }
        let Some((&len_byte, rest)) = rest.split_first() else {
            return Err(KeyDecodeError::Data("truncated DER length".into()));
        };
        let (len, rest) = if len_byte & 0x80 == 0 {
            (usize::from(len_byte), rest)
        } else {
            let n = usize::from(len_byte & 0x7f);
            if n == 0 {
                return Err(KeyDecodeError::Data(
                    "indefinite DER length is not allowed".into(),
                ));
            }
            if n > std::mem::size_of::<usize>() || rest.len() < n {
                return Err(KeyDecodeError::Data("invalid DER length".into()));
            }
            let (len_bytes, rest) = rest.split_at(n);
            if len_bytes[0] == 0 {
                return Err(KeyDecodeError::Data(
                    "non-minimal DER length encoding".into(),
                ));
            }
            let mut len = 0usize;
            for &b in len_bytes {
                len = (len << 8) | usize::from(b);
            }
            if len < 128 {
                return Err(KeyDecodeError::Data(
                    "non-minimal DER length encoding".into(),
                ));
            }
            (len, rest)
        };
        if rest.len() < len {
            return Err(KeyDecodeError::Data("truncated DER value".into()));
        }
        let (val, rest) = rest.split_at(len);
        self.buf = rest;
        Ok(val)
    }

    fn read_sequence(&mut self) -> std::result::Result<DerReader<'a>, KeyDecodeError> {
        Ok(DerReader::new(self.read_tlv(TAG_SEQUENCE)?))
    }

    fn read_oid(&mut self) -> std::result::Result<&'a [u8], KeyDecodeError> {
        self.read_tlv(TAG_OID)
    }

    fn read_null(&mut self) -> std::result::Result<(), KeyDecodeError> {
        let val = self.read_tlv(TAG_NULL)?;
        if !val.is_empty() {
            return Err(KeyDecodeError::Data(
                "DER NULL must have zero length".into(),
            ));
        }
        Ok(())
    }

    fn read_integer_u8(&mut self) -> std::result::Result<u8, KeyDecodeError> {
        let val = self.read_tlv(TAG_INTEGER)?;
        if val.len() != 1 || val[0] & 0x80 != 0 {
            return Err(KeyDecodeError::Data("unsupported DER integer value".into()));
        }
        Ok(val[0])
    }

    fn read_octet_string(&mut self) -> std::result::Result<&'a [u8], KeyDecodeError> {
        self.read_tlv(TAG_OCTET_STRING)
    }

    fn read_bit_string_bytes(&mut self, tag: u8) -> std::result::Result<&'a [u8], KeyDecodeError> {
        let val = self.read_tlv(tag)?;
        let Some((&unused_bits, bytes)) = val.split_first() else {
            return Err(KeyDecodeError::Data("empty DER BIT STRING".into()));
        };
        if unused_bits != 0 {
            return Err(KeyDecodeError::Data(
                "DER BIT STRING must have 0 unused bits".into(),
            ));
        }
        Ok(bytes)
    }

    fn read_unsigned_integer_be(
        &mut self,
        label: &str,
    ) -> std::result::Result<Zeroizing<Vec<u8>>, KeyDecodeError> {
        let val = self.read_tlv(TAG_INTEGER)?;
        if val.is_empty() {
            return Err(KeyDecodeError::Data(format!("empty DER integer {label}")));
        }
        if val[0] & 0x80 != 0 {
            return Err(KeyDecodeError::Data(format!(
                "DER integer {label} must not be negative"
            )));
        }
        if val.len() > 1 && val[0] == 0 && val[1] & 0x80 == 0 {
            return Err(KeyDecodeError::Data(format!(
                "non-minimal DER integer encoding for {label}"
            )));
        }
        let mag = if val.len() > 1 && val[0] == 0 {
            &val[1..]
        } else {
            val
        };
        Ok(Zeroizing::new(mag.to_vec()))
    }

    fn read_unsigned_integer_be_32(
        &mut self,
        label: &str,
    ) -> std::result::Result<[u8; 32], KeyDecodeError> {
        let val = self.read_tlv(TAG_INTEGER)?;
        if val.is_empty() {
            return Err(KeyDecodeError::Data(format!("empty DER integer {label}")));
        }
        if val[0] & 0x80 != 0 {
            return Err(KeyDecodeError::Data(format!(
                "DER integer {label} must not be negative"
            )));
        }
        if val.len() > 1 && val[0] == 0 && val[1] & 0x80 == 0 {
            return Err(KeyDecodeError::Data(format!(
                "non-minimal DER integer encoding for {label}"
            )));
        }
        let mag = if val.len() > 1 && val[0] == 0 {
            &val[1..]
        } else {
            val
        };
        if mag.len() > 32 {
            return Err(KeyDecodeError::Data(format!(
                "DER integer {label} exceeds 32 bytes"
            )));
        }
        let mut out = [0u8; 32];
        out[32 - mag.len()..].copy_from_slice(mag);
        Ok(out)
    }
}

struct DerWriter {
    buf: Zeroizing<Vec<u8>>,
}

impl DerWriter {
    fn new() -> Self {
        Self {
            buf: Zeroizing::new(Vec::new()),
        }
    }

    fn write_len(&mut self, len: usize) {
        if len < 128 {
            self.buf.push(len as u8);
        } else {
            let bytes = len.to_be_bytes();
            let first = bytes
                .iter()
                .position(|&b| b != 0)
                .unwrap_or(bytes.len() - 1);
            let n = bytes.len() - first;
            self.buf.push(0x80 | n as u8);
            self.buf.extend_from_slice(&bytes[first..]);
        }
    }

    fn write_tlv(&mut self, tag: u8, value: &[u8]) {
        self.buf.push(tag);
        self.write_len(value.len());
        self.buf.extend_from_slice(value);
    }

    fn write_sequence(&mut self, build: impl FnOnce(&mut DerWriter)) {
        let mut inner = DerWriter::new();
        build(&mut inner);
        self.write_tlv(TAG_SEQUENCE, &inner.buf);
    }

    fn write_ctx_constructed(&mut self, tag: u8, build: impl FnOnce(&mut DerWriter)) {
        let mut inner = DerWriter::new();
        build(&mut inner);
        self.write_tlv(tag, &inner.buf);
    }

    fn write_integer_u8(&mut self, v: u8) {
        self.write_tlv(TAG_INTEGER, &[v]);
    }

    fn write_unsigned_integer_be(&mut self, bytes: &[u8]) {
        let first = bytes
            .iter()
            .position(|&b| b != 0)
            .unwrap_or(bytes.len().saturating_sub(1));
        let mag = &bytes[first..];
        if mag.is_empty() {
            self.write_tlv(TAG_INTEGER, &[0]);
            return;
        }
        let needs_pad = mag.first().is_some_and(|&b| b & 0x80 != 0);
        self.buf.push(TAG_INTEGER);
        self.write_len(mag.len() + usize::from(needs_pad));
        if needs_pad {
            self.buf.push(0);
        }
        self.buf.extend_from_slice(mag);
    }

    fn write_octet_string(&mut self, bytes: &[u8]) {
        self.write_tlv(TAG_OCTET_STRING, bytes);
    }

    fn write_bit_string(&mut self, tag: u8, bytes: &[u8]) {
        self.buf.push(tag);
        self.write_len(bytes.len() + 1);
        self.buf.push(0);
        self.buf.extend_from_slice(bytes);
    }

    fn write_oid(&mut self, oid: &[u8]) {
        self.write_tlv(TAG_OID, oid);
    }

    fn write_null(&mut self) {
        self.write_tlv(TAG_NULL, &[]);
    }

    fn into_inner(self) -> Zeroizing<Vec<u8>> {
        self.buf
    }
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
// RFC 8410 Ed25519 DER (SPKI / PKCS#8)
// ---------------------------------------------------------------------------

/// OID `1.3.101.112` (`id-Ed25519`, RFC 8410).
pub(crate) const ED25519_OID: &[u8] = &[0x2b, 0x65, 0x70];

/// ASN.1 DER X.509 `SubjectPublicKeyInfo` prefix for a 32-byte Ed25519 public key (RFC 8410).
pub(crate) const ED25519_SPKI_PREFIX: [u8; 12] = [
    0x30, 0x2a, // SEQUENCE (42 bytes)
    0x30, 0x05, // SEQUENCE (5 bytes) AlgorithmIdentifier
    0x06, 0x03, 0x2b, 0x65, 0x70, // OID 1.3.101.112 (id-Ed25519)
    0x03, 0x21, 0x00, // BIT STRING (33 bytes, 0 unused bits)
];

/// ASN.1 DER PKCS#8 v1 `PrivateKeyInfo` prefix for a 32-byte Ed25519 seed (RFC 8410).
pub(crate) const ED25519_PKCS8_PREFIX: [u8; 16] = [
    0x30, 0x2e, // SEQUENCE (46 bytes)
    0x02, 0x01, 0x00, // INTEGER 0 (version v1)
    0x30, 0x05, // SEQUENCE (5 bytes) AlgorithmIdentifier
    0x06, 0x03, 0x2b, 0x65, 0x70, // OID 1.3.101.112 (id-Ed25519)
    0x04, 0x22, // OCTET STRING (34 bytes)
    0x04, 0x20, // OCTET STRING (32 bytes)
];

pub(crate) const ED25519_SPKI_LEN: usize = ED25519_SPKI_PREFIX.len() + 32;
pub(crate) const ED25519_PKCS8_LEN: usize = ED25519_PKCS8_PREFIX.len() + 32;

fn check_ed25519_alg_id(outer: &mut DerReader<'_>) -> std::result::Result<(), KeyDecodeError> {
    let mut alg = outer.read_sequence()?;
    let oid = alg.read_oid()?;
    if oid != ED25519_OID {
        return Err(KeyDecodeError::Data(
            "DER AlgorithmIdentifier is not Ed25519".into(),
        ));
    }
    if !alg.is_empty() {
        return Err(KeyDecodeError::Data(
            "Ed25519 DER AlgorithmIdentifier must omit parameters".into(),
        ));
    }
    Ok(())
}

pub(crate) fn encode_ed25519_spki(pub_key: &[u8; 32]) -> [u8; ED25519_SPKI_LEN] {
    let mut out = [0u8; ED25519_SPKI_LEN];
    out[..ED25519_SPKI_PREFIX.len()].copy_from_slice(&ED25519_SPKI_PREFIX);
    out[ED25519_SPKI_PREFIX.len()..].copy_from_slice(pub_key);
    out
}

pub(crate) fn decode_ed25519_spki(der: &[u8]) -> std::result::Result<[u8; 32], KeyDecodeError> {
    let mut root = DerReader::new(der);
    let mut spki = root.read_sequence()?;
    root.finish("SPKI")?;
    check_ed25519_alg_id(&mut spki)?;
    let key_bytes = spki.read_bit_string_bytes(TAG_BIT_STRING)?;
    spki.finish("SPKI")?;
    key_bytes.try_into().map_err(|_| {
        KeyDecodeError::Data("Ed25519 SPKI public key must be exactly 32 bytes".into())
    })
}

pub(crate) fn encode_ed25519_pkcs8(seed: &[u8; 32]) -> Zeroizing<[u8; ED25519_PKCS8_LEN]> {
    let mut out = Zeroizing::new([0u8; ED25519_PKCS8_LEN]);
    out[..ED25519_PKCS8_PREFIX.len()].copy_from_slice(&ED25519_PKCS8_PREFIX);
    out[ED25519_PKCS8_PREFIX.len()..].copy_from_slice(seed);
    out
}

/// Decoded Ed25519 private key material and optional embedded public key.
pub(crate) struct DecodedEd25519Private {
    pub(crate) seed: Zeroizing<[u8; 32]>,
    pub(crate) public_key: Option<[u8; 32]>,
}

pub(crate) fn decode_ed25519_pkcs8(
    der: &[u8],
) -> std::result::Result<DecodedEd25519Private, KeyDecodeError> {
    let mut root = DerReader::new(der);
    let mut info = root.read_sequence()?;
    root.finish("PKCS#8")?;
    let version = info.read_integer_u8()?;
    if version != 0 && version != 1 {
        return Err(KeyDecodeError::Data(format!(
            "unsupported PKCS#8 version {version}"
        )));
    }
    check_ed25519_alg_id(&mut info)?;

    let mut priv_wrap = DerReader::new(info.read_octet_string()?);
    let seed_slice = priv_wrap.read_octet_string()?;
    priv_wrap.finish("CurvePrivateKey")?;
    let mut seed = Zeroizing::new([0u8; 32]);
    if seed_slice.len() != 32 {
        return Err(KeyDecodeError::Data(
            "Ed25519 PKCS#8 private key must be exactly 32 bytes".into(),
        ));
    }
    seed.copy_from_slice(seed_slice);

    let embedded_pub = if version == 0 {
        info.finish("PKCS#8")?;
        None
    } else {
        if info.peek_tag() == Some(TAG_CTX_0_CONSTRUCTED) {
            // Optional [0] IMPLICIT Attributes; validate TLV framing.
            let _attrs = info.read_tlv(TAG_CTX_0_CONSTRUCTED)?;
        }
        let pub_key = if info.peek_tag() == Some(TAG_CTX_1_PRIMITIVE) {
            let pub_bytes = info.read_bit_string_bytes(TAG_CTX_1_PRIMITIVE)?;
            let arr: [u8; 32] = pub_bytes.try_into().map_err(|_| {
                KeyDecodeError::Data(
                    "Ed25519 PKCS#8 embedded public key must be exactly 32 bytes".into(),
                )
            })?;
            Some(arr)
        } else {
            None
        };
        info.finish("PKCS#8")?;
        pub_key
    };

    Ok(DecodedEd25519Private {
        seed,
        public_key: embedded_pub,
    })
}

// ---------------------------------------------------------------------------
// RFC 7468 PEM framing
// ---------------------------------------------------------------------------

pub(crate) const PEM_LABEL_PUBLIC: &str = "PUBLIC KEY";
pub(crate) const PEM_LABEL_PRIVATE: &str = "PRIVATE KEY";
pub(crate) const PEM_LABEL_ENCRYPTED_PRIVATE: &str = "ENCRYPTED PRIVATE KEY";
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

// ---------------------------------------------------------------------------
// OpenSSH wire framing (RFC 4251 / RFC 8709 / PROTOCOL.key)
// ---------------------------------------------------------------------------

const SSH_ED25519_NAME: &[u8] = b"ssh-ed25519";
const OPENSSH_KEY_V1_MAGIC: &[u8] = b"openssh-key-v1\0";
const OPENSSH_NONE: &[u8] = b"none";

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

pub(crate) fn encode_openssh_ed25519_private(
    seed: &[u8; 32],
    pub_key: &[u8; 32],
    checkint: u32,
    comment: &str,
) -> Zeroizing<String> {
    let pub_blob = encode_ssh_ed25519_pub_blob(pub_key);

    let mut priv_writer = SshWriter::new();
    priv_writer.write_u32(checkint);
    priv_writer.write_u32(checkint);
    priv_writer.write_bytes(SSH_ED25519_NAME);
    priv_writer.write_bytes(pub_key);
    let mut key64 = Zeroizing::new([0u8; 64]);
    key64[..32].copy_from_slice(seed);
    key64[32..].copy_from_slice(pub_key);
    priv_writer.write_bytes(key64.as_slice());
    key64.zeroize();
    priv_writer.write_bytes(comment.as_bytes());
    let mut priv_blob = priv_writer.into_inner();
    let pad = (8 - (priv_blob.len() % 8)) % 8;
    for i in 1..=pad {
        priv_blob.push(i as u8);
    }

    let mut payload = SshWriter::new();
    payload.buf.extend_from_slice(OPENSSH_KEY_V1_MAGIC);
    payload.write_bytes(OPENSSH_NONE);
    payload.write_bytes(OPENSSH_NONE);
    payload.write_bytes(&[]);
    payload.write_u32(1);
    payload.write_bytes(&pub_blob);
    payload.write_bytes(&priv_blob);
    let payload_bytes = payload.into_inner();

    Zeroizing::new(encode_pem(PEM_LABEL_OPENSSH_PRIVATE, &payload_bytes, 70))
}

pub(crate) fn decode_openssh_ed25519_private(
    text: &str,
) -> std::result::Result<DecodedEd25519Private, KeyDecodeError> {
    let payload = decode_pem(text, PEM_LABEL_OPENSSH_PRIVATE)?;
    let Some(rest) = payload.strip_prefix(OPENSSH_KEY_V1_MAGIC) else {
        return Err(KeyDecodeError::Data("invalid OpenSSH key magic".into()));
    };
    let mut r = SshReader::new(rest);
    let cipher = r.read_bytes()?;
    let kdf = r.read_bytes()?;
    let kdf_opts = r.read_bytes()?;
    if cipher != OPENSSH_NONE || kdf != OPENSSH_NONE {
        return Err(KeyDecodeError::Unsupported(
            "encrypted OpenSSH private keys are not supported".into(),
        ));
    }
    if !kdf_opts.is_empty() {
        return Err(KeyDecodeError::Data(
            "unexpected kdf options for unencrypted OpenSSH key".into(),
        ));
    }
    let num_keys = r.read_u32()?;
    if num_keys != 1 {
        return Err(KeyDecodeError::Data(format!(
            "expected 1 key in OpenSSH private key file, got {num_keys}"
        )));
    }
    let pub_blob = r.read_bytes()?;
    let pub1 = decode_ssh_ed25519_pub_blob(pub_blob)?;
    let priv_blob = r.read_bytes()?;
    r.finish("private key container")?;

    if !priv_blob.len().is_multiple_of(8) {
        return Err(KeyDecodeError::Data(
            "OpenSSH private key block is not aligned to cipher block size".into(),
        ));
    }
    let mut pr = SshReader::new(priv_blob);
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
    let _comment = pr.read_bytes()?;
    let padding = pr.remaining();
    if padding.len() >= 8 {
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

    let mut seed = Zeroizing::new([0u8; 32]);
    seed.copy_from_slice(&key64[..32]);
    Ok(DecodedEd25519Private {
        seed,
        public_key: Some(pub1),
    })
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
const EC_PUBLIC_KEY_OID: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
/// OID `1.2.840.10045.3.1.7` (`prime256v1` / `secp256r1`, RFC 5480).
const P256_CURVE_OID: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];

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

/// ASN.1 DER X.509 `SubjectPublicKeyInfo` prefix for a 65-byte uncompressed P-256 point (RFC 5480).
pub(crate) const P256_SPKI_PREFIX: [u8; 26] = [
    0x30, 0x59, // SEQUENCE (89 bytes)
    0x30, 0x13, // SEQUENCE (19 bytes) AlgorithmIdentifier
    0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, // OID id-ecPublicKey
    0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, // OID prime256v1
    0x03, 0x42, 0x00, // BIT STRING (66 bytes, 0 unused bits)
];

pub(crate) const P256_SPKI_LEN: usize = P256_SPKI_PREFIX.len() + P256_POINT_LEN;

fn check_p256_alg_id(outer: &mut DerReader<'_>) -> std::result::Result<(), KeyDecodeError> {
    let mut alg = outer.read_sequence()?;
    let oid = alg.read_oid()?;
    if oid != EC_PUBLIC_KEY_OID {
        return Err(KeyDecodeError::Data(
            "DER AlgorithmIdentifier is not id-ecPublicKey".into(),
        ));
    }
    let curve = alg.read_oid()?;
    if curve != P256_CURVE_OID {
        return Err(KeyDecodeError::Data("DER EC curve is not P-256".into()));
    }
    alg.finish("AlgorithmIdentifier")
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

pub(crate) fn encode_p256_spki(pub_key: &[u8; P256_POINT_LEN]) -> [u8; P256_SPKI_LEN] {
    let mut out = [0u8; P256_SPKI_LEN];
    out[..P256_SPKI_PREFIX.len()].copy_from_slice(&P256_SPKI_PREFIX);
    out[P256_SPKI_PREFIX.len()..].copy_from_slice(pub_key);
    out
}

pub(crate) fn decode_p256_spki(
    der: &[u8],
) -> std::result::Result<[u8; P256_POINT_LEN], KeyDecodeError> {
    let mut root = DerReader::new(der);
    let mut spki = root.read_sequence()?;
    root.finish("SPKI")?;
    check_p256_alg_id(&mut spki)?;
    let key_bytes = spki.read_bit_string_bytes(TAG_BIT_STRING)?;
    spki.finish("SPKI")?;
    check_uncompressed_p256_point(key_bytes, "P-256 SPKI public key")
}

/// Decoded P-256 private key scalar and optional embedded uncompressed public key.
pub(crate) struct DecodedP256Private {
    pub(crate) scalar: Zeroizing<[u8; P256_SCALAR_LEN]>,
    pub(crate) public_key: Option<[u8; P256_POINT_LEN]>,
}

/// Encodes a P-256 private key as RFC 5208 / RFC 5915 PKCS#8 v1 `PrivateKeyInfo`
/// with `[1] publicKey` embedded (omitting redundant `[0] parameters`), matching
/// OpenSSL 3 output and ensuring compatibility with CNG and `SubtleCrypto`.
pub(crate) fn encode_p256_pkcs8(
    scalar: &[u8; P256_SCALAR_LEN],
    pub_key: &[u8; P256_POINT_LEN],
) -> Zeroizing<Vec<u8>> {
    let mut ec_priv = DerWriter::new();
    ec_priv.write_sequence(|s| {
        s.write_integer_u8(1);
        s.write_octet_string(scalar);
        s.write_ctx_constructed(TAG_CTX_1_CONSTRUCTED, |c| {
            c.write_bit_string(TAG_BIT_STRING, pub_key);
        });
    });
    let ec_priv_bytes = ec_priv.into_inner();

    let mut out = DerWriter::new();
    out.write_sequence(|s| {
        s.write_integer_u8(0);
        s.write_sequence(|alg| {
            alg.write_oid(EC_PUBLIC_KEY_OID);
            alg.write_oid(P256_CURVE_OID);
        });
        s.write_octet_string(&ec_priv_bytes);
    });
    out.into_inner()
}

pub(crate) fn decode_p256_pkcs8(
    der: &[u8],
) -> std::result::Result<DecodedP256Private, KeyDecodeError> {
    let mut root = DerReader::new(der);
    let mut info = root.read_sequence()?;
    root.finish("PKCS#8")?;
    let version = info.read_integer_u8()?;
    if version != 0 && version != 1 {
        return Err(KeyDecodeError::Data(format!(
            "unsupported PKCS#8 version {version}"
        )));
    }
    check_p256_alg_id(&mut info)?;

    let mut ec_reader = DerReader::new(info.read_octet_string()?);
    let mut ec = ec_reader.read_sequence()?;
    ec_reader.finish("ECPrivateKey")?;
    let ec_ver = ec.read_integer_u8()?;
    if ec_ver != 1 {
        return Err(KeyDecodeError::Data(format!(
            "unsupported ECPrivateKey version {ec_ver}"
        )));
    }
    let priv_slice = ec.read_octet_string()?;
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

    if ec.peek_tag() == Some(TAG_CTX_0_CONSTRUCTED) {
        let mut params = DerReader::new(ec.read_tlv(TAG_CTX_0_CONSTRUCTED)?);
        let curve = params.read_oid()?;
        params.finish("ECPrivateKey parameters")?;
        if curve != P256_CURVE_OID {
            return Err(KeyDecodeError::Data(
                "ECPrivateKey curve parameter is not P-256".into(),
            ));
        }
    }

    let mut embedded_pub = if ec.peek_tag() == Some(TAG_CTX_1_CONSTRUCTED) {
        let mut pub_wrap = DerReader::new(ec.read_tlv(TAG_CTX_1_CONSTRUCTED)?);
        let pub_bytes = pub_wrap.read_bit_string_bytes(TAG_BIT_STRING)?;
        pub_wrap.finish("ECPrivateKey publicKey")?;
        Some(check_uncompressed_p256_point(
            pub_bytes,
            "P-256 PKCS#8 embedded public key",
        )?)
    } else {
        None
    };
    ec.finish("ECPrivateKey")?;

    if version == 0 {
        info.finish("PKCS#8")?;
    } else {
        if info.peek_tag() == Some(TAG_CTX_0_CONSTRUCTED) {
            let _attrs = info.read_tlv(TAG_CTX_0_CONSTRUCTED)?;
        }
        if info.peek_tag() == Some(TAG_CTX_1_PRIMITIVE) {
            let pub_bytes = info.read_bit_string_bytes(TAG_CTX_1_PRIMITIVE)?;
            let outer_pub =
                check_uncompressed_p256_point(pub_bytes, "P-256 OneAsymmetricKey public key")?;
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
        info.finish("PKCS#8")?;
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

pub(crate) fn encode_openssh_p256_private(
    scalar: &[u8; P256_SCALAR_LEN],
    pub_key: &[u8; P256_POINT_LEN],
    checkint: u32,
    comment: &str,
) -> Zeroizing<String> {
    let pub_blob = encode_ssh_p256_pub_blob(pub_key);
    let mpint = encode_ssh_mpint_be(scalar);

    let mut priv_writer = SshWriter::new();
    priv_writer.write_u32(checkint);
    priv_writer.write_u32(checkint);
    priv_writer.write_bytes(SSH_P256_NAME);
    priv_writer.write_bytes(SSH_P256_CURVE);
    priv_writer.write_bytes(pub_key);
    priv_writer.write_bytes(&mpint);
    priv_writer.write_bytes(comment.as_bytes());
    let mut priv_blob = priv_writer.into_inner();
    let pad = (8 - (priv_blob.len() % 8)) % 8;
    for i in 1..=pad {
        priv_blob.push(i as u8);
    }

    let mut payload = SshWriter::new();
    payload.buf.extend_from_slice(OPENSSH_KEY_V1_MAGIC);
    payload.write_bytes(OPENSSH_NONE);
    payload.write_bytes(OPENSSH_NONE);
    payload.write_bytes(&[]);
    payload.write_u32(1);
    payload.write_bytes(&pub_blob);
    payload.write_bytes(&priv_blob);
    let payload_bytes = payload.into_inner();

    Zeroizing::new(encode_pem(PEM_LABEL_OPENSSH_PRIVATE, &payload_bytes, 70))
}

pub(crate) fn decode_openssh_p256_private(
    text: &str,
) -> std::result::Result<DecodedP256Private, KeyDecodeError> {
    let payload = decode_pem(text, PEM_LABEL_OPENSSH_PRIVATE)?;
    let Some(rest) = payload.strip_prefix(OPENSSH_KEY_V1_MAGIC) else {
        return Err(KeyDecodeError::Data("invalid OpenSSH key magic".into()));
    };
    let mut r = SshReader::new(rest);
    let cipher = r.read_bytes()?;
    let kdf = r.read_bytes()?;
    let kdf_opts = r.read_bytes()?;
    if cipher != OPENSSH_NONE || kdf != OPENSSH_NONE {
        return Err(KeyDecodeError::Unsupported(
            "encrypted OpenSSH private keys are not supported".into(),
        ));
    }
    if !kdf_opts.is_empty() {
        return Err(KeyDecodeError::Data(
            "unexpected kdf options for unencrypted OpenSSH key".into(),
        ));
    }
    let num_keys = r.read_u32()?;
    if num_keys != 1 {
        return Err(KeyDecodeError::Data(format!(
            "expected 1 key in OpenSSH private key file, got {num_keys}"
        )));
    }
    let pub_blob = r.read_bytes()?;
    let pub1 = decode_ssh_p256_pub_blob(pub_blob)?;
    let priv_blob = r.read_bytes()?;
    r.finish("private key container")?;

    if !priv_blob.len().is_multiple_of(8) {
        return Err(KeyDecodeError::Data(
            "OpenSSH private key block is not aligned to cipher block size".into(),
        ));
    }
    let mut pr = SshReader::new(priv_blob);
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
    let _comment = pr.read_bytes()?;
    let padding = pr.remaining();
    if padding.len() >= 8 {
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

    Ok(DecodedP256Private {
        scalar,
        public_key: Some(pub1),
    })
}

/// Encodes a 64-byte IEEE P1363 P-256 signature (`r || s`) as ASN.1 DER `Ecdsa-Sig-Value`.
pub(crate) fn encode_p256_sig_der(raw: &[u8; P256_SIG_LEN]) -> Vec<u8> {
    let mut w = DerWriter::new();
    w.write_sequence(|s| {
        s.write_unsigned_integer_be(&raw[..32]);
        s.write_unsigned_integer_be(&raw[32..]);
    });
    w.into_inner().to_vec()
}

/// Strictly decodes an ASN.1 DER `Ecdsa-Sig-Value` into 64-byte IEEE P1363 `r || s`.
///
/// Validates canonical DER framing and integer bounds (`<= 32` bytes, non-negative,
/// minimal encoding). Callers performing verification should additionally check
/// `is_valid_p256_scalar` on `r` and `s` so out-of-range values return `false`.
pub(crate) fn decode_p256_sig_der(
    der: &[u8],
) -> std::result::Result<[u8; P256_SIG_LEN], KeyDecodeError> {
    let mut root = DerReader::new(der);
    let mut seq = root.read_sequence()?;
    root.finish("ECDSA signature")?;
    let r = seq.read_unsigned_integer_be_32("r")?;
    let s = seq.read_unsigned_integer_be_32("s")?;
    seq.finish("ECDSA signature")?;
    let mut out = [0u8; P256_SIG_LEN];
    out[..32].copy_from_slice(&r);
    out[32..].copy_from_slice(&s);
    Ok(out)
}

// ---------------------------------------------------------------------------
// RSA constants, validation, DER (PKCS#1 / SPKI / PKCS#8), and OpenSSH framing
// ---------------------------------------------------------------------------

pub(crate) const RSA_MIN_BITS: usize = 2048;
pub(crate) const RSA_MAX_BITS: usize = 8192;

/// OID `1.2.840.113549.1.1.1` (`rsaEncryption`, RFC 8017).
const RSA_OID: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01];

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

fn check_rsa_alg_id(outer: &mut DerReader<'_>) -> std::result::Result<(), KeyDecodeError> {
    let mut alg = outer.read_sequence()?;
    let oid = alg.read_oid()?;
    if oid != RSA_OID {
        return Err(KeyDecodeError::Data(
            "DER AlgorithmIdentifier is not rsaEncryption".into(),
        ));
    }
    alg.read_null()?;
    alg.finish("AlgorithmIdentifier")
}

pub(crate) fn encode_rsa_pkcs1_public(n: &[u8], e: &[u8]) -> Vec<u8> {
    let mut w = DerWriter::new();
    w.write_sequence(|s| {
        s.write_unsigned_integer_be(n);
        s.write_unsigned_integer_be(e);
    });
    w.into_inner().to_vec()
}

pub(crate) fn decode_rsa_pkcs1_public(
    der: &[u8],
) -> std::result::Result<RsaPublicComponents, KeyDecodeError> {
    let mut root = DerReader::new(der);
    let mut seq = root.read_sequence()?;
    root.finish("RSAPublicKey")?;
    let n = seq.read_unsigned_integer_be("modulus")?;
    let e = seq.read_unsigned_integer_be("publicExponent")?;
    seq.finish("RSAPublicKey")?;
    validate_rsa_public(&n, &e)?;
    Ok(RsaPublicComponents {
        n: strip_leading_zeros(&n).to_vec(),
        e: strip_leading_zeros(&e).to_vec(),
    })
}

pub(crate) fn encode_rsa_spki(n: &[u8], e: &[u8]) -> Vec<u8> {
    let pkcs1 = encode_rsa_pkcs1_public(n, e);
    let mut w = DerWriter::new();
    w.write_sequence(|s| {
        s.write_sequence(|alg| {
            alg.write_oid(RSA_OID);
            alg.write_null();
        });
        s.write_bit_string(TAG_BIT_STRING, &pkcs1);
    });
    w.into_inner().to_vec()
}

pub(crate) fn decode_rsa_spki(
    der: &[u8],
) -> std::result::Result<RsaPublicComponents, KeyDecodeError> {
    let mut root = DerReader::new(der);
    let mut spki = root.read_sequence()?;
    root.finish("SPKI")?;
    check_rsa_alg_id(&mut spki)?;
    let pkcs1 = spki.read_bit_string_bytes(TAG_BIT_STRING)?;
    spki.finish("SPKI")?;
    decode_rsa_pkcs1_public(pkcs1)
}

pub(crate) fn encode_rsa_pkcs1_private(c: &RsaPrivateComponents) -> Zeroizing<Vec<u8>> {
    let mut w = DerWriter::new();
    w.write_sequence(|s| {
        s.write_integer_u8(0);
        s.write_unsigned_integer_be(&c.n);
        s.write_unsigned_integer_be(&c.e);
        s.write_unsigned_integer_be(&c.d);
        s.write_unsigned_integer_be(&c.p);
        s.write_unsigned_integer_be(&c.q);
        s.write_unsigned_integer_be(&c.dmp1);
        s.write_unsigned_integer_be(&c.dmq1);
        s.write_unsigned_integer_be(&c.iqmp);
    });
    w.into_inner()
}

pub(crate) fn decode_rsa_pkcs1_private(
    der: &[u8],
) -> std::result::Result<RsaPrivateComponents, KeyDecodeError> {
    let mut root = DerReader::new(der);
    let mut seq = root.read_sequence()?;
    root.finish("RSAPrivateKey")?;
    let version = seq.read_integer_u8()?;
    if version != 0 {
        return Err(KeyDecodeError::Unsupported(
            "multi-prime RSA private keys are not supported".into(),
        ));
    }
    let n = seq.read_unsigned_integer_be("modulus")?;
    let e = seq.read_unsigned_integer_be("publicExponent")?;
    let d = seq.read_unsigned_integer_be("privateExponent")?;
    let p = seq.read_unsigned_integer_be("prime1")?;
    let q = seq.read_unsigned_integer_be("prime2")?;
    let dmp1 = seq.read_unsigned_integer_be("exponent1")?;
    let dmq1 = seq.read_unsigned_integer_be("exponent2")?;
    let iqmp = seq.read_unsigned_integer_be("coefficient")?;
    seq.finish("RSAPrivateKey")?;
    validate_rsa_private_shape(&n, &e, &d, &p, &q, &iqmp, Some(&dmp1), Some(&dmq1))?;
    Ok(RsaPrivateComponents {
        n: Zeroizing::new(strip_leading_zeros(&n).to_vec()),
        e: strip_leading_zeros(&e).to_vec(),
        d: Zeroizing::new(strip_leading_zeros(&d).to_vec()),
        p: Zeroizing::new(strip_leading_zeros(&p).to_vec()),
        q: Zeroizing::new(strip_leading_zeros(&q).to_vec()),
        dmp1: Zeroizing::new(strip_leading_zeros(&dmp1).to_vec()),
        dmq1: Zeroizing::new(strip_leading_zeros(&dmq1).to_vec()),
        iqmp: Zeroizing::new(strip_leading_zeros(&iqmp).to_vec()),
    })
}

pub(crate) fn encode_rsa_pkcs8(c: &RsaPrivateComponents) -> Zeroizing<Vec<u8>> {
    let pkcs1 = encode_rsa_pkcs1_private(c);
    let mut w = DerWriter::new();
    w.write_sequence(|s| {
        s.write_integer_u8(0);
        s.write_sequence(|alg| {
            alg.write_oid(RSA_OID);
            alg.write_null();
        });
        s.write_octet_string(&pkcs1);
    });
    w.into_inner()
}

pub(crate) fn decode_rsa_pkcs8(
    der: &[u8],
) -> std::result::Result<RsaPrivateComponents, KeyDecodeError> {
    let mut root = DerReader::new(der);
    let mut info = root.read_sequence()?;
    root.finish("PKCS#8")?;
    let version = info.read_integer_u8()?;
    if version != 0 && version != 1 {
        return Err(KeyDecodeError::Data(format!(
            "unsupported PKCS#8 version {version}"
        )));
    }
    check_rsa_alg_id(&mut info)?;
    let pkcs1 = info.read_octet_string()?;
    let mut embedded_pub = None;
    if version == 1 {
        if info.peek_tag() == Some(TAG_CTX_0_CONSTRUCTED) {
            let _attrs = info.read_tlv(TAG_CTX_0_CONSTRUCTED)?;
        }
        if info.peek_tag() == Some(TAG_CTX_1_PRIMITIVE) {
            embedded_pub = Some(info.read_bit_string_bytes(TAG_CTX_1_PRIMITIVE)?);
        }
    }
    info.finish("PKCS#8")?;
    let comp = decode_rsa_pkcs1_private(pkcs1)?;
    if let Some(pub_bytes) = embedded_pub {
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

pub(crate) fn encode_openssh_rsa_private(
    c: &RsaPrivateComponents,
    checkint: u32,
    comment: &str,
) -> Zeroizing<String> {
    let pub_blob = encode_ssh_rsa_pub_blob(&c.n, &c.e);

    let mut priv_writer = SshWriter::new();
    priv_writer.write_u32(checkint);
    priv_writer.write_u32(checkint);
    priv_writer.write_bytes(SSH_RSA_NAME);
    encode_ssh_mpint_var(&mut priv_writer, &c.n);
    encode_ssh_mpint_var(&mut priv_writer, &c.e);
    encode_ssh_mpint_var(&mut priv_writer, &c.d);
    encode_ssh_mpint_var(&mut priv_writer, &c.iqmp);
    encode_ssh_mpint_var(&mut priv_writer, &c.p);
    encode_ssh_mpint_var(&mut priv_writer, &c.q);
    priv_writer.write_bytes(comment.as_bytes());
    let mut priv_blob = priv_writer.into_inner();
    let pad = (8 - (priv_blob.len() % 8)) % 8;
    for i in 1..=pad {
        priv_blob.push(i as u8);
    }

    let mut payload = SshWriter::new();
    payload.buf.extend_from_slice(OPENSSH_KEY_V1_MAGIC);
    payload.write_bytes(OPENSSH_NONE);
    payload.write_bytes(OPENSSH_NONE);
    payload.write_bytes(&[]);
    payload.write_u32(1);
    payload.write_bytes(&pub_blob);
    payload.write_bytes(&priv_blob);
    let payload_bytes = payload.into_inner();

    Zeroizing::new(encode_pem(PEM_LABEL_OPENSSH_PRIVATE, &payload_bytes, 70))
}

pub(crate) fn decode_openssh_rsa_private(
    text: &str,
) -> std::result::Result<DecodedRsaOpenSshPrivate, KeyDecodeError> {
    let payload = decode_pem(text, PEM_LABEL_OPENSSH_PRIVATE)?;
    let Some(rest) = payload.strip_prefix(OPENSSH_KEY_V1_MAGIC) else {
        return Err(KeyDecodeError::Data("invalid OpenSSH key magic".into()));
    };
    let mut r = SshReader::new(rest);
    let cipher = r.read_bytes()?;
    let kdf = r.read_bytes()?;
    let kdf_opts = r.read_bytes()?;
    if cipher != OPENSSH_NONE || kdf != OPENSSH_NONE {
        return Err(KeyDecodeError::Unsupported(
            "encrypted OpenSSH private keys are not supported".into(),
        ));
    }
    if !kdf_opts.is_empty() {
        return Err(KeyDecodeError::Data(
            "unexpected kdf options for unencrypted OpenSSH key".into(),
        ));
    }
    let num_keys = r.read_u32()?;
    if num_keys != 1 {
        return Err(KeyDecodeError::Data(format!(
            "expected 1 key in OpenSSH private key file, got {num_keys}"
        )));
    }
    let pub_blob = r.read_bytes()?;
    let pub1 = decode_ssh_rsa_pub_blob(pub_blob)?;
    let priv_blob = r.read_bytes()?;
    r.finish("private key container")?;

    if !priv_blob.len().is_multiple_of(8) {
        return Err(KeyDecodeError::Data(
            "OpenSSH private key block is not aligned to cipher block size".into(),
        ));
    }
    let mut pr = SshReader::new(priv_blob);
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
    let _comment = pr.read_bytes()?;
    let padding = pr.remaining();
    if padding.len() >= 8 {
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
    validate_rsa_private_shape(&n, &e, &d, &p, &q, &iqmp, None, None)?;
    Ok(DecodedRsaOpenSshPrivate {
        n,
        e: e.to_vec(),
        d,
        iqmp,
        p,
        q,
    })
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
    let ed_p = Zeroizing::new((&*e_int * &*dmp1_int).rem(&pm1_wide_nz));
    let ed_q = Zeroizing::new((&*e_int * &*dmq1_int).rem(&qm1_wide_nz));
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
    let iqmp_q = Zeroizing::new((&*iqmp_int * &*q_int).rem(&p_wide_nz));
    if !eq(&iqmp_q, &one_wide) {
        return Err(KeyDecodeError::Data(
            "invalid RSA private key: iqmp * q != 1 mod p".into(),
        ));
    }

    Ok(())
}
