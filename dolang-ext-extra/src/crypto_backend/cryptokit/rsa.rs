use std::ptr;

use core_foundation::{
    base::TCFType,
    data::CFData,
    dictionary::CFDictionary,
    error::{CFError, CFErrorRef},
    number::CFNumber,
    string::CFString,
};
use dolang::runtime::{Error, Result, Strand, Value, value::View};
use security_framework::key::{Algorithm, GenerateKeyOptions, KeyType, SecKey, Token};
use security_framework_sys::{
    item::{
        kSecAttrKeyClass, kSecAttrKeyClassPrivate, kSecAttrKeyClassPublic, kSecAttrKeySizeInBits,
        kSecAttrKeyType, kSecAttrKeyTypeRSA,
    },
    key::SecKeyCreateWithData,
};
use zeroize::Zeroizing;

use crate::{
    crypto::{
        key_format::{
            DecodedRsaOpenSshPrivate, RsaPrivateComponents, RsaPublicComponents, cmp_unsigned_be,
            compute_rsa_crt_exponent, decode_rsa_pkcs1_private, decode_rsa_pkcs1_public,
            encode_rsa_pkcs1_private, encode_rsa_pkcs1_public, encode_rsa_pkcs8, encode_rsa_spki,
            validate_rsa_private_math, validate_rsa_public,
        },
        rsa::{HashAlgorithm, SignatureScheme},
    },
    crypto_backend::offload::{BackendError, BackendResult, offload},
};

/// macOS Security.framework `errSecVerifyFailed` (`OSStatus`).
const ERR_SEC_VERIFY_FAILED: isize = -67808;

fn sec_algorithm(scheme: SignatureScheme, hash: HashAlgorithm) -> Algorithm {
    match (scheme, hash) {
        (SignatureScheme::Pkcs1V15, HashAlgorithm::Sha256) => {
            Algorithm::RSASignatureMessagePKCS1v15SHA256
        }
        (SignatureScheme::Pkcs1V15, HashAlgorithm::Sha384) => {
            Algorithm::RSASignatureMessagePKCS1v15SHA384
        }
        (SignatureScheme::Pkcs1V15, HashAlgorithm::Sha512) => {
            Algorithm::RSASignatureMessagePKCS1v15SHA512
        }
        (SignatureScheme::Pss, HashAlgorithm::Sha256) => Algorithm::RSASignatureMessagePSSSHA256,
        (SignatureScheme::Pss, HashAlgorithm::Sha384) => Algorithm::RSASignatureMessagePSSSHA384,
        (SignatureScheme::Pss, HashAlgorithm::Sha512) => Algorithm::RSASignatureMessagePSSSHA512,
    }
}

fn sec_err<'v, 's>(strand: &mut Strand<'v, 's>, err: &CFError, context: &str) -> Error<'v, 's> {
    Error::runtime(strand, format!("{context}: {err}"))
}

fn import_seckey_sync(pkcs1_der: &[u8], is_private: bool, bits: u32) -> BackendResult<SecKey> {
    let key_type = unsafe { CFString::wrap_under_get_rule(kSecAttrKeyType) };
    let key_type_val = unsafe { CFString::wrap_under_get_rule(kSecAttrKeyTypeRSA) }.as_CFType();
    let key_class = unsafe { CFString::wrap_under_get_rule(kSecAttrKeyClass) };
    let key_class_val = unsafe {
        CFString::wrap_under_get_rule(if is_private {
            kSecAttrKeyClassPrivate
        } else {
            kSecAttrKeyClassPublic
        })
    }
    .as_CFType();
    let key_size = unsafe { CFString::wrap_under_get_rule(kSecAttrKeySizeInBits) };
    let key_size_val = CFNumber::from(bits as i32).as_CFType();

    let attrs = CFDictionary::from_CFType_pairs(&[
        (key_type, key_type_val),
        (key_class, key_class_val),
        (key_size, key_size_val),
    ]);
    let data = CFData::from_buffer(pkcs1_der);
    let mut err: CFErrorRef = ptr::null_mut();
    let key_ref = unsafe {
        SecKeyCreateWithData(
            data.as_concrete_TypeRef(),
            attrs.as_concrete_TypeRef(),
            &mut err,
        )
    };
    if key_ref.is_null() {
        let msg = if !err.is_null() {
            let cf_err = unsafe { CFError::wrap_under_create_rule(err) };
            format!("{cf_err}")
        } else {
            "SecKeyCreateWithData returned null".into()
        };
        return Err(BackendError::data(format!(
            "invalid RSA {} key: {msg}",
            if is_private { "private" } else { "public" }
        )));
    }
    if !err.is_null() {
        let _ = unsafe { CFError::wrap_under_create_rule(err) };
    }
    Ok(unsafe { SecKey::wrap_under_create_rule(key_ref) })
}

pub(crate) struct InnerPublicKey {
    key: SecKey,
    spki_der: Vec<u8>,
    n: Vec<u8>,
    bits: u32,
}

// SAFETY: Apple `SecKeyRef` is an immutable, thread-safe CoreFoundation object
// with no thread affinity, so sharing/cloning `SecKey` across threads is sound.
unsafe impl Send for InnerPublicKey {}

pub(crate) struct InnerPrivateKey {
    private_key: SecKey,
    public_key: SecKey,
    pkcs8_der: Zeroizing<Vec<u8>>,
    spki_der: Vec<u8>,
    n: Vec<u8>,
    bits: u32,
}

// SAFETY: Apple `SecKeyRef` is an immutable CoreFoundation object with no
// thread affinity; exclusive access is enforced by `KeySlot<T>`.
unsafe impl Send for InnerPrivateKey {}

impl InnerPublicKey {
    pub(crate) async fn from_components<'v, 's>(
        strand: &mut Strand<'v, 's>,
        comp: RsaPublicComponents,
    ) -> Result<'v, 's, Self> {
        let bits = validate_rsa_public(&comp.n, &comp.e).map_err(|e| e.into_error(strand))?;
        let pkcs1 = encode_rsa_pkcs1_public(&comp.n, &comp.e);
        let key = import_seckey_sync(&pkcs1, false, bits).map_err(|e| e.into_error(strand))?;
        let spki_der = encode_rsa_spki(&comp.n, &comp.e);
        Ok(Self {
            key,
            spki_der,
            n: comp.n,
            bits,
        })
    }

    pub(crate) fn bits(&self) -> u32 {
        self.bits
    }

    pub(crate) fn spki_der(&self) -> &[u8] {
        &self.spki_der
    }

    pub(crate) fn verify_inline<'v, 's>(
        &self,
        strand: &mut Strand<'v, 's>,
        message: &Value<'v>,
        signature: &[u8],
        scheme: SignatureScheme,
        hash: HashAlgorithm,
    ) -> Result<'v, 's, bool> {
        if cmp_unsigned_be(signature, &self.n) != std::cmp::Ordering::Less {
            return Ok(false);
        }
        let alg = sec_algorithm(scheme, hash);
        let res = match message.view(strand.vm()) {
            View::Str(s) => strand.access(|x| {
                self.key
                    .verify_signature(alg, s.as_str(x).as_bytes(), signature)
            }),
            View::Bin(b) => {
                strand.access(|x| self.key.verify_signature(alg, b.as_slice(x), signature))
            }
            _ => return Err(Error::type_error(strand, "expected Str or Bin")),
        };
        match res {
            Ok(valid) => Ok(valid),
            Err(err) if err.code() == ERR_SEC_VERIFY_FAILED => Ok(false),
            Err(err) => Err(sec_err(strand, &err, "failed to verify RSA signature")),
        }
    }

    pub(crate) fn verify_bytes(
        &self,
        message: &[u8],
        signature: &[u8],
        scheme: SignatureScheme,
        hash: HashAlgorithm,
    ) -> BackendResult<bool> {
        if cmp_unsigned_be(signature, &self.n) != std::cmp::Ordering::Less {
            return Ok(false);
        }
        let alg = sec_algorithm(scheme, hash);
        match self.key.verify_signature(alg, message, signature) {
            Ok(valid) => Ok(valid),
            Err(err) if err.code() == ERR_SEC_VERIFY_FAILED => Ok(false),
            Err(err) => Err(BackendError::runtime(format!(
                "failed to verify RSA signature: {err}"
            ))),
        }
    }
}

impl InnerPrivateKey {
    fn from_components_sync(comp: RsaPrivateComponents) -> BackendResult<Self> {
        let bits = validate_rsa_public(&comp.n, &comp.e)?;
        validate_rsa_private_math(&comp)?;
        let pkcs1 = encode_rsa_pkcs1_private(&comp);
        let private_key = import_seckey_sync(&pkcs1, true, bits)?;
        let public_key = private_key
            .public_key()
            .ok_or_else(|| BackendError::data("invalid RSA private key"))?;
        let spki_der = encode_rsa_spki(&comp.n, &comp.e);
        let pkcs8_der = encode_rsa_pkcs8(&comp);
        Ok(Self {
            private_key,
            public_key,
            pkcs8_der,
            spki_der,
            n: comp.n.to_vec(),
            bits,
        })
    }

    pub(crate) async fn generate<'v, 's>(
        strand: &mut Strand<'v, 's>,
        bits: u32,
    ) -> Result<'v, 's, Self> {
        offload(move || -> BackendResult<Self> {
            let mut opts = GenerateKeyOptions::default();
            opts.set_key_type(KeyType::rsa())
                .set_size_in_bits(bits)
                .set_token(Token::Software);
            let private_key = SecKey::new(&opts)
                .map_err(|e| BackendError::runtime(format!("failed to generate RSA key: {e}")))?;
            let public_key = private_key
                .public_key()
                .ok_or_else(|| BackendError::runtime("failed to derive RSA public key"))?;
            let priv_data = private_key
                .external_representation()
                .ok_or_else(|| BackendError::runtime("failed to export RSA private key"))?;
            let comp = decode_rsa_pkcs1_private(priv_data.bytes())?;
            let pkcs8_der = encode_rsa_pkcs8(&comp);

            let pub_data = public_key
                .external_representation()
                .ok_or_else(|| BackendError::runtime("failed to export RSA public key"))?;
            let pub_comp = decode_rsa_pkcs1_public(pub_data.bytes())?;
            let actual_bits = validate_rsa_public(&pub_comp.n, &pub_comp.e)?;
            let spki_der = encode_rsa_spki(&pub_comp.n, &pub_comp.e);
            Ok(Self {
                private_key,
                public_key,
                pkcs8_der,
                spki_der,
                n: pub_comp.n,
                bits: actual_bits,
            })
        })
        .await
        .map_err(|e| e.into_error(strand))
    }

    pub(crate) async fn from_components<'v, 's>(
        strand: &mut Strand<'v, 's>,
        comp: RsaPrivateComponents,
    ) -> Result<'v, 's, Self> {
        offload(move || Self::from_components_sync(comp))
            .await
            .map_err(|e| e.into_error(strand))
    }

    pub(crate) async fn from_openssh<'v, 's>(
        strand: &mut Strand<'v, 's>,
        decoded: DecodedRsaOpenSshPrivate,
    ) -> Result<'v, 's, Self> {
        offload(move || {
            let precision_bytes = decoded.n.len();
            let dmp1 = compute_rsa_crt_exponent(&decoded.d, &decoded.p, precision_bytes)?;
            let dmq1 = compute_rsa_crt_exponent(&decoded.d, &decoded.q, precision_bytes)?;
            let comp = RsaPrivateComponents {
                n: decoded.n,
                e: decoded.e,
                d: decoded.d,
                p: decoded.p,
                q: decoded.q,
                dmp1,
                dmq1,
                iqmp: decoded.iqmp,
            };
            Self::from_components_sync(comp)
        })
        .await
        .map_err(|e| e.into_error(strand))
    }

    pub(crate) fn bits(&self) -> u32 {
        self.bits
    }

    pub(crate) fn pkcs8_der(&self) -> &[u8] {
        &self.pkcs8_der
    }

    pub(crate) fn spki_der(&self) -> &[u8] {
        &self.spki_der
    }

    pub(crate) fn public_key<'v, 's>(
        &self,
        _strand: &mut Strand<'v, 's>,
    ) -> Result<'v, 's, InnerPublicKey> {
        Ok(InnerPublicKey {
            key: self.public_key.clone(),
            spki_der: self.spki_der.clone(),
            n: self.n.clone(),
            bits: self.bits,
        })
    }

    pub(crate) fn sign_bytes(
        &self,
        message: &[u8],
        scheme: SignatureScheme,
        hash: HashAlgorithm,
    ) -> BackendResult<Vec<u8>> {
        let alg = sec_algorithm(scheme, hash);
        self.private_key
            .create_signature(alg, message)
            .map_err(|e| BackendError::runtime(format!("failed to sign RSA message: {e}")))
    }
}
