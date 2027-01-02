mod build;

use std::{
    collections::HashSet,
    hash::{Hash, Hasher},
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    ops::{BitAnd, BitOr, BitXor, Not},
    sync::Arc,
};

use der::{
    Decode, Encode, Tag, Tagged,
    asn1::{Ia5StringRef, ObjectIdentifier, PrintableStringRef, Utf8StringRef},
};
use dolang::runtime::{
    AllocExt, Args, Error, Instance, Object, Result, Slot, State, Strand, Type, Value,
    object::{ArrayLike, DictLike, DictViewSink, FlagLike, FlagsTypeExt, TypeBuilder, fmt},
    unpack,
    value::{Nil, View, fmt::Format},
    with_instance, with_slots,
};
use x509_cert::{
    Certificate as X509Cert, Version,
    ext::{
        Extension, Extensions,
        pkix::{
            AuthorityKeyIdentifier, BasicConstraints, ExtendedKeyUsage as X509ExtendedKeyUsage,
            KeyUsage as X509KeyUsage, KeyUsages, SubjectAltName, SubjectKeyIdentifier,
            name::GeneralName,
        },
    },
    name::Name as X509Name,
    request::CertReq,
    time::Time as X509Time,
};

use crate::{
    crypto::{
        ed25519,
        global::{Global, Tag as CryptoTag},
        key_format::{
            KeyFormat, PEM_LABEL_CERTIFICATE, PEM_LABEL_CSR, PEM_LABEL_NEW_CSR, bytes_as_utf8,
            decode_pem, decode_pem_any, decode_pem_bundle, encode_pem, key_input_bytes,
        },
        p256,
        rsa::{self, parse_hash},
        x509::build::{
            CertBuildParams, CsrBuildParams, DEFAULT_VALIDITY_SECS, SigningKeyKind, build_name,
            classify_private_key, compute_ski_from_spki, current_unix_secs,
            extract_public_key_spki, sign_certificate, sign_csr, validate_sans,
            verify_signature_over_tbs,
        },
    },
    crypto_backend::hash::hash as backend_hash,
};

// Public key algorithm OIDs
const OID_ED25519: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.3.101.112");
const OID_EC_PUBLIC_KEY: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.10045.2.1");
const OID_PRIME256V1: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.10045.3.1.7");
const OID_RSA_ENCRYPTION: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.1");

// Signature algorithm OIDs
const OID_ECDSA_WITH_SHA256: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.10045.4.3.2");
const OID_SHA256_WITH_RSA: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.11");
const OID_SHA384_WITH_RSA: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.12");
const OID_SHA512_WITH_RSA: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.13");

// X.509 v3 extension OIDs (RFC 5280)
const OID_EXT_SUBJECT_KEY_IDENTIFIER: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.5.29.14");
const OID_EXT_KEY_USAGE: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.5.29.15");
const OID_EXT_SUBJECT_ALT_NAME: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.5.29.17");
const OID_EXT_BASIC_CONSTRAINTS: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.5.29.19");
const OID_EXT_AUTHORITY_KEY_IDENTIFIER: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("2.5.29.35");
const OID_EXT_EXTENDED_KEY_USAGE: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.5.29.37");

// PKCS#9 extensionRequest attribute OID (RFC 2985)
const OID_PKCS9_EXTENSION_REQUEST: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("1.2.840.113549.1.9.14");

// Well-known Extended Key Usage OIDs (RFC 5280 Section 4.2.1.12)
const OID_EKU_SERVER_AUTH: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.3.6.1.5.5.7.3.1");
const OID_EKU_CLIENT_AUTH: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.3.6.1.5.5.7.3.2");
const OID_EKU_CODE_SIGNING: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.3.6.1.5.5.7.3.3");
const OID_EKU_EMAIL_PROTECTION: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("1.3.6.1.5.5.7.3.4");
const OID_EKU_TIME_STAMPING: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.3.6.1.5.5.7.3.8");
const OID_EKU_OCSP_SIGNING: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.3.6.1.5.5.7.3.9");

// Standard Distinguished Name attribute OIDs
const OID_ATTR_CN: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.5.4.3");
const OID_ATTR_SERIAL_NUMBER: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.5.4.5");
const OID_ATTR_C: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.5.4.6");
const OID_ATTR_L: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.5.4.7");
const OID_ATTR_ST: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.5.4.8");
const OID_ATTR_STREET: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.5.4.9");
const OID_ATTR_O: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.5.4.10");
const OID_ATTR_OU: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.5.4.11");
const OID_ATTR_DC: ObjectIdentifier = ObjectIdentifier::new_unwrap("0.9.2342.19200300.100.1.25");
const OID_ATTR_UID: ObjectIdentifier = ObjectIdentifier::new_unwrap("0.9.2342.19200300.100.1.1");
const OID_ATTR_EMAIL: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.9.1");

const NANOS_PER_SEC_I128: i128 = 1_000_000_000;

/// RFC 5280 Key Usage bitset (9 named bits).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct KeyUsage(u16);

impl KeyUsage {
    pub(crate) const DIGITAL_SIGNATURE: Self = Self(1 << 0);
    pub(crate) const CONTENT_COMMITMENT: Self = Self(1 << 1);
    pub(crate) const KEY_ENCIPHERMENT: Self = Self(1 << 2);
    pub(crate) const DATA_ENCIPHERMENT: Self = Self(1 << 3);
    pub(crate) const KEY_AGREEMENT: Self = Self(1 << 4);
    pub(crate) const KEY_CERT_SIGN: Self = Self(1 << 5);
    pub(crate) const CRL_SIGN: Self = Self(1 << 6);
    pub(crate) const ENCIPHER_ONLY: Self = Self(1 << 7);
    pub(crate) const DECIPHER_ONLY: Self = Self(1 << 8);
    const ALL_BITS: u16 = 0x01ff;

    pub(super) const fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub(super) const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    fn from_x509(ku: X509KeyUsage) -> Self {
        let mut bits = Self(0);
        let flags = ku.0;
        if flags.contains(KeyUsages::DigitalSignature) {
            bits = bits | Self::DIGITAL_SIGNATURE;
        }
        if flags.contains(KeyUsages::NonRepudiation) {
            bits = bits | Self::CONTENT_COMMITMENT;
        }
        if flags.contains(KeyUsages::KeyEncipherment) {
            bits = bits | Self::KEY_ENCIPHERMENT;
        }
        if flags.contains(KeyUsages::DataEncipherment) {
            bits = bits | Self::DATA_ENCIPHERMENT;
        }
        if flags.contains(KeyUsages::KeyAgreement) {
            bits = bits | Self::KEY_AGREEMENT;
        }
        if flags.contains(KeyUsages::KeyCertSign) {
            bits = bits | Self::KEY_CERT_SIGN;
        }
        if flags.contains(KeyUsages::CRLSign) {
            bits = bits | Self::CRL_SIGN;
        }
        if flags.contains(KeyUsages::EncipherOnly) {
            bits = bits | Self::ENCIPHER_ONLY;
        }
        if flags.contains(KeyUsages::DecipherOnly) {
            bits = bits | Self::DECIPHER_ONLY;
        }
        bits
    }

    pub(super) fn to_x509(self) -> X509KeyUsage {
        let mut flags = der::flagset::FlagSet::default();
        if self.contains(Self::DIGITAL_SIGNATURE) {
            flags |= KeyUsages::DigitalSignature;
        }
        if self.contains(Self::CONTENT_COMMITMENT) {
            flags |= KeyUsages::NonRepudiation;
        }
        if self.contains(Self::KEY_ENCIPHERMENT) {
            flags |= KeyUsages::KeyEncipherment;
        }
        if self.contains(Self::DATA_ENCIPHERMENT) {
            flags |= KeyUsages::DataEncipherment;
        }
        if self.contains(Self::KEY_AGREEMENT) {
            flags |= KeyUsages::KeyAgreement;
        }
        if self.contains(Self::KEY_CERT_SIGN) {
            flags |= KeyUsages::KeyCertSign;
        }
        if self.contains(Self::CRL_SIGN) {
            flags |= KeyUsages::CRLSign;
        }
        if self.contains(Self::ENCIPHER_ONLY) {
            flags |= KeyUsages::EncipherOnly;
        }
        if self.contains(Self::DECIPHER_ONLY) {
            flags |= KeyUsages::DecipherOnly;
        }
        X509KeyUsage(flags)
    }
}

impl BitOr for KeyUsage {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl BitAnd for KeyUsage {
    type Output = Self;
    fn bitand(self, rhs: Self) -> Self {
        Self(self.0 & rhs.0)
    }
}

impl BitXor for KeyUsage {
    type Output = Self;
    fn bitxor(self, rhs: Self) -> Self {
        Self(self.0 ^ rhs.0)
    }
}

impl Not for KeyUsage {
    type Output = Self;
    fn not(self) -> Self {
        Self((!self.0) & Self::ALL_BITS)
    }
}

impl FlagLike for KeyUsage {
    const ZERO: Self = Self(0);
    const MODULE: &'static str = "crypto.x509";
    const NAME: &'static str = "KeyUsage";
    const BITS: &'static [(&'static str, Self)] = &[
        ("DIGITAL_SIGNATURE", Self::DIGITAL_SIGNATURE),
        ("CONTENT_COMMITMENT", Self::CONTENT_COMMITMENT),
        ("KEY_ENCIPHERMENT", Self::KEY_ENCIPHERMENT),
        ("DATA_ENCIPHERMENT", Self::DATA_ENCIPHERMENT),
        ("KEY_AGREEMENT", Self::KEY_AGREEMENT),
        ("KEY_CERT_SIGN", Self::KEY_CERT_SIGN),
        ("CRL_SIGN", Self::CRL_SIGN),
        ("ENCIPHER_ONLY", Self::ENCIPHER_ONLY),
        ("DECIPHER_ONLY", Self::DECIPHER_ONLY),
    ];

    fn rank(self) -> usize {
        self.0.count_ones() as usize
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum ExtendedKeyUsageEntry {
    ServerAuth,
    ClientAuth,
    CodeSigning,
    EmailProtection,
    TimeStamping,
    OcspSigning,
    Oid(String),
}

impl ExtendedKeyUsageEntry {
    fn from_oid(oid: ObjectIdentifier) -> Self {
        if oid == OID_EKU_SERVER_AUTH {
            Self::ServerAuth
        } else if oid == OID_EKU_CLIENT_AUTH {
            Self::ClientAuth
        } else if oid == OID_EKU_CODE_SIGNING {
            Self::CodeSigning
        } else if oid == OID_EKU_EMAIL_PROTECTION {
            Self::EmailProtection
        } else if oid == OID_EKU_TIME_STAMPING {
            Self::TimeStamping
        } else if oid == OID_EKU_OCSP_SIGNING {
            Self::OcspSigning
        } else {
            Self::Oid(oid.to_string())
        }
    }

    pub(super) fn to_oid(&self) -> std::result::Result<ObjectIdentifier, String> {
        match self {
            Self::ServerAuth => Ok(OID_EKU_SERVER_AUTH),
            Self::ClientAuth => Ok(OID_EKU_CLIENT_AUTH),
            Self::CodeSigning => Ok(OID_EKU_CODE_SIGNING),
            Self::EmailProtection => Ok(OID_EKU_EMAIL_PROTECTION),
            Self::TimeStamping => Ok(OID_EKU_TIME_STAMPING),
            Self::OcspSigning => Ok(OID_EKU_OCSP_SIGNING),
            Self::Oid(s) => ObjectIdentifier::new(s)
                .map_err(|_| format!("invalid extended key usage OID: {s:?}")),
        }
    }

    fn store<'v>(
        &self,
        strand: &mut Strand<'v, '_>,
        global: State<'v, Global<'v>>,
        out: Slot<'v, '_>,
    ) {
        let syms = &global.syms;
        match self {
            Self::ServerAuth => strand.store(out, syms.server_auth),
            Self::ClientAuth => strand.store(out, syms.client_auth),
            Self::CodeSigning => strand.store(out, syms.code_signing),
            Self::EmailProtection => strand.store(out, syms.email_protection),
            Self::TimeStamping => strand.store(out, syms.time_stamping),
            Self::OcspSigning => strand.store(out, syms.ocsp_signing),
            Self::Oid(oid) => strand.store(out, oid.as_str()),
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct ParsedName {
    pub(super) rfc4514: String,
    pub(super) attrs: Vec<(String, String)>,
    pub(super) der: Option<Vec<u8>>,
}

impl PartialEq for ParsedName {
    fn eq(&self, other: &Self) -> bool {
        self.rfc4514 == other.rfc4514 && self.attrs == other.attrs
    }
}

impl Eq for ParsedName {}

impl Hash for ParsedName {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.rfc4514.hash(state);
        self.attrs.hash(state);
    }
}

impl ParsedName {
    pub(super) fn from_x509(name: &X509Name) -> Self {
        let mut attrs = Vec::new();
        for rdn in &name.0 {
            for atv in rdn.0.iter() {
                let key = attr_oid_name(atv.oid);
                let value = decode_attr_value(&atv.value);
                attrs.push((key, value));
            }
        }
        Self {
            rfc4514: name.to_string(),
            attrs,
            der: name.to_der().ok(),
        }
    }

    fn first(&self, key: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }
}

fn attr_oid_name(oid: ObjectIdentifier) -> String {
    if oid == OID_ATTR_CN {
        "CN".into()
    } else if oid == OID_ATTR_O {
        "O".into()
    } else if oid == OID_ATTR_OU {
        "OU".into()
    } else if oid == OID_ATTR_C {
        "C".into()
    } else if oid == OID_ATTR_L {
        "L".into()
    } else if oid == OID_ATTR_ST {
        "ST".into()
    } else if oid == OID_ATTR_STREET {
        "STREET".into()
    } else if oid == OID_ATTR_DC {
        "DC".into()
    } else if oid == OID_ATTR_UID {
        "UID".into()
    } else if oid == OID_ATTR_SERIAL_NUMBER {
        "SERIALNUMBER".into()
    } else if oid == OID_ATTR_EMAIL {
        "EMAIL".into()
    } else {
        oid.to_string()
    }
}

fn decode_attr_value(any: &der::Any) -> String {
    let bytes = any.value();
    match any.tag() {
        Tag::Utf8String => Utf8StringRef::new(bytes)
            .map(|s| s.as_str().to_owned())
            .unwrap_or_else(|_| String::from_utf8_lossy(bytes).into_owned()),
        Tag::PrintableString => PrintableStringRef::new(bytes)
            .map(|s| s.as_str().to_owned())
            .unwrap_or_else(|_| String::from_utf8_lossy(bytes).into_owned()),
        Tag::Ia5String => Ia5StringRef::new(bytes)
            .map(|s| s.as_str().to_owned())
            .unwrap_or_else(|_| String::from_utf8_lossy(bytes).into_owned()),
        Tag::BmpString => {
            let (chunks, remainder) = bytes.as_chunks::<2>();
            if remainder.is_empty() {
                let units: Vec<u16> = chunks
                    .iter()
                    .map(|&[hi, lo]| u16::from_be_bytes([hi, lo]))
                    .collect();
                String::from_utf16_lossy(&units)
            } else {
                String::from_utf8_lossy(bytes).into_owned()
            }
        }
        Tag::TeletexString => bytes.iter().map(|&b| char::from(b)).collect(),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub(super) struct ParsedSans {
    pub(super) dns: Vec<String>,
    pub(super) ip: Vec<String>,
    pub(super) uri: Vec<String>,
    pub(super) email: Vec<String>,
}

impl ParsedSans {
    pub(super) fn is_empty(&self) -> bool {
        self.dns.is_empty() && self.ip.is_empty() && self.uri.is_empty() && self.email.is_empty()
    }
}

/// Converts a civil calendar date to days since Unix epoch (1970-01-01) using
/// Howard Hinnant's algorithm. Handles all RFC 5280 dates (years 0000–9999).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn x509_time_to_unix_nanos(t: &X509Time) -> i128 {
    let dt = match t {
        X509Time::UtcTime(u) => u.to_date_time(),
        X509Time::GeneralTime(g) => g.to_date_time(),
    };
    let days = days_from_civil(
        i64::from(dt.year()),
        i64::from(dt.month()),
        i64::from(dt.day()),
    );
    let secs = i128::from(days) * 86_400
        + i128::from(dt.hour()) * 3_600
        + i128::from(dt.minutes()) * 60
        + i128::from(dt.seconds());
    secs * NANOS_PER_SEC_I128
}

// ---------------------------------------------------------------------------
// Shared extension parsing and Do argument helpers
// ---------------------------------------------------------------------------

#[derive(Default)]
struct ParsedExtensions {
    is_ca: bool,
    path_len: Option<i64>,
    sans: ParsedSans,
    key_usage: KeyUsage,
    has_key_usage: bool,
    extended_key_usage: Vec<ExtendedKeyUsageEntry>,
    subject_key_id: Option<Vec<u8>>,
    authority_key_id: Option<Vec<u8>>,
}

/// Maximum DER size accepted for a single X.509 certificate or CSR (1 MiB).
const MAX_X509_DER_BYTES: usize = 1024 * 1024;

/// Maximum number of certificates accepted in a single PEM bundle.
const MAX_PEM_BUNDLE_CERTS: usize = 1024;

fn validate_sig_alg_params<'v, 's>(
    strand: &mut Strand<'v, 's>,
    alg: &x509_cert::spki::AlgorithmIdentifierOwned,
) -> Result<'v, 's, ()> {
    if alg.oid == OID_ED25519 || alg.oid == OID_ECDSA_WITH_SHA256 {
        if alg.parameters.is_some() {
            return Err(Error::data(
                strand,
                format!(
                    "signature algorithm {} must have absent parameters",
                    alg.oid
                ),
            ));
        }
    } else if alg.oid == OID_SHA256_WITH_RSA
        || alg.oid == OID_SHA384_WITH_RSA
        || alg.oid == OID_SHA512_WITH_RSA
    {
        let is_null = alg
            .parameters
            .as_ref()
            .is_some_and(|p| p.tag() == Tag::Null && p.value().is_empty());
        if !is_null {
            return Err(Error::data(
                strand,
                format!("signature algorithm {} must have NULL parameters", alg.oid),
            ));
        }
    }
    Ok(())
}

fn parse_extensions<'v, 's>(
    strand: &mut Strand<'v, 's>,
    extensions: &[Extension],
) -> Result<'v, 's, ParsedExtensions> {
    let mut parsed = ParsedExtensions::default();
    let mut seen_oids = HashSet::with_capacity(extensions.len());
    for ext in extensions {
        if !seen_oids.insert(ext.extn_id) {
            return Err(Error::data(
                strand,
                format!("duplicate X.509 extension OID: {}", ext.extn_id),
            ));
        }
        let ext_bytes = ext.extn_value.as_bytes();
        if ext.extn_id == OID_EXT_BASIC_CONSTRAINTS {
            let bc = BasicConstraints::from_der(ext_bytes).map_err(|e| {
                Error::data(strand, format!("invalid BasicConstraints extension: {e}"))
            })?;
            if !bc.ca && bc.path_len_constraint.is_some() {
                return Err(Error::data(
                    strand,
                    "invalid BasicConstraints extension: pathLenConstraint requires cA = true",
                ));
            }
            parsed.is_ca = bc.ca;
            parsed.path_len = bc.path_len_constraint.map(i64::from);
        } else if ext.extn_id == OID_EXT_KEY_USAGE {
            let ku = X509KeyUsage::from_der(ext_bytes)
                .map_err(|e| Error::data(strand, format!("invalid KeyUsage extension: {e}")))?;
            parsed.key_usage = KeyUsage::from_x509(ku);
            parsed.has_key_usage = true;
        } else if ext.extn_id == OID_EXT_EXTENDED_KEY_USAGE {
            let eku = X509ExtendedKeyUsage::from_der(ext_bytes).map_err(|e| {
                Error::data(strand, format!("invalid ExtendedKeyUsage extension: {e}"))
            })?;
            for oid in eku.0 {
                parsed
                    .extended_key_usage
                    .push(ExtendedKeyUsageEntry::from_oid(oid));
            }
        } else if ext.extn_id == OID_EXT_SUBJECT_KEY_IDENTIFIER {
            let ski = SubjectKeyIdentifier::from_der(ext_bytes).map_err(|e| {
                Error::data(
                    strand,
                    format!("invalid SubjectKeyIdentifier extension: {e}"),
                )
            })?;
            parsed.subject_key_id = Some(ski.0.as_bytes().to_vec());
        } else if ext.extn_id == OID_EXT_AUTHORITY_KEY_IDENTIFIER {
            let aki = AuthorityKeyIdentifier::from_der(ext_bytes).map_err(|e| {
                Error::data(
                    strand,
                    format!("invalid AuthorityKeyIdentifier extension: {e}"),
                )
            })?;
            parsed.authority_key_id = aki.key_identifier.map(|oct| oct.as_bytes().to_vec());
        } else if ext.extn_id == OID_EXT_SUBJECT_ALT_NAME {
            let san = SubjectAltName::from_der(ext_bytes).map_err(|e| {
                Error::data(strand, format!("invalid SubjectAltName extension: {e}"))
            })?;
            for gn in san.0 {
                match gn {
                    GeneralName::DnsName(name) => parsed.sans.dns.push(name.as_str().to_owned()),
                    GeneralName::Rfc822Name(email) => {
                        parsed.sans.email.push(email.as_str().to_owned())
                    }
                    GeneralName::UniformResourceIdentifier(uri) => {
                        parsed.sans.uri.push(uri.as_str().to_owned())
                    }
                    GeneralName::IpAddress(octets) => {
                        let bytes = octets.as_bytes();
                        let ip = match bytes.len() {
                            4 => {
                                let arr: [u8; 4] = bytes.try_into().unwrap();
                                IpAddr::V4(Ipv4Addr::from(arr))
                            }
                            16 => {
                                let arr: [u8; 16] = bytes.try_into().unwrap();
                                IpAddr::V6(Ipv6Addr::from(arr))
                            }
                            n => {
                                return Err(Error::data(
                                    strand,
                                    format!(
                                        "invalid IP address SAN length: expected 4 or 16 bytes, got {n}"
                                    ),
                                ));
                            }
                        };
                        parsed.sans.ip.push(ip.to_string());
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(parsed)
}

async fn collect_str_iterable<'v, 's>(
    strand: &mut Strand<'v, 's>,
    val: &Value<'v>,
    label: &str,
) -> Result<'v, 's, Vec<String>> {
    let mut out = Vec::new();
    with_slots!(strand, |mut iter, mut item| {
        val.iter(strand, &mut iter).await?;
        while iter.next(strand, &mut item).await? {
            let Some(s) = item.as_str(strand) else {
                return Err(Error::type_error(strand, format!("{label}: expected Str")));
            };
            out.push(strand.access(|x| s.as_str(x).to_owned()));
        }
    });
    Ok(out)
}

async fn parse_eku_iterable<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, Global<'v>>,
    val: &Value<'v>,
) -> Result<'v, 's, Vec<ExtendedKeyUsageEntry>> {
    let syms = &global.syms;
    let mut out = Vec::new();
    with_slots!(strand, |mut iter, mut item| {
        val.iter(strand, &mut iter).await?;
        while iter.next(strand, &mut item).await? {
            let entry = match item.view(strand.vm()) {
                View::Sym(s) if s == syms.server_auth => ExtendedKeyUsageEntry::ServerAuth,
                View::Sym(s) if s == syms.client_auth => ExtendedKeyUsageEntry::ClientAuth,
                View::Sym(s) if s == syms.code_signing => ExtendedKeyUsageEntry::CodeSigning,
                View::Sym(s) if s == syms.email_protection => {
                    ExtendedKeyUsageEntry::EmailProtection
                }
                View::Sym(s) if s == syms.time_stamping => ExtendedKeyUsageEntry::TimeStamping,
                View::Sym(s) if s == syms.ocsp_signing => ExtendedKeyUsageEntry::OcspSigning,
                View::Sym(_) => {
                    return Err(Error::value(
                        strand,
                        "extended_key_usage: unknown symbol; expected :SERVER_AUTH:, :CLIENT_AUTH:, :CODE_SIGNING:, :EMAIL_PROTECTION:, :TIME_STAMPING:, :OCSP_SIGNING:, or dotted OID Str",
                    ));
                }
                View::Str(s) => {
                    let text = strand.access(|x| s.as_str(x).to_owned());
                    if ObjectIdentifier::new(&text).is_err() {
                        return Err(Error::value(
                            strand,
                            format!("extended_key_usage: invalid OID {text:?}"),
                        ));
                    }
                    ExtendedKeyUsageEntry::Oid(text)
                }
                _ => {
                    return Err(Error::type_error(
                        strand,
                        "extended_key_usage: expected Sym or Str",
                    ));
                }
            };
            out.push(entry);
        }
    });
    Ok(out)
}

fn parse_opt_str_arg<'v, 's>(
    strand: &mut Strand<'v, 's>,
    val: Option<&Value<'v>>,
    label: &str,
) -> Result<'v, 's, Option<String>> {
    let Some(val) = val else {
        return Ok(None);
    };
    match val.view(strand.vm()) {
        View::Nil => Ok(None),
        View::Str(s) => Ok(Some(strand.access(|x| s.as_str(x).to_owned()))),
        _ => Err(Error::type_error(
            strand,
            format!("{label}: expected Str or nil"),
        )),
    }
}

fn parse_opt_bool_arg<'v, 's>(
    strand: &mut Strand<'v, 's>,
    val: Option<&Value<'v>>,
    default: bool,
    label: &str,
) -> Result<'v, 's, bool> {
    let Some(val) = val else {
        return Ok(default);
    };
    match val.view(strand.vm()) {
        View::Bool(b) => Ok(b),
        _ => Err(Error::type_error(strand, format!("{label}: expected Bool"))),
    }
}

fn parse_opt_path_len<'v, 's>(
    strand: &mut Strand<'v, 's>,
    val: Option<&Value<'v>>,
    is_ca: bool,
) -> Result<'v, 's, Option<u8>> {
    let Some(val) = val else {
        return Ok(None);
    };
    match val.view(strand.vm()) {
        View::Nil => Ok(None),
        View::Int(n) => {
            if !is_ca {
                return Err(Error::value(
                    strand,
                    "path_len: only permitted when is_ca is true",
                ));
            }
            let v = u8::try_from(n).map_err(|_| {
                Error::value(strand, "path_len: must be an integer between 0 and 255")
            })?;
            Ok(Some(v))
        }
        _ => Err(Error::type_error(strand, "path_len: expected Int or nil")),
    }
}

fn parse_opt_name<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, Global<'v>>,
    val: Option<&Value<'v>>,
) -> Result<'v, 's, Option<Arc<ParsedName>>> {
    let Some(val) = val else {
        return Ok(None);
    };
    let Some(cast) = global.types.x509_name.cast(val) else {
        return Err(Error::type_error(
            strand,
            "subject: expected crypto.x509.Name",
        ));
    };
    let inner = with_instance!(strand, cast, |inst| Arc::clone(&inst.annex().inner));
    Ok(Some(inner))
}

fn parse_opt_sans<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, Global<'v>>,
    val: Option<&Value<'v>>,
) -> Result<'v, 's, ParsedSans> {
    let Some(val) = val else {
        return Ok(ParsedSans::default());
    };
    let Some(cast) = global.types.x509_sans.cast(val) else {
        return Err(Error::type_error(
            strand,
            "sans: expected crypto.x509.SubjectAltNames",
        ));
    };
    Ok(with_instance!(strand, cast, |inst| {
        (*inst.annex().inner).clone()
    }))
}

fn parse_opt_key_usage<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, Global<'v>>,
    val: Option<&Value<'v>>,
) -> Result<'v, 's, Option<KeyUsage>> {
    let Some(val) = val else {
        return Ok(None);
    };
    let Some(bits) = global.types.x509_key_usage.cast_flags(val) else {
        return Err(Error::type_error(
            strand,
            "key_usage: expected crypto.x509.KeyUsage",
        ));
    };
    Ok(Some(bits))
}

fn parse_opt_serial<'v, 's>(
    strand: &mut Strand<'v, 's>,
    val: Option<&Value<'v>>,
) -> Result<'v, 's, Option<Vec<u8>>> {
    let Some(val) = val else {
        return Ok(None);
    };
    match val.view(strand.vm()) {
        View::Bin(bin) => Ok(Some(bin.to_vec())),
        _ => Err(Error::type_error(strand, "serial: expected Bin")),
    }
}

fn parse_validity_window<'v, 's>(
    strand: &mut Strand<'v, 's>,
    not_before: Option<&Value<'v>>,
    not_after: Option<&Value<'v>>,
    validity: Option<&Value<'v>>,
) -> Result<'v, 's, (i128, i128)> {
    if not_after.is_some() && validity.is_some() {
        return Err(Error::value(
            strand,
            "cannot specify both not_after and validity",
        ));
    }
    let nb_secs = match not_before {
        Some(v) => {
            dolang_ext_core::time::datetime_to_unix_nanos(strand, v)?.div_euclid(NANOS_PER_SEC_I128)
        }
        None => current_unix_secs(strand)?,
    };
    let na_secs = if let Some(v) = not_after {
        dolang_ext_core::time::datetime_to_unix_nanos(strand, v)?.div_euclid(NANOS_PER_SEC_I128)
    } else if let Some(v) = validity {
        let dur = dolang_ext_core::time::coerce_duration(strand, v, "validity")?;
        nb_secs
            .checked_add(i128::from(dur.as_secs()))
            .ok_or_else(|| Error::overflow(strand))?
    } else {
        nb_secs
            .checked_add(DEFAULT_VALIDITY_SECS)
            .ok_or_else(|| Error::overflow(strand))?
    };
    if na_secs <= nb_secs {
        return Err(Error::value(
            strand,
            "not_after must be strictly after not_before",
        ));
    }
    Ok((nb_secs, na_secs))
}

async fn extract_public_key_value<'v, 'a, 's>(
    global: State<'v, Global<'v>>,
    strand: &'a mut Strand<'v, 's>,
    spki_oid: ObjectIdentifier,
    spki_ec_curve_oid: Option<ObjectIdentifier>,
    spki_der: &[u8],
    public_key_algorithm: &str,
    out: Slot<'v, 'a>,
) -> Result<'v, 's, ()> {
    if spki_oid == OID_ED25519 {
        ed25519::create_public_key_from_spki(global, strand, spki_der, out).await
    } else if spki_oid == OID_EC_PUBLIC_KEY && spki_ec_curve_oid == Some(OID_PRIME256V1) {
        p256::create_public_key_from_spki(global, strand, spki_der, out).await
    } else if spki_oid == OID_RSA_ENCRYPTION {
        rsa::create_public_key_from_spki(global, strand, spki_der, out).await
    } else {
        Err(Error::unsupported(
            strand,
            format!("unsupported public key algorithm: {public_key_algorithm}"),
        ))
    }
}

// ---------------------------------------------------------------------------
// Name (`crypto.x509.Name`)
// ---------------------------------------------------------------------------

pub(crate) struct Name;

pub(crate) struct NameAnnex<'v> {
    global: State<'v, Global<'v>>,
    inner: Arc<ParsedName>,
}

struct NameAttrs;

impl<'v> DictLike<'v> for NameAttrs {
    type Object = Name;
    const MODULE: &'v str = "crypto.x509";
    const NAME: &'v str = "NameAttributes";

    fn len(&self, this: Instance<'v, '_, Name>, _strand: &mut Strand<'v, '_>) -> usize {
        this.annex().inner.attrs.len()
    }

    fn get<'a, 's>(
        &self,
        this: Instance<'v, '_, Name>,
        strand: &'a mut Strand<'v, 's>,
        key: &Value<'v>,
        instance: i64,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, bool> {
        let Some(key) = key.as_str(strand) else {
            return Ok(false);
        };
        let found = strand.access(|x| {
            let key_str = key.as_str(x);
            let attrs = &this.annex().inner.attrs;
            let mut matches = attrs
                .iter()
                .filter(|(k, _)| k == key_str)
                .map(|(_, v)| v.clone());
            if instance >= 0 {
                matches.nth(instance as usize)
            } else {
                let matches: Vec<_> = matches.collect();
                let idx = matches
                    .len()
                    .checked_sub(instance.unsigned_abs() as usize)?;
                matches.into_iter().nth(idx)
            }
        });
        if let Some(val) = found {
            strand.store(out, val.as_str());
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn flatten<'s>(
        &self,
        this: Instance<'v, '_, Name>,
        strand: &mut Strand<'v, 's>,
        sink: &mut DictViewSink<'v, '_>,
    ) -> Result<'v, 's, ()> {
        for (k, v) in &this.annex().inner.attrs {
            sink.push(strand, k.as_str(), v.as_str());
        }
        Ok(())
    }
}

fn store_opt_str<'v>(strand: &mut Strand<'v, '_>, val: Option<&str>, out: Slot<'v, '_>) {
    match val {
        Some(s) => strand.store(out, s),
        None => strand.store(out, Nil),
    }
}

impl<'v> Object<'v> for Name {
    const NAME: &'v str = "Name";
    const MODULE: &'v str = "crypto.x509";
    type Annex = NameAnnex<'v>;
    type Type = ();
    type TypeAnnex = ();

    async fn new<'a, 's>(
        _this: Type<'v, Self>,
        strand: &'a mut Strand<'v, 's>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let global = strand.state::<CryptoTag>();
        let cn_sym = global.syms.common_name;
        let o_sym = global.syms.organization;
        let ou_sym = global.syms.organizational_unit;
        let c_sym = global.syms.country;
        let l_sym = global.syms.locality;
        let st_sym = global.syms.state;
        unpack!(
            strand,
            args =>
                ?attributes,
                ?cn_sym: common_name,
                ?o_sym: organization,
                ?ou_sym: organizational_unit,
                ?c_sym: country,
                ?l_sym: locality,
                ?st_sym: state
        );
        let has_kwargs = common_name.is_some()
            || organization.is_some()
            || organizational_unit.is_some()
            || country.is_some()
            || locality.is_some()
            || state.is_some();
        if attributes.is_some() && has_kwargs {
            return Err(Error::type_error(
                strand,
                "Name() accepts either a positional attribute map or keyword fields, not both",
            ));
        }

        let mut pairs = Vec::new();
        if let Some(map_val) = attributes {
            with_slots!(strand, |mut iter, mut item, mut key, mut val| {
                map_val.iter(strand, &mut iter).await?;
                while iter.next(strand, &mut item).await? {
                    item.index(strand, 0, &mut key)?;
                    item.index(strand, 1, &mut val)?;
                    let k = match key.view(strand.vm()) {
                        View::Str(s) => strand.access(|x| s.as_str(x).to_owned()),
                        View::Sym(s) => strand.access(|x| s.as_str(x).to_owned()),
                        _ => {
                            return Err(Error::type_error(
                                strand,
                                "Name attributes keys must be Str or Sym",
                            ));
                        }
                    };
                    let Some(v) = val.as_str(strand) else {
                        return Err(Error::type_error(
                            strand,
                            "Name attributes values must be Str",
                        ));
                    };
                    pairs.push((k, strand.access(|x| v.as_str(x).to_owned())));
                }
            });
        } else {
            // Standard X.509 order from broadest to most specific: C, ST, L, O, OU, CN.
            if let Some(v) = parse_opt_str_arg(strand, country.as_deref(), "country")? {
                pairs.push(("C".into(), v));
            }
            if let Some(v) = parse_opt_str_arg(strand, state.as_deref(), "state")? {
                pairs.push(("ST".into(), v));
            }
            if let Some(v) = parse_opt_str_arg(strand, locality.as_deref(), "locality")? {
                pairs.push(("L".into(), v));
            }
            if let Some(v) = parse_opt_str_arg(strand, organization.as_deref(), "organization")? {
                pairs.push(("O".into(), v));
            }
            if let Some(v) = parse_opt_str_arg(
                strand,
                organizational_unit.as_deref(),
                "organizational_unit",
            )? {
                pairs.push(("OU".into(), v));
            }
            if let Some(v) = parse_opt_str_arg(strand, common_name.as_deref(), "common_name")? {
                pairs.push(("CN".into(), v));
            }
        }

        let (_, parsed) = build_name(strand, &pairs)?;
        global.types.x509_name.create_with_annex(
            strand,
            Name,
            NameAnnex {
                global,
                inner: Arc::new(parsed),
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
        fmt!(strand, w, "{}", this.annex().inner.rfc4514)
    }

    fn debug<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        fmt!(
            strand,
            w,
            "<crypto.x509.Name {:?}>",
            this.annex().inner.rfc4514
        )
    }

    fn eq<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
    ) -> Result<'v, 's, bool> {
        let global = this.annex().global;
        let Some(cast) = global.types.x509_name.cast(other) else {
            return Err(Error::unsupported(strand, "`==`"));
        };
        with_instance!(strand, cast, |other_inst| {
            Ok(this.annex().inner == other_inst.annex().inner)
        })
    }

    fn hash<'a, 's>(
        this: Instance<'v, 'a, Self>,
        _strand: &'a mut Strand<'v, 's>,
        state: &mut impl Hasher,
    ) -> Result<'v, 's, ()> {
        this.annex().inner.hash(state);
        Ok(())
    }

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .get("attributes", |this, strand, out| {
                strand.dict_view(this, NameAttrs, out);
                Ok(())
            })
            .get("common_name", |this, strand, out| {
                store_opt_str(strand, this.annex().inner.first("CN"), out);
                Ok(())
            })
            .get("organization", |this, strand, out| {
                store_opt_str(strand, this.annex().inner.first("O"), out);
                Ok(())
            })
            .get("organizational_unit", |this, strand, out| {
                store_opt_str(strand, this.annex().inner.first("OU"), out);
                Ok(())
            })
            .get("country", |this, strand, out| {
                store_opt_str(strand, this.annex().inner.first("C"), out);
                Ok(())
            })
            .get("locality", |this, strand, out| {
                store_opt_str(strand, this.annex().inner.first("L"), out);
                Ok(())
            })
            .get("state", |this, strand, out| {
                store_opt_str(strand, this.annex().inner.first("ST"), out);
                Ok(())
            })
    }
}

// ---------------------------------------------------------------------------
// SubjectAltNames (`crypto.x509.SubjectAltNames`)
// ---------------------------------------------------------------------------

pub(crate) struct SubjectAltNames;

pub(crate) struct SubjectAltNamesAnnex<'v> {
    global: State<'v, Global<'v>>,
    inner: Arc<ParsedSans>,
}

macro_rules! san_array_view {
    ($view:ident, $name:literal, $field:ident) => {
        struct $view;

        impl<'v> ArrayLike<'v> for $view {
            type Object = SubjectAltNames;
            const MODULE: &'v str = "crypto.x509";
            const NAME: &'v str = $name;

            fn len(
                &self,
                this: Instance<'v, '_, SubjectAltNames>,
                _strand: &mut Strand<'v, '_>,
            ) -> usize {
                this.annex().inner.$field.len()
            }

            fn get<'a, 's>(
                &self,
                this: Instance<'v, '_, SubjectAltNames>,
                strand: &'a mut Strand<'v, 's>,
                index: usize,
                out: Slot<'v, 'a>,
            ) -> Result<'v, 's, ()> {
                let s = &this.annex().inner.$field[index];
                strand.store(out, s.as_str());
                Ok(())
            }
        }
    };
}

san_array_view!(SanDnsView, "SanDnsNames", dns);
san_array_view!(SanIpView, "SanIpAddresses", ip);
san_array_view!(SanUriView, "SanUris", uri);
san_array_view!(SanEmailView, "SanEmails", email);

impl<'v> Object<'v> for SubjectAltNames {
    const NAME: &'v str = "SubjectAltNames";
    const MODULE: &'v str = "crypto.x509";
    type Annex = SubjectAltNamesAnnex<'v>;
    type Type = ();
    type TypeAnnex = ();

    async fn new<'a, 's>(
        _this: Type<'v, Self>,
        strand: &'a mut Strand<'v, 's>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let global = strand.state::<CryptoTag>();
        let dns_sym = global.syms.dns;
        let ip_sym = global.syms.ip;
        let uri_sym = global.syms.uri;
        let email_sym = global.syms.email;
        unpack!(
            strand,
            args =>
                ?dns_sym: dns,
                ?ip_sym: ip,
                ?uri_sym: uri,
                ?email_sym: email
        );
        let dns = match dns {
            Some(v) => collect_str_iterable(strand, &v, "dns").await?,
            None => Vec::new(),
        };
        let ip = match ip {
            Some(v) => collect_str_iterable(strand, &v, "ip").await?,
            None => Vec::new(),
        };
        let uri = match uri {
            Some(v) => collect_str_iterable(strand, &v, "uri").await?,
            None => Vec::new(),
        };
        let email = match email {
            Some(v) => collect_str_iterable(strand, &v, "email").await?,
            None => Vec::new(),
        };
        let validated = validate_sans(strand, dns, ip, uri, email)?;
        global.types.x509_sans.create_with_annex(
            strand,
            SubjectAltNames,
            SubjectAltNamesAnnex {
                global,
                inner: Arc::new(validated),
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
        let s = &this.annex().inner;
        fmt!(
            strand,
            w,
            "<crypto.x509.SubjectAltNames dns={} ip={} uri={} email={}>",
            s.dns.len(),
            s.ip.len(),
            s.uri.len(),
            s.email.len()
        )
    }

    fn debug<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        Self::display(this, strand, w)
    }

    fn eq<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
    ) -> Result<'v, 's, bool> {
        let global = this.annex().global;
        let Some(cast) = global.types.x509_sans.cast(other) else {
            return Err(Error::unsupported(strand, "`==`"));
        };
        with_instance!(strand, cast, |other_inst| {
            Ok(this.annex().inner == other_inst.annex().inner)
        })
    }

    fn hash<'a, 's>(
        this: Instance<'v, 'a, Self>,
        _strand: &'a mut Strand<'v, 's>,
        state: &mut impl Hasher,
    ) -> Result<'v, 's, ()> {
        this.annex().inner.hash(state);
        Ok(())
    }

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .get("dns", |this, strand, out| {
                strand.array_view(this, SanDnsView, out);
                Ok(())
            })
            .get("ip", |this, strand, out| {
                strand.array_view(this, SanIpView, out);
                Ok(())
            })
            .get("uri", |this, strand, out| {
                strand.array_view(this, SanUriView, out);
                Ok(())
            })
            .get("email", |this, strand, out| {
                strand.array_view(this, SanEmailView, out);
                Ok(())
            })
    }
}

// ---------------------------------------------------------------------------
// Certificate (`crypto.x509.Certificate`)
// ---------------------------------------------------------------------------

pub(crate) struct Certificate;

pub(crate) struct CertificateAnnex<'v> {
    global: State<'v, Global<'v>>,
    der: Vec<u8>,
    tbs_der: Vec<u8>,
    sig_alg_oid: ObjectIdentifier,
    signature_bytes: Vec<u8>,
    version: i64,
    serial: Vec<u8>,
    not_before_nanos: i128,
    not_after_nanos: i128,
    subject: Arc<ParsedName>,
    issuer: Arc<ParsedName>,
    is_ca: bool,
    path_len: Option<i64>,
    sans: Arc<ParsedSans>,
    key_usage: KeyUsage,
    has_key_usage: bool,
    extended_key_usage: Vec<ExtendedKeyUsageEntry>,
    subject_key_id: Option<Vec<u8>>,
    authority_key_id: Option<Vec<u8>>,
    signature_algorithm: String,
    public_key_algorithm: String,
    spki_der: Vec<u8>,
    spki_oid: ObjectIdentifier,
    spki_ec_curve_oid: Option<ObjectIdentifier>,
}

struct ExtendedKeyUsageView;

impl<'v> ArrayLike<'v> for ExtendedKeyUsageView {
    type Object = Certificate;
    const MODULE: &'v str = "crypto.x509";
    const NAME: &'v str = "ExtendedKeyUsages";

    fn len(&self, this: Instance<'v, '_, Certificate>, _strand: &mut Strand<'v, '_>) -> usize {
        this.annex().extended_key_usage.len()
    }

    fn get<'a, 's>(
        &self,
        this: Instance<'v, '_, Certificate>,
        strand: &'a mut Strand<'v, 's>,
        index: usize,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let annex = this.annex();
        annex.extended_key_usage[index].store(strand, annex.global, out);
        Ok(())
    }
}

fn parse_cert_format<'v, 's>(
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
        View::Sym(_) => Err(Error::value(strand, "format: expected :DER: or :PEM:")),
        _ => Err(Error::type_error(strand, "format: expected Sym")),
    }
}

fn parse_certificate_der<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, Global<'v>>,
    der_bytes: Vec<u8>,
) -> Result<'v, 's, CertificateAnnex<'v>> {
    if der_bytes.len() > MAX_X509_DER_BYTES {
        return Err(Error::data(
            strand,
            format!("X.509 certificate DER exceeds maximum size ({MAX_X509_DER_BYTES} bytes)"),
        ));
    }
    let cert = X509Cert::from_der(&der_bytes)
        .map_err(|e| Error::data(strand, format!("invalid X.509 certificate DER: {e}")))?;
    let tbs = &cert.tbs_certificate;
    if cert.signature_algorithm != tbs.signature {
        return Err(Error::data(
            strand,
            "X.509 certificate outer signatureAlgorithm does not match tbsCertificate.signature",
        ));
    }
    validate_sig_alg_params(strand, &cert.signature_algorithm)?;
    let tbs_der = tbs
        .to_der()
        .map_err(|e| Error::data(strand, format!("failed to encode TBSCertificate DER: {e}")))?;
    let version = match tbs.version {
        Version::V1 => 1,
        Version::V2 => 2,
        Version::V3 => 3,
    };
    let serial = tbs.serial_number.as_bytes().to_vec();
    let not_before_nanos = x509_time_to_unix_nanos(&tbs.validity.not_before);
    let not_after_nanos = x509_time_to_unix_nanos(&tbs.validity.not_after);
    let subject = Arc::new(ParsedName::from_x509(&tbs.subject));
    let issuer = Arc::new(ParsedName::from_x509(&tbs.issuer));

    let exts = match &tbs.extensions {
        Some(list) => parse_extensions(strand, list)?,
        None => ParsedExtensions::default(),
    };

    let spki = &tbs.subject_public_key_info;
    let spki_der = spki
        .to_der()
        .map_err(|e| Error::data(strand, format!("failed to encode SPKI DER: {e}")))?;
    let spki_oid = spki.algorithm.oid;
    let spki_ec_curve_oid = if spki_oid == OID_EC_PUBLIC_KEY {
        spki.algorithm
            .parameters
            .as_ref()
            .and_then(|p| p.decode_as::<ObjectIdentifier>().ok())
    } else {
        None
    };

    let sig_alg_oid = cert.signature_algorithm.oid;
    let signature_algorithm = sig_alg_oid.to_string();
    let public_key_algorithm = spki_oid.to_string();
    let signature_bytes = cert
        .signature
        .as_bytes()
        .ok_or_else(|| {
            Error::data(
                strand,
                "invalid X.509 certificate signature BIT STRING (non-zero unused bits)",
            )
        })?
        .to_vec();

    Ok(CertificateAnnex {
        global,
        der: der_bytes,
        tbs_der,
        sig_alg_oid,
        signature_bytes,
        version,
        serial,
        not_before_nanos,
        not_after_nanos,
        subject,
        issuer,
        is_ca: exts.is_ca,
        path_len: exts.path_len,
        sans: Arc::new(exts.sans),
        key_usage: exts.key_usage,
        has_key_usage: exts.has_key_usage,
        extended_key_usage: exts.extended_key_usage,
        subject_key_id: exts.subject_key_id,
        authority_key_id: exts.authority_key_id,
        signature_algorithm,
        public_key_algorithm,
        spki_der,
        spki_oid,
        spki_ec_curve_oid,
    })
}

fn default_key_usage(is_ca: bool, key_kind: SigningKeyKind) -> KeyUsage {
    if is_ca {
        KeyUsage::KEY_CERT_SIGN | KeyUsage::CRL_SIGN
    } else {
        key_kind.default_leaf_key_usage()
    }
}

fn spki_signing_kind(
    spki_oid: ObjectIdentifier,
    ec_curve: Option<ObjectIdentifier>,
) -> Option<SigningKeyKind> {
    if spki_oid == OID_RSA_ENCRYPTION {
        Some(SigningKeyKind::Rsa)
    } else if spki_oid == OID_EC_PUBLIC_KEY && ec_curve == Some(OID_PRIME256V1) {
        Some(SigningKeyKind::P256)
    } else if spki_oid == OID_ED25519 {
        Some(SigningKeyKind::Ed25519)
    } else {
        None
    }
}

impl<'v> Object<'v> for Certificate {
    const NAME: &'v str = "Certificate";
    const MODULE: &'v str = "crypto.x509";
    type Annex = CertificateAnnex<'v>;
    type Type = ();
    type TypeAnnex = ();

    async fn new<'a, 's>(
        _this: Type<'v, Self>,
        strand: &'a mut Strand<'v, 's>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let global = strand.state::<CryptoTag>();
        let format_sym = global.syms.format;
        unpack!(strand, args => data, ?format_sym: format);
        let format = parse_cert_format(strand, global, format.as_deref())?;
        let bytes = key_input_bytes(strand, &data, format)?;
        let der = match format {
            KeyFormat::Der => bytes.to_vec(),
            KeyFormat::Pem => {
                let text = bytes_as_utf8(strand, &bytes)?;
                decode_pem(text, PEM_LABEL_CERTIFICATE)
                    .map_err(|e| e.into_error(strand))?
                    .to_vec()
            }
            KeyFormat::Raw | KeyFormat::Openssh => unreachable!(),
        };
        let annex = parse_certificate_der(strand, global, der)?;
        global
            .types
            .x509_certificate
            .create_with_annex(strand, Certificate, annex, out);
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
            "<crypto.x509.Certificate subject={:?}>",
            this.annex().subject.rfc4514
        )
    }

    fn debug<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        Self::display(this, strand, w)
    }

    fn eq<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
    ) -> Result<'v, 's, bool> {
        let global = this.annex().global;
        let Some(cast) = global.types.x509_certificate.cast(other) else {
            return Err(Error::unsupported(strand, "`==`"));
        };
        with_instance!(strand, cast, |other_inst| {
            Ok(this.annex().der == other_inst.annex().der)
        })
    }

    fn hash<'a, 's>(
        this: Instance<'v, 'a, Self>,
        _strand: &'a mut Strand<'v, 's>,
        state: &mut impl Hasher,
    ) -> Result<'v, 's, ()> {
        this.annex().der.hash(state);
        Ok(())
    }

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .type_method("parse_pem_bundle", async move |_ty, strand, args, out| {
                let global = strand.state::<CryptoTag>();
                unpack!(strand, args => data);
                let bytes = key_input_bytes(strand, &data, KeyFormat::Pem)?;
                let text = bytes_as_utf8(strand, &bytes)?;
                let ders = decode_pem_bundle(text, PEM_LABEL_CERTIFICATE)
                    .map_err(|e| e.into_error(strand))?;
                if ders.len() > MAX_PEM_BUNDLE_CERTS {
                    return Err(Error::data(
                        strand,
                        format!(
                            "PEM bundle contains too many certificates (maximum {MAX_PEM_BUNDLE_CERTS})"
                        ),
                    ));
                }
                let mut annexes = Vec::with_capacity(ders.len());
                for der in ders {
                    annexes.push(parse_certificate_der(strand, global, der)?);
                }
                with_slots!(strand, |mut arr_slot, mut item_slot| {
                    strand.new_array(&mut arr_slot);
                    let arr = arr_slot.as_array(strand).unwrap();
                    for annex in annexes {
                        global.types.x509_certificate.create_with_annex(
                            strand,
                            Certificate,
                            annex,
                            &mut item_slot,
                        );
                        arr.push(strand, &item_slot)?;
                    }
                    strand.store(out, arr_slot);
                });
                Ok(())
            })
            .type_method("self_signed", async move |_ty, strand, args, out| {
                let global = strand.state::<CryptoTag>();
                let syms = &global.syms;
                let subject_sym = syms.subject;
                let not_before_sym = syms.not_before;
                let not_after_sym = syms.not_after;
                let validity_sym = syms.validity;
                let serial_sym = syms.serial;
                let is_ca_sym = syms.is_ca;
                let path_len_sym = syms.path_len;
                let sans_sym = syms.sans;
                let key_usage_sym = syms.key_usage;
                let eku_sym = syms.extended_key_usage;
                unpack!(
                    strand,
                    args =>
                        key,
                        subject_sym: subject,
                        ?not_before_sym: not_before,
                        ?not_after_sym: not_after,
                        ?validity_sym: validity,
                        ?serial_sym: serial,
                        ?is_ca_sym: is_ca,
                        ?path_len_sym: path_len,
                        ?sans_sym: sans,
                        ?key_usage_sym: key_usage,
                        ?eku_sym: extended_key_usage
                );
                let (key_kind, spki_der) = classify_private_key(strand, global, &key)?;
                let subject =
                    parse_opt_name(strand, global, Some(&subject))?.expect("required subject");
                let (not_before_secs, not_after_secs) = parse_validity_window(
                    strand,
                    not_before.as_deref(),
                    not_after.as_deref(),
                    validity.as_deref(),
                )?;
                let serial = parse_opt_serial(strand, serial.as_deref())?;
                let is_ca = parse_opt_bool_arg(strand, is_ca.as_deref(), false, "is_ca")?;
                let path_len = parse_opt_path_len(strand, path_len.as_deref(), is_ca)?;
                let sans = parse_opt_sans(strand, global, sans.as_deref())?;
                let key_usage = match parse_opt_key_usage(strand, global, key_usage.as_deref())? {
                    Some(ku) => Some(ku),
                    None => Some(default_key_usage(is_ca, key_kind)),
                };
                let eku = match extended_key_usage {
                    Some(v) => parse_eku_iterable(strand, global, &v).await?,
                    None => Vec::new(),
                };

                let der = sign_certificate(
                    strand,
                    global,
                    &key,
                    key_kind,
                    CertBuildParams {
                        serial: serial.as_deref(),
                        not_before_secs,
                        not_after_secs,
                        issuer: &subject,
                        subject: &subject,
                        subject_spki_der: &spki_der,
                        is_ca,
                        path_len,
                        key_usage,
                        extended_key_usage: &eku,
                        sans: &sans,
                        aki: None,
                    },
                )
                .await?;
                let annex = parse_certificate_der(strand, global, der)?;
                global
                    .types
                    .x509_certificate
                    .create_with_annex(strand, Certificate, annex, out);
                Ok(())
            })
            .method("sign", async move |this, strand, args, out| {
                let global = this.annex().global;
                let syms = &global.syms;
                let subject_sym = syms.subject;
                let not_before_sym = syms.not_before;
                let not_after_sym = syms.not_after;
                let validity_sym = syms.validity;
                let serial_sym = syms.serial;
                let is_ca_sym = syms.is_ca;
                let path_len_sym = syms.path_len;
                let sans_sym = syms.sans;
                let key_usage_sym = syms.key_usage;
                let eku_sym = syms.extended_key_usage;
                unpack!(
                    strand,
                    args =>
                        ca_key,
                        target,
                        ?subject_sym: subject_arg,
                        ?not_before_sym: not_before,
                        ?not_after_sym: not_after,
                        ?validity_sym: validity,
                        ?serial_sym: serial,
                        ?is_ca_sym: is_ca,
                        ?path_len_sym: path_len,
                        ?sans_sym: sans,
                        ?key_usage_sym: key_usage,
                        ?eku_sym: extended_key_usage
                );

                // Validate CA constraints on issuer certificate and key.
                let ca_annex = this.annex();
                if !ca_annex.is_ca {
                    return Err(Error::value(
                        strand,
                        "issuer certificate is not a CA (is_ca is false)",
                    ));
                }
                if ca_annex.has_key_usage && !ca_annex.key_usage.contains(KeyUsage::KEY_CERT_SIGN) {
                    return Err(Error::value(
                        strand,
                        "issuer certificate key usage does not permit KEY_CERT_SIGN",
                    ));
                }
                let (ca_key_kind, ca_key_spki) = classify_private_key(strand, global, &ca_key)?;
                if ca_key_spki != ca_annex.spki_der {
                    return Err(Error::value(
                        strand,
                        "issuer private key does not match issuer certificate public key",
                    ));
                }
                let issuer_name = Arc::clone(&ca_annex.subject);
                let ca_path_len = ca_annex.path_len;
                let ca_ski = match &ca_annex.subject_key_id {
                    Some(ski) => ski.clone(),
                    None => compute_ski_from_spki(strand, &ca_annex.spki_der).await?,
                };

                // Resolve target: either a Csr or a PublicKey.
                let explicit_subject = parse_opt_name(strand, global, subject_arg.as_deref())?;
                let (subject, subject_spki_der, subject_key_kind) =
                    if let Some(csr_cast) = global.types.x509_csr.cast(&target) {
                        let (
                            csr_info_der,
                            csr_sig_alg,
                            csr_sig,
                            csr_spki,
                            csr_spki_oid,
                            csr_ec,
                            csr_subj,
                        ) = with_instance!(strand, csr_cast, |inst| {
                            let a = inst.annex();
                            (
                                a.info_der.clone(),
                                a.sig_alg_oid,
                                a.signature_bytes.clone(),
                                a.spki_der.clone(),
                                a.spki_oid,
                                a.spki_ec_curve_oid,
                                Arc::clone(&a.subject),
                            )
                        });
                        let valid = verify_signature_over_tbs(
                            strand,
                            csr_sig_alg,
                            &csr_spki,
                            &csr_info_der,
                            &csr_sig,
                        )
                        .await?;
                        if !valid {
                            return Err(Error::data(strand, "CSR signature verification failed"));
                        }
                        let subj = explicit_subject.unwrap_or(csr_subj);
                        let kind = spki_signing_kind(csr_spki_oid, csr_ec).ok_or_else(|| {
                            Error::unsupported(
                                strand,
                                format!("unsupported CSR public key algorithm: {csr_spki_oid}"),
                            )
                        })?;
                        (subj, csr_spki, kind)
                    } else if let Some((pub_kind, pub_spki)) =
                        extract_public_key_spki(strand, global, &target)?
                    {
                        let Some(subj) = explicit_subject else {
                            return Err(Error::type_error(
                                strand,
                                "subject: required when signing a PublicKey",
                            ));
                        };
                        (subj, pub_spki, pub_kind)
                    } else {
                        return Err(Error::type_error(
                            strand,
                            "expected crypto.x509.Csr or crypto.x509.PublicKey",
                        ));
                    };

                let (not_before_secs, not_after_secs) = parse_validity_window(
                    strand,
                    not_before.as_deref(),
                    not_after.as_deref(),
                    validity.as_deref(),
                )?;
                let serial = parse_opt_serial(strand, serial.as_deref())?;
                let is_ca = parse_opt_bool_arg(strand, is_ca.as_deref(), false, "is_ca")?;
                let mut child_path_len = parse_opt_path_len(strand, path_len.as_deref(), is_ca)?;

                // Enforce issuer path_len constraint when issuing a subordinate CA.
                if is_ca && let Some(issuer_pl) = ca_path_len {
                    if issuer_pl <= 0 {
                        return Err(Error::value(
                            strand,
                            "issuer path_len constraint (0) does not allow issuing CA certificates",
                        ));
                    }
                    let max_child = u8::try_from(issuer_pl - 1).unwrap_or(u8::MAX);
                    match child_path_len {
                        Some(m) if m > max_child => {
                            return Err(Error::value(
                                strand,
                                format!(
                                    "path_len ({m}) exceeds maximum allowed by issuer ({max_child})"
                                ),
                            ));
                        }
                        None => child_path_len = Some(max_child),
                        Some(_) => {}
                    }
                }

                let sans = parse_opt_sans(strand, global, sans.as_deref())?;
                let key_usage = match parse_opt_key_usage(strand, global, key_usage.as_deref())? {
                    Some(ku) => Some(ku),
                    None => Some(default_key_usage(is_ca, subject_key_kind)),
                };
                let eku = match extended_key_usage {
                    Some(v) => parse_eku_iterable(strand, global, &v).await?,
                    None => Vec::new(),
                };

                let der = sign_certificate(
                    strand,
                    global,
                    &ca_key,
                    ca_key_kind,
                    CertBuildParams {
                        serial: serial.as_deref(),
                        not_before_secs,
                        not_after_secs,
                        issuer: &issuer_name,
                        subject: &subject,
                        subject_spki_der: &subject_spki_der,
                        is_ca,
                        path_len: child_path_len,
                        key_usage,
                        extended_key_usage: &eku,
                        sans: &sans,
                        aki: Some(ca_ski),
                    },
                )
                .await?;
                let annex = parse_certificate_der(strand, global, der)?;
                global
                    .types
                    .x509_certificate
                    .create_with_annex(strand, Certificate, annex, out);
                Ok(())
            })
            .method("verify_signature", async move |this, strand, args, out| {
                let global = this.annex().global;
                unpack!(strand, args => issuer);
                let issuer_spki = if let Some(cert_cast) =
                    global.types.x509_certificate.cast(&issuer)
                {
                    with_instance!(strand, cert_cast, |inst| inst.annex().spki_der.clone())
                } else if let Some((_, spki)) = extract_public_key_spki(strand, global, &issuer)? {
                    spki
                } else {
                    return Err(Error::type_error(
                        strand,
                        "expected crypto.x509.PublicKey or crypto.x509.Certificate",
                    ));
                };
                let annex = this.annex();
                let sig_alg_oid = annex.sig_alg_oid;
                let tbs_der = annex.tbs_der.clone();
                let sig_bytes = annex.signature_bytes.clone();
                let valid = verify_signature_over_tbs(
                    strand,
                    sig_alg_oid,
                    &issuer_spki,
                    &tbs_der,
                    &sig_bytes,
                )
                .await?;
                strand.store(out, valid);
                Ok(())
            })
            .get("version", |this, strand, out| {
                strand.store(out, this.annex().version);
                Ok(())
            })
            .get("serial", |this, strand, out| {
                strand.store(out, this.annex().serial.as_slice());
                Ok(())
            })
            .get("not_before", |this, strand, out| {
                dolang_ext_core::time::create_datetime(strand, this.annex().not_before_nanos, out)
            })
            .get("not_after", |this, strand, out| {
                dolang_ext_core::time::create_datetime(strand, this.annex().not_after_nanos, out)
            })
            .get("subject", |this, strand, out| {
                let annex = this.annex();
                annex.global.types.x509_name.create_with_annex(
                    strand,
                    Name,
                    NameAnnex {
                        global: annex.global,
                        inner: Arc::clone(&annex.subject),
                    },
                    out,
                );
                Ok(())
            })
            .get("issuer", |this, strand, out| {
                let annex = this.annex();
                annex.global.types.x509_name.create_with_annex(
                    strand,
                    Name,
                    NameAnnex {
                        global: annex.global,
                        inner: Arc::clone(&annex.issuer),
                    },
                    out,
                );
                Ok(())
            })
            .get("is_ca", |this, strand, out| {
                strand.store(out, this.annex().is_ca);
                Ok(())
            })
            .get("path_len", |this, strand, out| {
                match this.annex().path_len {
                    Some(n) => strand.store(out, n),
                    None => strand.store(out, Nil),
                }
                Ok(())
            })
            .get("sans", |this, strand, out| {
                let annex = this.annex();
                annex.global.types.x509_sans.create_with_annex(
                    strand,
                    SubjectAltNames,
                    SubjectAltNamesAnnex {
                        global: annex.global,
                        inner: Arc::clone(&annex.sans),
                    },
                    out,
                );
                Ok(())
            })
            .get("key_usage", |this, strand, out| {
                let annex = this.annex();
                annex
                    .global
                    .types
                    .x509_key_usage
                    .create_flags(strand, annex.key_usage, out);
                Ok(())
            })
            .get("extended_key_usage", |this, strand, out| {
                strand.array_view(this, ExtendedKeyUsageView, out);
                Ok(())
            })
            .get("subject_key_id", |this, strand, out| {
                match &this.annex().subject_key_id {
                    Some(bytes) => strand.store(out, bytes.as_slice()),
                    None => strand.store(out, Nil),
                }
                Ok(())
            })
            .get("authority_key_id", |this, strand, out| {
                match &this.annex().authority_key_id {
                    Some(bytes) => strand.store(out, bytes.as_slice()),
                    None => strand.store(out, Nil),
                }
                Ok(())
            })
            .get("signature_algorithm", |this, strand, out| {
                strand.store(out, this.annex().signature_algorithm.as_str());
                Ok(())
            })
            .get("public_key_algorithm", |this, strand, out| {
                strand.store(out, this.annex().public_key_algorithm.as_str());
                Ok(())
            })
            .get("is_self_issued", |this, strand, out| {
                let annex = this.annex();
                strand.store(out, annex.subject == annex.issuer);
                Ok(())
            })
            .method("export", async move |this, strand, args, out| {
                let global = this.annex().global;
                let format_sym = global.syms.format;
                unpack!(strand, args => ?format_sym: format);
                let format = parse_cert_format(strand, global, format.as_deref())?;
                match format {
                    KeyFormat::Der => strand.store(out, this.annex().der.as_slice()),
                    KeyFormat::Pem => {
                        let pem = encode_pem(PEM_LABEL_CERTIFICATE, &this.annex().der, 64);
                        strand.store(out, pem.as_str());
                    }
                    KeyFormat::Raw | KeyFormat::Openssh => unreachable!(),
                }
                Ok(())
            })
            .method("fingerprint", async move |this, strand, args, out| {
                let global = this.annex().global;
                let hash_sym = global.syms.hash;
                unpack!(strand, args => ?hash_sym: hash);
                let alg = parse_hash(strand, global, hash.as_deref())?;
                let digest = backend_hash(strand, alg, &this.annex().der).await?;
                strand.store(out, digest.as_slice());
                Ok(())
            })
            .method("public_key", async move |this, strand, args, out| {
                unpack!(strand, args => );
                let annex = this.annex();
                extract_public_key_value(
                    annex.global,
                    strand,
                    annex.spki_oid,
                    annex.spki_ec_curve_oid,
                    &annex.spki_der,
                    &annex.public_key_algorithm,
                    out,
                )
                .await
            })
            .get("spki_der", |this, strand, out| {
                strand.store(out, this.annex().spki_der.as_slice());
                Ok(())
            })
    }
}

// ---------------------------------------------------------------------------
// Csr (`crypto.x509.Csr`)
// ---------------------------------------------------------------------------

pub(crate) struct Csr;

pub(crate) struct CsrAnnex<'v> {
    global: State<'v, Global<'v>>,
    der: Vec<u8>,
    info_der: Vec<u8>,
    sig_alg_oid: ObjectIdentifier,
    signature_bytes: Vec<u8>,
    subject: Arc<ParsedName>,
    is_ca: bool,
    path_len: Option<i64>,
    sans: Arc<ParsedSans>,
    key_usage: KeyUsage,
    extended_key_usage: Vec<ExtendedKeyUsageEntry>,
    signature_algorithm: String,
    public_key_algorithm: String,
    spki_der: Vec<u8>,
    spki_oid: ObjectIdentifier,
    spki_ec_curve_oid: Option<ObjectIdentifier>,
}

struct CsrExtendedKeyUsageView;

impl<'v> ArrayLike<'v> for CsrExtendedKeyUsageView {
    type Object = Csr;
    const MODULE: &'v str = "crypto.x509";
    const NAME: &'v str = "CsrExtendedKeyUsages";

    fn len(&self, this: Instance<'v, '_, Csr>, _strand: &mut Strand<'v, '_>) -> usize {
        this.annex().extended_key_usage.len()
    }

    fn get<'a, 's>(
        &self,
        this: Instance<'v, '_, Csr>,
        strand: &'a mut Strand<'v, 's>,
        index: usize,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let annex = this.annex();
        annex.extended_key_usage[index].store(strand, annex.global, out);
        Ok(())
    }
}

fn parse_csr_der<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, Global<'v>>,
    der_bytes: Vec<u8>,
) -> Result<'v, 's, CsrAnnex<'v>> {
    if der_bytes.len() > MAX_X509_DER_BYTES {
        return Err(Error::data(
            strand,
            format!("PKCS#10 CSR DER exceeds maximum size ({MAX_X509_DER_BYTES} bytes)"),
        ));
    }
    let csr = CertReq::from_der(&der_bytes)
        .map_err(|e| Error::data(strand, format!("invalid PKCS#10 CSR DER: {e}")))?;
    validate_sig_alg_params(strand, &csr.algorithm)?;
    let info = &csr.info;
    let info_der = info
        .to_der()
        .map_err(|e| Error::data(strand, format!("failed to encode CertReqInfo DER: {e}")))?;
    let subject = Arc::new(ParsedName::from_x509(&info.subject));

    let mut requested_exts: Vec<Extension> = Vec::new();
    let mut seen_ext_req = false;
    for attr in info.attributes.iter() {
        if attr.oid == OID_PKCS9_EXTENSION_REQUEST {
            if seen_ext_req || attr.values.len() > 1 {
                return Err(Error::data(
                    strand,
                    "duplicate CSR extensionRequest attribute",
                ));
            }
            seen_ext_req = true;
            for val in attr.values.iter() {
                let val_der = val.to_der().map_err(|e| {
                    Error::data(
                        strand,
                        format!("invalid CSR extensionRequest attribute: {e}"),
                    )
                })?;
                let exts = Extensions::from_der(&val_der).map_err(|e| {
                    Error::data(
                        strand,
                        format!("invalid CSR extensionRequest extensions: {e}"),
                    )
                })?;
                requested_exts.extend(exts);
            }
        }
    }
    let exts = parse_extensions(strand, &requested_exts)?;

    let spki = &info.public_key;
    let spki_der = spki
        .to_der()
        .map_err(|e| Error::data(strand, format!("failed to encode SPKI DER: {e}")))?;
    let spki_oid = spki.algorithm.oid;
    let spki_ec_curve_oid = if spki_oid == OID_EC_PUBLIC_KEY {
        spki.algorithm
            .parameters
            .as_ref()
            .and_then(|p| p.decode_as::<ObjectIdentifier>().ok())
    } else {
        None
    };

    let sig_alg_oid = csr.algorithm.oid;
    let signature_algorithm = sig_alg_oid.to_string();
    let public_key_algorithm = spki_oid.to_string();
    let signature_bytes = csr
        .signature
        .as_bytes()
        .ok_or_else(|| {
            Error::data(
                strand,
                "invalid PKCS#10 CSR signature BIT STRING (non-zero unused bits)",
            )
        })?
        .to_vec();

    Ok(CsrAnnex {
        global,
        der: der_bytes,
        info_der,
        sig_alg_oid,
        signature_bytes,
        subject,
        is_ca: exts.is_ca,
        path_len: exts.path_len,
        sans: Arc::new(exts.sans),
        key_usage: exts.key_usage,
        extended_key_usage: exts.extended_key_usage,
        signature_algorithm,
        public_key_algorithm,
        spki_der,
        spki_oid,
        spki_ec_curve_oid,
    })
}

impl<'v> Object<'v> for Csr {
    const NAME: &'v str = "Csr";
    const MODULE: &'v str = "crypto.x509";
    type Annex = CsrAnnex<'v>;
    type Type = ();
    type TypeAnnex = ();

    async fn new<'a, 's>(
        _this: Type<'v, Self>,
        strand: &'a mut Strand<'v, 's>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let global = strand.state::<CryptoTag>();
        let format_sym = global.syms.format;
        unpack!(strand, args => data, ?format_sym: format);
        let format = parse_cert_format(strand, global, format.as_deref())?;
        let bytes = key_input_bytes(strand, &data, format)?;
        let der = match format {
            KeyFormat::Der => bytes.to_vec(),
            KeyFormat::Pem => {
                let text = bytes_as_utf8(strand, &bytes)?;
                let (_, der) = decode_pem_any(text, &[PEM_LABEL_CSR, PEM_LABEL_NEW_CSR], false)
                    .map_err(|e| e.into_error(strand))?;
                der.to_vec()
            }
            KeyFormat::Raw | KeyFormat::Openssh => unreachable!(),
        };
        let annex = parse_csr_der(strand, global, der)?;
        global
            .types
            .x509_csr
            .create_with_annex(strand, Csr, annex, out);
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
            "<crypto.x509.Csr subject={:?}>",
            this.annex().subject.rfc4514
        )
    }

    fn debug<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        Self::display(this, strand, w)
    }

    fn eq<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
    ) -> Result<'v, 's, bool> {
        let global = this.annex().global;
        let Some(cast) = global.types.x509_csr.cast(other) else {
            return Err(Error::unsupported(strand, "`==`"));
        };
        with_instance!(strand, cast, |other_inst| {
            Ok(this.annex().der == other_inst.annex().der)
        })
    }

    fn hash<'a, 's>(
        this: Instance<'v, 'a, Self>,
        _strand: &'a mut Strand<'v, 's>,
        state: &mut impl Hasher,
    ) -> Result<'v, 's, ()> {
        this.annex().der.hash(state);
        Ok(())
    }

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .type_method("create", async move |_ty, strand, args, out| {
                let global = strand.state::<CryptoTag>();
                let syms = &global.syms;
                let subject_sym = syms.subject;
                let is_ca_sym = syms.is_ca;
                let path_len_sym = syms.path_len;
                let sans_sym = syms.sans;
                let key_usage_sym = syms.key_usage;
                let eku_sym = syms.extended_key_usage;
                unpack!(
                    strand,
                    args =>
                        key,
                        subject_sym: subject,
                        ?is_ca_sym: is_ca,
                        ?path_len_sym: path_len,
                        ?sans_sym: sans,
                        ?key_usage_sym: key_usage,
                        ?eku_sym: extended_key_usage
                );
                let (key_kind, spki_der) = classify_private_key(strand, global, &key)?;
                let subject =
                    parse_opt_name(strand, global, Some(&subject))?.expect("required subject");
                let is_ca = parse_opt_bool_arg(strand, is_ca.as_deref(), false, "is_ca")?;
                let path_len = parse_opt_path_len(strand, path_len.as_deref(), is_ca)?;
                let sans = parse_opt_sans(strand, global, sans.as_deref())?;
                let key_usage = parse_opt_key_usage(strand, global, key_usage.as_deref())?;
                let eku = match extended_key_usage {
                    Some(v) => parse_eku_iterable(strand, global, &v).await?,
                    None => Vec::new(),
                };

                let der = sign_csr(
                    strand,
                    global,
                    &key,
                    key_kind,
                    &spki_der,
                    CsrBuildParams {
                        subject: &subject,
                        is_ca,
                        path_len,
                        key_usage,
                        extended_key_usage: &eku,
                        sans: &sans,
                    },
                )
                .await?;
                let annex = parse_csr_der(strand, global, der)?;
                global
                    .types
                    .x509_csr
                    .create_with_annex(strand, Csr, annex, out);
                Ok(())
            })
            .get("subject", |this, strand, out| {
                let annex = this.annex();
                annex.global.types.x509_name.create_with_annex(
                    strand,
                    Name,
                    NameAnnex {
                        global: annex.global,
                        inner: Arc::clone(&annex.subject),
                    },
                    out,
                );
                Ok(())
            })
            .get("is_ca", |this, strand, out| {
                strand.store(out, this.annex().is_ca);
                Ok(())
            })
            .get("path_len", |this, strand, out| {
                match this.annex().path_len {
                    Some(n) => strand.store(out, n),
                    None => strand.store(out, Nil),
                }
                Ok(())
            })
            .get("sans", |this, strand, out| {
                let annex = this.annex();
                annex.global.types.x509_sans.create_with_annex(
                    strand,
                    SubjectAltNames,
                    SubjectAltNamesAnnex {
                        global: annex.global,
                        inner: Arc::clone(&annex.sans),
                    },
                    out,
                );
                Ok(())
            })
            .get("key_usage", |this, strand, out| {
                let annex = this.annex();
                annex
                    .global
                    .types
                    .x509_key_usage
                    .create_flags(strand, annex.key_usage, out);
                Ok(())
            })
            .get("extended_key_usage", |this, strand, out| {
                strand.array_view(this, CsrExtendedKeyUsageView, out);
                Ok(())
            })
            .get("signature_algorithm", |this, strand, out| {
                strand.store(out, this.annex().signature_algorithm.as_str());
                Ok(())
            })
            .get("public_key_algorithm", |this, strand, out| {
                strand.store(out, this.annex().public_key_algorithm.as_str());
                Ok(())
            })
            .method("verify", async move |this, strand, args, out| {
                unpack!(strand, args => );
                let annex = this.annex();
                let sig_alg_oid = annex.sig_alg_oid;
                let spki_der = annex.spki_der.clone();
                let info_der = annex.info_der.clone();
                let sig_bytes = annex.signature_bytes.clone();
                let valid = verify_signature_over_tbs(
                    strand,
                    sig_alg_oid,
                    &spki_der,
                    &info_der,
                    &sig_bytes,
                )
                .await?;
                strand.store(out, valid);
                Ok(())
            })
            .method("export", async move |this, strand, args, out| {
                let global = this.annex().global;
                let format_sym = global.syms.format;
                unpack!(strand, args => ?format_sym: format);
                let format = parse_cert_format(strand, global, format.as_deref())?;
                match format {
                    KeyFormat::Der => strand.store(out, this.annex().der.as_slice()),
                    KeyFormat::Pem => {
                        let pem = encode_pem(PEM_LABEL_CSR, &this.annex().der, 64);
                        strand.store(out, pem.as_str());
                    }
                    KeyFormat::Raw | KeyFormat::Openssh => unreachable!(),
                }
                Ok(())
            })
            .method("public_key", async move |this, strand, args, out| {
                unpack!(strand, args => );
                let annex = this.annex();
                extract_public_key_value(
                    annex.global,
                    strand,
                    annex.spki_oid,
                    annex.spki_ec_curve_oid,
                    &annex.spki_der,
                    &annex.public_key_algorithm,
                    out,
                )
                .await
            })
            .get("spki_der", |this, strand, out| {
                strand.store(out, this.annex().spki_der.as_slice());
                Ok(())
            })
    }
}
