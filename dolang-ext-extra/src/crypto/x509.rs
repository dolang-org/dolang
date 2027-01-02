use std::{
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
    ext::pkix::{
        BasicConstraints, ExtendedKeyUsage as X509ExtendedKeyUsage, KeyUsage as X509KeyUsage,
        KeyUsages, SubjectAltName, name::GeneralName,
    },
    name::Name as X509Name,
    time::Time as X509Time,
};

use crate::{
    crypto::{
        ed25519,
        global::{Global, Tag as CryptoTag},
        key_format::{
            KeyFormat, PEM_LABEL_CERTIFICATE, bytes_as_utf8, decode_pem, decode_pem_bundle,
            encode_pem, key_input_bytes,
        },
        p256,
        rsa::{self, parse_hash},
    },
    crypto_backend::hash::hash as backend_hash,
};

// Public key algorithm OIDs
const OID_ED25519: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.3.101.112");
const OID_EC_PUBLIC_KEY: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.10045.2.1");
const OID_PRIME256V1: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.10045.3.1.7");
const OID_RSA_ENCRYPTION: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.1");

// X.509 v3 extension OIDs (RFC 5280)
const OID_EXT_KEY_USAGE: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.5.29.15");
const OID_EXT_SUBJECT_ALT_NAME: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.5.29.17");
const OID_EXT_BASIC_CONSTRAINTS: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.5.29.19");
const OID_EXT_EXTENDED_KEY_USAGE: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.5.29.37");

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
enum ExtendedKeyUsageEntry {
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
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ParsedName {
    rfc4514: String,
    attrs: Vec<(String, String)>,
}

impl ParsedName {
    fn from_x509(name: &X509Name) -> Self {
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
struct ParsedSans {
    dns: Vec<String>,
    ip: Vec<String>,
    uri: Vec<String>,
    email: Vec<String>,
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
    const ABSTRACT: bool = true;
    type Annex = NameAnnex<'v>;
    type Type = ();
    type TypeAnnex = ();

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
    const ABSTRACT: bool = true;
    type Annex = SubjectAltNamesAnnex<'v>;
    type Type = ();
    type TypeAnnex = ();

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
    extended_key_usage: Vec<ExtendedKeyUsageEntry>,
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
        let syms = &annex.global.syms;
        match &annex.extended_key_usage[index] {
            ExtendedKeyUsageEntry::ServerAuth => strand.store(out, syms.server_auth),
            ExtendedKeyUsageEntry::ClientAuth => strand.store(out, syms.client_auth),
            ExtendedKeyUsageEntry::CodeSigning => strand.store(out, syms.code_signing),
            ExtendedKeyUsageEntry::EmailProtection => strand.store(out, syms.email_protection),
            ExtendedKeyUsageEntry::TimeStamping => strand.store(out, syms.time_stamping),
            ExtendedKeyUsageEntry::OcspSigning => strand.store(out, syms.ocsp_signing),
            ExtendedKeyUsageEntry::Oid(oid) => strand.store(out, oid.as_str()),
        }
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
    let cert = X509Cert::from_der(&der_bytes)
        .map_err(|e| Error::data(strand, format!("invalid X.509 certificate DER: {e}")))?;
    let tbs = &cert.tbs_certificate;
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

    let mut is_ca = false;
    let mut path_len = None;
    let mut sans = ParsedSans::default();
    let mut key_usage = KeyUsage::default();
    let mut extended_key_usage = Vec::new();

    if let Some(extensions) = &tbs.extensions {
        for ext in extensions {
            let ext_bytes = ext.extn_value.as_bytes();
            if ext.extn_id == OID_EXT_BASIC_CONSTRAINTS {
                let bc = BasicConstraints::from_der(ext_bytes).map_err(|e| {
                    Error::data(strand, format!("invalid BasicConstraints extension: {e}"))
                })?;
                is_ca = bc.ca;
                path_len = bc.path_len_constraint.map(i64::from);
            } else if ext.extn_id == OID_EXT_KEY_USAGE {
                let ku = X509KeyUsage::from_der(ext_bytes)
                    .map_err(|e| Error::data(strand, format!("invalid KeyUsage extension: {e}")))?;
                key_usage = KeyUsage::from_x509(ku);
            } else if ext.extn_id == OID_EXT_EXTENDED_KEY_USAGE {
                let eku = X509ExtendedKeyUsage::from_der(ext_bytes).map_err(|e| {
                    Error::data(strand, format!("invalid ExtendedKeyUsage extension: {e}"))
                })?;
                for oid in eku.0 {
                    extended_key_usage.push(ExtendedKeyUsageEntry::from_oid(oid));
                }
            } else if ext.extn_id == OID_EXT_SUBJECT_ALT_NAME {
                let san = SubjectAltName::from_der(ext_bytes).map_err(|e| {
                    Error::data(strand, format!("invalid SubjectAltName extension: {e}"))
                })?;
                for gn in san.0 {
                    match gn {
                        GeneralName::DnsName(name) => sans.dns.push(name.as_str().to_owned()),
                        GeneralName::Rfc822Name(email) => {
                            sans.email.push(email.as_str().to_owned())
                        }
                        GeneralName::UniformResourceIdentifier(uri) => {
                            sans.uri.push(uri.as_str().to_owned())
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
                            sans.ip.push(ip.to_string());
                        }
                        _ => {}
                    }
                }
            }
        }
    }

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

    let signature_algorithm = cert.signature_algorithm.oid.to_string();
    let public_key_algorithm = spki_oid.to_string();

    Ok(CertificateAnnex {
        global,
        der: der_bytes,
        version,
        serial,
        not_before_nanos,
        not_after_nanos,
        subject,
        issuer,
        is_ca,
        path_len,
        sans: Arc::new(sans),
        key_usage,
        extended_key_usage,
        signature_algorithm,
        public_key_algorithm,
        spki_der,
        spki_oid,
        spki_ec_curve_oid,
    })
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
                let global = annex.global;
                if annex.spki_oid == OID_ED25519 {
                    ed25519::create_public_key_from_spki(global, strand, &annex.spki_der, out).await
                } else if annex.spki_oid == OID_EC_PUBLIC_KEY
                    && annex.spki_ec_curve_oid == Some(OID_PRIME256V1)
                {
                    p256::create_public_key_from_spki(global, strand, &annex.spki_der, out).await
                } else if annex.spki_oid == OID_RSA_ENCRYPTION {
                    rsa::create_public_key_from_spki(global, strand, &annex.spki_der, out).await
                } else {
                    Err(Error::unsupported(
                        strand,
                        format!(
                            "unsupported certificate public key algorithm: {}",
                            annex.public_key_algorithm
                        ),
                    ))
                }
            })
            .method("spki_der", async move |this, strand, args, out| {
                unpack!(strand, args => );
                strand.store(out, this.annex().spki_der.as_slice());
                Ok(())
            })
    }
}
