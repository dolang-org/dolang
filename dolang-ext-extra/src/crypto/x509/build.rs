use std::net::IpAddr;

use der::{
    Any, Decode, Encode, Tag,
    asn1::{
        BitString, GeneralizedTime, Ia5String, Ia5StringRef, Null, ObjectIdentifier, OctetString,
        PrintableStringRef, SetOfVec, UtcTime, Utf8StringRef,
    },
};
use dolang::runtime::{Error, Result, State, Strand, Value, with_instance};
use pkcs8::spki::{AlgorithmIdentifierOwned, SubjectPublicKeyInfoOwned};
use x509_cert::{
    Certificate as X509Cert, Version,
    attr::{Attribute, AttributeTypeAndValue, Attributes},
    certificate::TbsCertificate,
    ext::{
        Extension, Extensions,
        pkix::{
            AuthorityKeyIdentifier, BasicConstraints, ExtendedKeyUsage as X509ExtendedKeyUsage,
            KeyUsage as X509KeyUsage, SubjectAltName, SubjectKeyIdentifier, name::GeneralName,
        },
    },
    name::{Name as X509Name, RdnSequence, RelativeDistinguishedName},
    request::{CertReq, CertReqInfo, Version as CsrVersion},
    serial_number::SerialNumber,
    time::{Time as X509Time, Validity},
};

use crate::{
    crypto::{
        ed25519,
        global::Global,
        p256,
        rsa::{self, HashAlgorithm},
        x509::{
            ExtendedKeyUsageEntry, KeyUsage, OID_ATTR_C, OID_ATTR_CN, OID_ATTR_DC, OID_ATTR_EMAIL,
            OID_ATTR_L, OID_ATTR_O, OID_ATTR_OU, OID_ATTR_SERIAL_NUMBER, OID_ATTR_ST,
            OID_ATTR_STREET, OID_ATTR_UID, OID_ECDSA_WITH_SHA256, OID_ED25519,
            OID_EXT_AUTHORITY_KEY_IDENTIFIER, OID_EXT_BASIC_CONSTRAINTS,
            OID_EXT_EXTENDED_KEY_USAGE, OID_EXT_KEY_USAGE, OID_EXT_SUBJECT_ALT_NAME,
            OID_EXT_SUBJECT_KEY_IDENTIFIER, OID_PKCS9_EXTENSION_REQUEST, OID_SHA256_WITH_RSA,
            OID_SHA384_WITH_RSA, OID_SHA512_WITH_RSA, ParsedName, ParsedSans,
        },
    },
    crypto_backend::{hash::hash as backend_hash, random_bytes},
};

/// Default certificate validity duration when neither `:not_after` nor `:validity`
/// is specified (365 days in seconds).
pub(super) const DEFAULT_VALIDITY_SECS: i128 = 365 * 86_400;

/// Converts days since Unix epoch (1970-01-01) to a civil calendar date
/// `(year, month, day)` using Howard Hinnant's algorithm.
fn civil_from_days(days: i64) -> (i64, u8, u8) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u8, d as u8)
}

pub(super) fn unix_secs_to_x509_time<'v, 's>(
    strand: &mut Strand<'v, 's>,
    unix_secs: i128,
) -> Result<'v, 's, X509Time> {
    let days = unix_secs.div_euclid(86_400);
    let rem = unix_secs.rem_euclid(86_400) as u32;
    let days_i64 = i64::try_from(days)
        .map_err(|_| Error::value(strand, "certificate timestamp out of RFC 5280 range"))?;
    let (year, month, day) = civil_from_days(days_i64);
    if !(0..=9999).contains(&year) {
        return Err(Error::value(
            strand,
            format!("certificate timestamp year {year} out of RFC 5280 range (0000..=9999)"),
        ));
    }
    let hour = (rem / 3_600) as u8;
    let minute = ((rem % 3_600) / 60) as u8;
    let second = (rem % 60) as u8;
    let dt = der::DateTime::new(year as u16, month, day, hour, minute, second)
        .map_err(|e| Error::value(strand, format!("invalid certificate timestamp: {e}")))?;
    if (1950..=2049).contains(&year) {
        let utc = UtcTime::from_date_time(dt)
            .map_err(|e| Error::value(strand, format!("invalid UTCTime: {e}")))?;
        Ok(X509Time::UtcTime(utc))
    } else {
        Ok(X509Time::GeneralTime(GeneralizedTime::from_date_time(dt)))
    }
}

pub(super) fn current_unix_secs<'v, 's>(strand: &mut Strand<'v, 's>) -> Result<'v, 's, i128> {
    match web_time::SystemTime::now().duration_since(web_time::UNIX_EPOCH) {
        Ok(d) => Ok(i128::from(d.as_secs())),
        Err(e) => {
            let d = e.duration();
            let secs = i128::from(d.as_secs()) + i128::from(d.subsec_nanos() > 0);
            secs.checked_neg()
                .ok_or_else(|| Error::runtime(strand, "system clock out of range"))
        }
    }
}

fn parse_attr_oid(key: &str) -> std::result::Result<ObjectIdentifier, String> {
    match key {
        "CN" => Ok(OID_ATTR_CN),
        "O" => Ok(OID_ATTR_O),
        "OU" => Ok(OID_ATTR_OU),
        "C" => Ok(OID_ATTR_C),
        "L" => Ok(OID_ATTR_L),
        "ST" => Ok(OID_ATTR_ST),
        "STREET" => Ok(OID_ATTR_STREET),
        "DC" => Ok(OID_ATTR_DC),
        "UID" => Ok(OID_ATTR_UID),
        "SERIALNUMBER" => Ok(OID_ATTR_SERIAL_NUMBER),
        "EMAIL" => Ok(OID_ATTR_EMAIL),
        _ => ObjectIdentifier::new(key).map_err(|_| {
            format!(
                "unknown distinguished name attribute {key:?}: expected standard short name or dotted OID"
            )
        }),
    }
}

fn has_ascii_control(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20 || b == 0x7f)
}

fn encode_attr_value(oid: ObjectIdentifier, value: &str) -> std::result::Result<Any, String> {
    if has_ascii_control(value) {
        return Err(format!(
            "attribute {value:?} must not contain ASCII control characters"
        ));
    }
    if oid == OID_ATTR_C {
        PrintableStringRef::new(value)
            .map_err(|_| format!("country attribute {value:?} must be a valid PrintableString"))?;
        Any::new(Tag::PrintableString, value.as_bytes())
            .map_err(|e| format!("failed to encode PrintableString: {e}"))
    } else if oid == OID_ATTR_EMAIL || oid == OID_ATTR_DC {
        Ia5StringRef::new(value)
            .map_err(|_| format!("attribute {value:?} must be valid ASCII (IA5String)"))?;
        Any::new(Tag::Ia5String, value.as_bytes())
            .map_err(|e| format!("failed to encode IA5String: {e}"))
    } else {
        Utf8StringRef::new(value)
            .map_err(|e| format!("failed to validate UTF-8 attribute: {e}"))?;
        Any::new(Tag::Utf8String, value.as_bytes())
            .map_err(|e| format!("failed to encode UTF8String: {e}"))
    }
}

/// Builds an `x509_cert::name::Name` from `(key, value)` pairs and returns both
/// the `X509Name` and its canonical `ParsedName`.
pub(super) fn build_name<'v, 's>(
    strand: &mut Strand<'v, 's>,
    attrs: &[(String, String)],
) -> Result<'v, 's, (X509Name, ParsedName)> {
    let mut rdns = Vec::with_capacity(attrs.len());
    for (k, v) in attrs {
        let oid = parse_attr_oid(k).map_err(|msg| Error::value(strand, msg))?;
        let value = encode_attr_value(oid, v).map_err(|msg| Error::value(strand, msg))?;
        let atv = AttributeTypeAndValue { oid, value };
        let mut set = SetOfVec::new();
        set.insert(atv)
            .map_err(|e| Error::value(strand, format!("failed to build RDN: {e}")))?;
        rdns.push(RelativeDistinguishedName(set));
    }
    let name = RdnSequence(rdns);
    let parsed = ParsedName::from_x509(&name);
    Ok((name, parsed))
}

pub(super) fn parsed_name_to_x509<'v, 's>(
    strand: &mut Strand<'v, 's>,
    parsed: &ParsedName,
) -> Result<'v, 's, X509Name> {
    if let Some(der) = &parsed.der {
        X509Name::from_der(der)
            .map_err(|e| Error::runtime(strand, format!("failed to decode cached Name DER: {e}")))
    } else {
        let (name, _) = build_name(strand, &parsed.attrs)?;
        Ok(name)
    }
}

pub(super) fn validate_sans<'v, 's>(
    strand: &mut Strand<'v, 's>,
    dns: Vec<String>,
    ip: Vec<String>,
    uri: Vec<String>,
    email: Vec<String>,
) -> Result<'v, 's, ParsedSans> {
    for d in &dns {
        if d.is_empty() || has_ascii_control(d) || Ia5StringRef::new(d).is_err() {
            return Err(Error::value(
                strand,
                format!("dns SAN {d:?} must be a non-empty printable ASCII string"),
            ));
        }
    }
    let mut canonical_ips = Vec::with_capacity(ip.len());
    for addr in &ip {
        let parsed: IpAddr = addr
            .parse()
            .map_err(|_| Error::value(strand, format!("invalid IP address SAN: {addr:?}")))?;
        canonical_ips.push(parsed.to_string());
    }
    for u in &uri {
        if u.is_empty() || has_ascii_control(u) || Ia5StringRef::new(u).is_err() {
            return Err(Error::value(
                strand,
                format!("uri SAN {u:?} must be a non-empty printable ASCII string"),
            ));
        }
    }
    for e in &email {
        if e.is_empty() || has_ascii_control(e) || Ia5StringRef::new(e).is_err() {
            return Err(Error::value(
                strand,
                format!("email SAN {e:?} must be a non-empty ASCII string"),
            ));
        }
    }
    Ok(ParsedSans {
        dns,
        ip: canonical_ips,
        uri,
        email,
    })
}

fn encode_ext<'v, 's, T: Encode>(
    strand: &mut Strand<'v, 's>,
    oid: ObjectIdentifier,
    critical: bool,
    val: &T,
) -> Result<'v, 's, Extension> {
    let der = val
        .to_der()
        .map_err(|e| Error::runtime(strand, format!("failed to encode X.509 extension: {e}")))?;
    let extn_value = OctetString::new(der)
        .map_err(|e| Error::runtime(strand, format!("failed to wrap X.509 extension: {e}")))?;
    Ok(Extension {
        extn_id: oid,
        critical,
        extn_value,
    })
}

pub(super) struct ExtensionSpec<'a> {
    pub(super) is_ca: bool,
    pub(super) path_len: Option<u8>,
    pub(super) include_basic_constraints: bool,
    pub(super) key_usage: Option<KeyUsage>,
    pub(super) extended_key_usage: &'a [ExtendedKeyUsageEntry],
    pub(super) sans: &'a ParsedSans,
    pub(super) subject_is_empty: bool,
    pub(super) ski: Option<&'a [u8]>,
    pub(super) aki: Option<&'a [u8]>,
}

pub(super) fn build_extensions<'v, 's>(
    strand: &mut Strand<'v, 's>,
    spec: &ExtensionSpec<'_>,
) -> Result<'v, 's, Extensions> {
    let mut exts = Vec::new();

    if spec.include_basic_constraints {
        let bc = BasicConstraints {
            ca: spec.is_ca,
            path_len_constraint: spec.path_len,
        };
        exts.push(encode_ext(strand, OID_EXT_BASIC_CONSTRAINTS, true, &bc)?);
    }

    if let Some(ku) = spec.key_usage
        && !ku.is_empty()
    {
        let xku: X509KeyUsage = ku.to_x509();
        exts.push(encode_ext(strand, OID_EXT_KEY_USAGE, true, &xku)?);
    }

    if !spec.extended_key_usage.is_empty() {
        let mut oids = Vec::with_capacity(spec.extended_key_usage.len());
        for entry in spec.extended_key_usage {
            let oid = entry.to_oid().map_err(|msg| Error::value(strand, msg))?;
            oids.push(oid);
        }
        let eku = X509ExtendedKeyUsage(oids);
        exts.push(encode_ext(strand, OID_EXT_EXTENDED_KEY_USAGE, false, &eku)?);
    }

    if !spec.sans.is_empty() {
        let mut names = Vec::new();
        for d in &spec.sans.dns {
            let s = Ia5String::new(d.as_str())
                .map_err(|e| Error::value(strand, format!("invalid DNS SAN {d:?}: {e}")))?;
            names.push(GeneralName::DnsName(s));
        }
        for addr in &spec.sans.ip {
            let ip: IpAddr = addr
                .parse()
                .map_err(|_| Error::value(strand, format!("invalid IP SAN {addr:?}")))?;
            let bytes = match ip {
                IpAddr::V4(v4) => v4.octets().to_vec(),
                IpAddr::V6(v6) => v6.octets().to_vec(),
            };
            let octets = OctetString::new(bytes)
                .map_err(|e| Error::runtime(strand, format!("failed to encode IP SAN: {e}")))?;
            names.push(GeneralName::IpAddress(octets));
        }
        for u in &spec.sans.uri {
            let s = Ia5String::new(u.as_str())
                .map_err(|e| Error::value(strand, format!("invalid URI SAN {u:?}: {e}")))?;
            names.push(GeneralName::UniformResourceIdentifier(s));
        }
        for e in &spec.sans.email {
            let s = Ia5String::new(e.as_str())
                .map_err(|err| Error::value(strand, format!("invalid email SAN {e:?}: {err}")))?;
            names.push(GeneralName::Rfc822Name(s));
        }
        let san = SubjectAltName(names);
        exts.push(encode_ext(
            strand,
            OID_EXT_SUBJECT_ALT_NAME,
            spec.subject_is_empty,
            &san,
        )?);
    }

    if let Some(ski_bytes) = spec.ski {
        let octets = OctetString::new(ski_bytes)
            .map_err(|e| Error::runtime(strand, format!("failed to encode SKI: {e}")))?;
        let ski = SubjectKeyIdentifier(octets);
        exts.push(encode_ext(
            strand,
            OID_EXT_SUBJECT_KEY_IDENTIFIER,
            false,
            &ski,
        )?);
    }

    if let Some(aki_bytes) = spec.aki {
        let octets = OctetString::new(aki_bytes)
            .map_err(|e| Error::runtime(strand, format!("failed to encode AKI: {e}")))?;
        let aki = AuthorityKeyIdentifier {
            key_identifier: Some(octets),
            authority_cert_issuer: None,
            authority_cert_serial_number: None,
        };
        exts.push(encode_ext(
            strand,
            OID_EXT_AUTHORITY_KEY_IDENTIFIER,
            false,
            &aki,
        )?);
    }

    Ok(exts)
}

/// Computes an RFC 7093 Method 1 Subject Key Identifier (first 160 bits of
/// SHA-256 over the `subjectPublicKey` BIT STRING value bytes).
pub(super) async fn compute_ski_from_spki<'v, 's>(
    strand: &mut Strand<'v, 's>,
    spki_der: &[u8],
) -> Result<'v, 's, Vec<u8>> {
    let spki = SubjectPublicKeyInfoOwned::from_der(spki_der)
        .map_err(|e| Error::data(strand, format!("invalid SPKI DER: {e}")))?;
    let key_bytes = spki
        .subject_public_key
        .as_bytes()
        .ok_or_else(|| Error::data(strand, "SPKI subjectPublicKey BIT STRING has unused bits"))?;
    let digest = backend_hash(strand, HashAlgorithm::Sha256, key_bytes).await?;
    Ok(digest[..20].to_vec())
}

pub(super) fn build_serial_number<'v, 's>(
    strand: &mut Strand<'v, 's>,
    explicit: Option<&[u8]>,
) -> Result<'v, 's, SerialNumber> {
    if let Some(bytes) = explicit {
        if bytes.is_empty() {
            return Err(Error::value(strand, "serial: must not be empty"));
        }
        let first_nz = bytes.iter().position(|&b| b != 0);
        let Some(idx) = first_nz else {
            return Err(Error::value(
                strand,
                "serial: must be a positive (non-zero) integer",
            ));
        };
        let mag = &bytes[idx..];
        let encoded_len = mag.len() + usize::from(mag[0] & 0x80 != 0);
        if encoded_len > 20 {
            return Err(Error::value(
                strand,
                "serial: positive DER encoding exceeds RFC 5280 maximum of 20 octets",
            ));
        }
        SerialNumber::new(mag)
            .map_err(|e| Error::value(strand, format!("invalid serial number: {e}")))
    } else {
        let mut buf = [0u8; 16];
        random_bytes(strand, &mut buf)?;
        // Clear MSB (always positive without a 0x00 sign byte) and set bit 6
        // so the value is always non-zero with 126 bits of entropy.
        buf[0] = (buf[0] & 0x7f) | 0x40;
        SerialNumber::new(&buf)
            .map_err(|e| Error::runtime(strand, format!("failed to build serial number: {e}")))
    }
}

#[derive(Clone, Copy)]
pub(super) enum SigningKeyKind {
    Ed25519,
    P256,
    Rsa,
}

impl SigningKeyKind {
    pub(super) fn signature_algorithm(self) -> AlgorithmIdentifierOwned {
        match self {
            Self::Ed25519 => AlgorithmIdentifierOwned {
                oid: OID_ED25519,
                parameters: None,
            },
            Self::P256 => AlgorithmIdentifierOwned {
                oid: OID_ECDSA_WITH_SHA256,
                parameters: None,
            },
            Self::Rsa => AlgorithmIdentifierOwned {
                oid: OID_SHA256_WITH_RSA,
                parameters: Some(Any::from(Null)),
            },
        }
    }

    pub(super) fn default_leaf_key_usage(self) -> KeyUsage {
        match self {
            Self::Ed25519 | Self::P256 => KeyUsage::DIGITAL_SIGNATURE,
            Self::Rsa => KeyUsage::DIGITAL_SIGNATURE | KeyUsage::KEY_ENCIPHERMENT,
        }
    }
}

pub(super) fn classify_private_key<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, Global<'v>>,
    key: &Value<'v>,
) -> Result<'v, 's, (SigningKeyKind, Vec<u8>)> {
    if let Some(cast) = global.types.ed25519_private_key.cast(key) {
        let spki = with_instance!(strand, cast, |inst| ed25519::private_spki_der(inst, strand))?;
        Ok((SigningKeyKind::Ed25519, spki))
    } else if let Some(cast) = global.types.p256_private_key.cast(key) {
        let spki = with_instance!(strand, cast, |inst| p256::private_spki_der(inst, strand))?;
        Ok((SigningKeyKind::P256, spki))
    } else if let Some(cast) = global.types.rsa_private_key.cast(key) {
        let spki = with_instance!(strand, cast, |inst| rsa::private_spki_der(inst, strand))?;
        Ok((SigningKeyKind::Rsa, spki))
    } else {
        Err(Error::type_error(
            strand,
            "expected crypto.ed25519.PrivateKey, crypto.p256.PrivateKey, or crypto.rsa.PrivateKey",
        ))
    }
}

pub(super) fn extract_public_key_spki<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, Global<'v>>,
    key: &Value<'v>,
) -> Result<'v, 's, Option<(SigningKeyKind, Vec<u8>)>> {
    if let Some(cast) = global.types.ed25519_public_key.cast(key) {
        let spki = with_instance!(strand, cast, |inst| ed25519::public_spki_der(inst, strand))?;
        Ok(Some((SigningKeyKind::Ed25519, spki)))
    } else if let Some(cast) = global.types.p256_public_key.cast(key) {
        let spki = with_instance!(strand, cast, |inst| p256::public_spki_der(inst, strand))?;
        Ok(Some((SigningKeyKind::P256, spki)))
    } else if let Some(cast) = global.types.rsa_public_key.cast(key) {
        let spki = with_instance!(strand, cast, |inst| rsa::public_spki_der(inst, strand))?;
        Ok(Some((SigningKeyKind::Rsa, spki)))
    } else {
        Ok(None)
    }
}

pub(super) async fn sign_with_private_key<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, Global<'v>>,
    key: &Value<'v>,
    tbs: Vec<u8>,
) -> Result<'v, 's, Vec<u8>> {
    if let Some(cast) = global.types.ed25519_private_key.cast(key) {
        with_instance!(strand, cast, |inst| {
            ed25519::sign_tbs_bytes(inst, strand, &tbs).await
        })
    } else if let Some(cast) = global.types.p256_private_key.cast(key) {
        with_instance!(strand, cast, |inst| {
            p256::sign_tbs_bytes_der(inst, strand, &tbs).await
        })
    } else if let Some(cast) = global.types.rsa_private_key.cast(key) {
        with_instance!(strand, cast, |inst| {
            rsa::sign_tbs_bytes(inst, strand, tbs).await
        })
    } else {
        Err(Error::type_error(
            strand,
            "expected crypto.ed25519.PrivateKey, crypto.p256.PrivateKey, or crypto.rsa.PrivateKey",
        ))
    }
}

pub(super) async fn verify_signature_over_tbs<'v, 's>(
    strand: &mut Strand<'v, 's>,
    sig_alg_oid: ObjectIdentifier,
    spki_der: &[u8],
    tbs_der: &[u8],
    sig_bytes: &[u8],
) -> Result<'v, 's, bool> {
    if sig_alg_oid == OID_ED25519 {
        ed25519::verify_spki_signature(strand, spki_der, tbs_der, sig_bytes).await
    } else if sig_alg_oid == OID_ECDSA_WITH_SHA256 {
        p256::verify_spki_signature_der(strand, spki_der, tbs_der, sig_bytes).await
    } else if sig_alg_oid == OID_SHA256_WITH_RSA {
        rsa::verify_spki_signature(strand, spki_der, tbs_der, sig_bytes, HashAlgorithm::Sha256)
            .await
    } else if sig_alg_oid == OID_SHA384_WITH_RSA {
        rsa::verify_spki_signature(strand, spki_der, tbs_der, sig_bytes, HashAlgorithm::Sha384)
            .await
    } else if sig_alg_oid == OID_SHA512_WITH_RSA {
        rsa::verify_spki_signature(strand, spki_der, tbs_der, sig_bytes, HashAlgorithm::Sha512)
            .await
    } else {
        Err(Error::unsupported(
            strand,
            format!("unsupported signature algorithm: {sig_alg_oid}"),
        ))
    }
}

pub(super) struct CertBuildParams<'a> {
    pub(super) serial: Option<&'a [u8]>,
    pub(super) not_before_secs: i128,
    pub(super) not_after_secs: i128,
    pub(super) issuer: &'a ParsedName,
    pub(super) subject: &'a ParsedName,
    pub(super) subject_spki_der: &'a [u8],
    pub(super) is_ca: bool,
    pub(super) path_len: Option<u8>,
    pub(super) key_usage: Option<KeyUsage>,
    pub(super) extended_key_usage: &'a [ExtendedKeyUsageEntry],
    pub(super) sans: &'a ParsedSans,
    pub(super) aki: Option<Vec<u8>>,
}

pub(super) async fn sign_certificate<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, Global<'v>>,
    signing_key: &Value<'v>,
    signing_kind: SigningKeyKind,
    params: CertBuildParams<'_>,
) -> Result<'v, 's, Vec<u8>> {
    let serial_number = build_serial_number(strand, params.serial)?;
    let not_before = unix_secs_to_x509_time(strand, params.not_before_secs)?;
    let not_after = unix_secs_to_x509_time(strand, params.not_after_secs)?;
    let issuer = parsed_name_to_x509(strand, params.issuer)?;
    let subject = parsed_name_to_x509(strand, params.subject)?;
    let subject_public_key_info = SubjectPublicKeyInfoOwned::from_der(params.subject_spki_der)
        .map_err(|e| Error::data(strand, format!("invalid subject SPKI DER: {e}")))?;

    let ski = compute_ski_from_spki(strand, params.subject_spki_der).await?;
    let aki = params.aki.unwrap_or_else(|| ski.clone());

    let extensions = build_extensions(
        strand,
        &ExtensionSpec {
            is_ca: params.is_ca,
            path_len: params.path_len,
            include_basic_constraints: true,
            key_usage: params.key_usage,
            extended_key_usage: params.extended_key_usage,
            sans: params.sans,
            subject_is_empty: params.subject.attrs.is_empty(),
            ski: Some(&ski),
            aki: Some(&aki),
        },
    )?;

    let signature_alg = signing_kind.signature_algorithm();
    let tbs_certificate = TbsCertificate {
        version: Version::V3,
        serial_number,
        signature: signature_alg.clone(),
        issuer,
        validity: Validity {
            not_before,
            not_after,
        },
        subject,
        subject_public_key_info,
        issuer_unique_id: None,
        subject_unique_id: None,
        extensions: if extensions.is_empty() {
            None
        } else {
            Some(extensions)
        },
    };

    let tbs_der = tbs_certificate
        .to_der()
        .map_err(|e| Error::runtime(strand, format!("failed to encode TBSCertificate DER: {e}")))?;
    let sig_bytes = sign_with_private_key(strand, global, signing_key, tbs_der).await?;
    let signature = BitString::from_bytes(&sig_bytes).map_err(|e| {
        Error::runtime(
            strand,
            format!("failed to encode signature BIT STRING: {e}"),
        )
    })?;

    let cert = X509Cert {
        tbs_certificate,
        signature_algorithm: signature_alg,
        signature,
    };
    cert.to_der()
        .map_err(|e| Error::runtime(strand, format!("failed to encode Certificate DER: {e}")))
}

pub(super) struct CsrBuildParams<'a> {
    pub(super) subject: &'a ParsedName,
    pub(super) is_ca: bool,
    pub(super) path_len: Option<u8>,
    pub(super) key_usage: Option<KeyUsage>,
    pub(super) extended_key_usage: &'a [ExtendedKeyUsageEntry],
    pub(super) sans: &'a ParsedSans,
}

pub(super) async fn sign_csr<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: State<'v, Global<'v>>,
    signing_key: &Value<'v>,
    signing_kind: SigningKeyKind,
    subject_spki_der: &[u8],
    params: CsrBuildParams<'_>,
) -> Result<'v, 's, Vec<u8>> {
    let subject = parsed_name_to_x509(strand, params.subject)?;
    let public_key = SubjectPublicKeyInfoOwned::from_der(subject_spki_der)
        .map_err(|e| Error::data(strand, format!("invalid subject SPKI DER: {e}")))?;

    let extensions = build_extensions(
        strand,
        &ExtensionSpec {
            is_ca: params.is_ca,
            path_len: params.path_len,
            include_basic_constraints: params.is_ca || params.path_len.is_some(),
            key_usage: params.key_usage,
            extended_key_usage: params.extended_key_usage,
            sans: params.sans,
            subject_is_empty: params.subject.attrs.is_empty(),
            ski: None,
            aki: None,
        },
    )?;

    let mut attributes = Attributes::new();
    if !extensions.is_empty() {
        let ext_der = extensions
            .to_der()
            .map_err(|e| Error::runtime(strand, format!("failed to encode CSR extensions: {e}")))?;
        let ext_any = Any::from_der(&ext_der)
            .map_err(|e| Error::runtime(strand, format!("failed to wrap CSR extensions: {e}")))?;
        let mut values = SetOfVec::new();
        values
            .insert(ext_any)
            .map_err(|e| Error::runtime(strand, format!("failed to build CSR attribute: {e}")))?;
        attributes
            .insert(Attribute {
                oid: OID_PKCS9_EXTENSION_REQUEST,
                values,
            })
            .map_err(|e| Error::runtime(strand, format!("failed to insert CSR attribute: {e}")))?;
    }

    let info = CertReqInfo {
        version: CsrVersion::V1,
        subject,
        public_key,
        attributes,
    };
    let info_der = info
        .to_der()
        .map_err(|e| Error::runtime(strand, format!("failed to encode CertReqInfo DER: {e}")))?;
    let sig_bytes = sign_with_private_key(strand, global, signing_key, info_der).await?;
    let signature = BitString::from_bytes(&sig_bytes).map_err(|e| {
        Error::runtime(
            strand,
            format!("failed to encode signature BIT STRING: {e}"),
        )
    })?;

    let csr = CertReq {
        info,
        algorithm: signing_kind.signature_algorithm(),
        signature,
    };
    csr.to_der()
        .map_err(|e| Error::runtime(strand, format!("failed to encode CSR DER: {e}")))
}
