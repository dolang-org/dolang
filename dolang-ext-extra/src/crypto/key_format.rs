use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use dolang::runtime::{Error, Result, State, Strand, Value, value::View};
use subtle::ConstantTimeEq;
use zeroize::{Zeroize, Zeroizing};

use crate::crypto::global::Global;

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
    if single_line && (text.contains('\r') || text.contains('\n')) {
        return Err(Error::value(
            strand,
            "comment: must not contain newline characters",
        ));
    }
    Ok(Some(text))
}

// ---------------------------------------------------------------------------
// Strict ASN.1 DER primitives
// ---------------------------------------------------------------------------

const TAG_INTEGER: u8 = 0x02;
const TAG_BIT_STRING: u8 = 0x03;
const TAG_OCTET_STRING: u8 = 0x04;
const TAG_OID: u8 = 0x06;
const TAG_SEQUENCE: u8 = 0x30;
const TAG_CTX_0_CONSTRUCTED: u8 = 0xa0;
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
const PEM_LABEL_ENCRYPTED_PRIVATE: &str = "ENCRYPTED PRIVATE KEY";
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

pub(crate) fn decode_pem(
    text: &str,
    expected_label: &str,
) -> std::result::Result<Zeroizing<Vec<u8>>, KeyDecodeError> {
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
    if expected_label == PEM_LABEL_PRIVATE && begin_label == PEM_LABEL_ENCRYPTED_PRIVATE {
        return Err(KeyDecodeError::Unsupported(
            "encrypted PKCS#8 private keys are not supported".into(),
        ));
    }
    if begin_label != expected_label {
        return Err(KeyDecodeError::Data(format!(
            "unexpected PEM label {begin_label:?}, expected {expected_label:?}"
        )));
    }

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
    Ok(decoded)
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
        self.write_u32(data.len() as u32);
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
