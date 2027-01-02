use dolang::runtime::{Result, Strand, Value};
use js_sys::{Object, Reflect, Uint8Array};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{CryptoKey, CryptoKeyPair, SubtleCrypto};
use zeroize::Zeroizing;

use super::{ZeroizingJsBytes, js_err, key_usages, message_to_u8_array, subtle_crypto};
use crate::crypto::{
    key_format::{
        DecodedRsaOpenSshPrivate, RsaPrivateComponents, RsaPublicComponents, cmp_unsigned_be,
        compute_rsa_crt_exponent, decode_rsa_spki, encode_rsa_pkcs8, encode_rsa_spki,
        validate_rsa_private_math, validate_rsa_public,
    },
    rsa::{HashAlgorithm, SignatureScheme},
};

fn scheme_name(scheme: SignatureScheme) -> &'static str {
    match scheme {
        SignatureScheme::Pkcs1V15 => "RSASSA-PKCS1-v1_5",
        SignatureScheme::Pss => "RSA-PSS",
    }
}

fn hash_name(hash: HashAlgorithm) -> &'static str {
    match hash {
        HashAlgorithm::Sha256 => "SHA-256",
        HashAlgorithm::Sha384 => "SHA-384",
        HashAlgorithm::Sha512 => "SHA-512",
    }
}

fn rsa_import_alg<'v, 's>(
    strand: &mut Strand<'v, 's>,
    scheme: SignatureScheme,
    hash: HashAlgorithm,
) -> Result<'v, 's, Object> {
    let alg = Object::new();
    Reflect::set(
        &alg,
        &JsValue::from_str("name"),
        &JsValue::from_str(scheme_name(scheme)),
    )
    .map_err(|e| js_err(strand, e, "failed to construct RSA algorithm"))?;
    Reflect::set(
        &alg,
        &JsValue::from_str("hash"),
        &JsValue::from_str(hash_name(hash)),
    )
    .map_err(|e| js_err(strand, e, "failed to construct RSA algorithm"))?;
    Ok(alg)
}

fn rsa_sign_params<'v, 's>(
    strand: &mut Strand<'v, 's>,
    scheme: SignatureScheme,
    hash: HashAlgorithm,
) -> Result<'v, 's, Object> {
    let params = Object::new();
    Reflect::set(
        &params,
        &JsValue::from_str("name"),
        &JsValue::from_str(scheme_name(scheme)),
    )
    .map_err(|e| js_err(strand, e, "failed to construct RSA parameters"))?;
    if scheme == SignatureScheme::Pss {
        Reflect::set(
            &params,
            &JsValue::from_str("saltLength"),
            &JsValue::from_f64(hash.digest_len() as f64),
        )
        .map_err(|e| js_err(strand, e, "failed to construct RSA-PSS parameters"))?;
    }
    Ok(params)
}

async fn import_public_key<'v, 's>(
    strand: &mut Strand<'v, 's>,
    subtle: &SubtleCrypto,
    spki_der: &[u8],
    scheme: SignatureScheme,
    hash: HashAlgorithm,
) -> Result<'v, 's, CryptoKey> {
    let alg = rsa_import_alg(strand, scheme, hash)?;
    let der_js = Uint8Array::from(spki_der);
    let usages = key_usages(&["verify"]);
    let promise = subtle
        .import_key_with_object("spki", &der_js, &alg, true, &usages)
        .map_err(|e| js_err(strand, e, "invalid RSA public key"))?;
    Ok(JsFuture::from(promise)
        .await
        .map_err(|e| js_err(strand, e, "invalid RSA public key"))?
        .unchecked_into::<CryptoKey>())
}

async fn import_private_key<'v, 's>(
    strand: &mut Strand<'v, 's>,
    subtle: &SubtleCrypto,
    pkcs8_der: &[u8],
    scheme: SignatureScheme,
    hash: HashAlgorithm,
) -> Result<'v, 's, CryptoKey> {
    let alg = rsa_import_alg(strand, scheme, hash)?;
    let der_js = ZeroizingJsBytes::from_slice(pkcs8_der);
    let usages = key_usages(&["sign"]);
    let promise = subtle
        .import_key_with_object("pkcs8", &der_js, &alg, false, &usages)
        .map_err(|e| js_err(strand, e, "invalid RSA private key"))?;
    Ok(JsFuture::from(promise)
        .await
        .map_err(|e| js_err(strand, e, "invalid RSA private key"))?
        .unchecked_into::<CryptoKey>())
}

pub(crate) struct InnerPublicKey {
    spki_der: Vec<u8>,
    n: Vec<u8>,
    bits: u32,
}

pub(crate) struct InnerPrivateKey {
    pkcs8_der: Zeroizing<Vec<u8>>,
    spki_der: Vec<u8>,
    n: Vec<u8>,
    bits: u32,
}

impl InnerPublicKey {
    pub(crate) async fn from_components<'v, 's>(
        strand: &mut Strand<'v, 's>,
        comp: RsaPublicComponents,
    ) -> Result<'v, 's, Self> {
        let bits = validate_rsa_public(&comp.n, &comp.e).map_err(|e| e.into_error(strand))?;
        let spki_der = encode_rsa_spki(&comp.n, &comp.e);
        // Validate eagerly through SubtleCrypto so malformed keys fail at construction time.
        let subtle = subtle_crypto(strand)?;
        let _ = import_public_key(
            strand,
            &subtle,
            &spki_der,
            SignatureScheme::Pkcs1V15,
            HashAlgorithm::Sha256,
        )
        .await?;
        Ok(Self {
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

    pub(crate) async fn verify<'v, 's>(
        &self,
        strand: &mut Strand<'v, 's>,
        message: &Value<'v>,
        signature: &[u8],
        scheme: SignatureScheme,
        hash: HashAlgorithm,
    ) -> Result<'v, 's, bool> {
        let msg = message_to_u8_array(strand, message)?;
        self.verify_u8_array(strand, &msg, signature, scheme, hash)
            .await
    }

    pub(crate) async fn verify_bytes<'v, 's>(
        &self,
        strand: &mut Strand<'v, 's>,
        message: &[u8],
        signature: &[u8],
        scheme: SignatureScheme,
        hash: HashAlgorithm,
    ) -> Result<'v, 's, bool> {
        let msg = Uint8Array::from(message);
        self.verify_u8_array(strand, &msg, signature, scheme, hash)
            .await
    }

    async fn verify_u8_array<'v, 's>(
        &self,
        strand: &mut Strand<'v, 's>,
        msg: &Uint8Array,
        signature: &[u8],
        scheme: SignatureScheme,
        hash: HashAlgorithm,
    ) -> Result<'v, 's, bool> {
        if cmp_unsigned_be(signature, &self.n) != std::cmp::Ordering::Less {
            return Ok(false);
        }
        let subtle = subtle_crypto(strand)?;
        let key = import_public_key(strand, &subtle, &self.spki_der, scheme, hash).await?;
        let params = rsa_sign_params(strand, scheme, hash)?;
        let sig = Uint8Array::from(signature);
        let promise = subtle
            .verify_with_object_and_js_u8_array_and_js_u8_array(&params, &key, &sig, msg)
            .map_err(|e| js_err(strand, e, "failed to verify RSA signature"))?;
        let valid = JsFuture::from(promise)
            .await
            .map_err(|e| js_err(strand, e, "failed to verify RSA signature"))?;
        Ok(valid.as_bool().unwrap_or(false))
    }
}

impl InnerPrivateKey {
    pub(crate) async fn generate<'v, 's>(
        strand: &mut Strand<'v, 's>,
        bits: u32,
    ) -> Result<'v, 's, Self> {
        let subtle = subtle_crypto(strand)?;
        let alg = Object::new();
        Reflect::set(
            &alg,
            &JsValue::from_str("name"),
            &JsValue::from_str("RSASSA-PKCS1-v1_5"),
        )
        .map_err(|e| js_err(strand, e, "failed to construct RSA algorithm"))?;
        Reflect::set(
            &alg,
            &JsValue::from_str("modulusLength"),
            &JsValue::from_f64(bits as f64),
        )
        .map_err(|e| js_err(strand, e, "failed to construct RSA algorithm"))?;
        let pub_exp = Uint8Array::from([0x01u8, 0x00, 0x01].as_slice());
        Reflect::set(&alg, &JsValue::from_str("publicExponent"), &pub_exp)
            .map_err(|e| js_err(strand, e, "failed to construct RSA algorithm"))?;
        Reflect::set(
            &alg,
            &JsValue::from_str("hash"),
            &JsValue::from_str("SHA-256"),
        )
        .map_err(|e| js_err(strand, e, "failed to construct RSA algorithm"))?;

        let usages = key_usages(&["sign", "verify"]);
        let promise = subtle
            .generate_key_with_object(&alg, true, &usages)
            .map_err(|e| js_err(strand, e, "failed to generate RSA key"))?;
        let pair = JsFuture::from(promise)
            .await
            .map_err(|e| js_err(strand, e, "failed to generate RSA key"))?
            .unchecked_into::<CryptoKeyPair>();

        let pub_promise = subtle
            .export_key("spki", &pair.get_public_key())
            .map_err(|e| js_err(strand, e, "failed to export RSA public key"))?;
        let pub_buf = JsFuture::from(pub_promise)
            .await
            .map_err(|e| js_err(strand, e, "failed to export RSA public key"))?;
        let pub_js = Uint8Array::new(&pub_buf);
        let spki_der = pub_js.to_vec();

        let priv_promise = subtle
            .export_key("pkcs8", &pair.get_private_key())
            .map_err(|e| js_err(strand, e, "failed to export RSA private key"))?;
        let priv_buf = JsFuture::from(priv_promise)
            .await
            .map_err(|e| js_err(strand, e, "failed to export RSA private key"))?;
        let priv_js = ZeroizingJsBytes::from_buffer(&priv_buf);
        let mut pkcs8_der = Zeroizing::new(vec![0u8; priv_js.length() as usize]);
        priv_js.copy_to(&mut pkcs8_der);

        let pub_comp = decode_rsa_spki(&spki_der).map_err(|e| e.into_error(strand))?;
        let actual_bits =
            validate_rsa_public(&pub_comp.n, &pub_comp.e).map_err(|e| e.into_error(strand))?;
        Ok(Self {
            pkcs8_der,
            spki_der,
            n: pub_comp.n,
            bits: actual_bits,
        })
    }

    pub(crate) async fn from_components<'v, 's>(
        strand: &mut Strand<'v, 's>,
        comp: RsaPrivateComponents,
    ) -> Result<'v, 's, Self> {
        let bits = validate_rsa_public(&comp.n, &comp.e).map_err(|e| e.into_error(strand))?;
        validate_rsa_private_math(&comp).map_err(|e| e.into_error(strand))?;
        let spki_der = encode_rsa_spki(&comp.n, &comp.e);
        let pkcs8_der = encode_rsa_pkcs8(&comp);
        // Validate eagerly through SubtleCrypto so inconsistent CRT parameters fail at import time.
        let subtle = subtle_crypto(strand)?;
        let _ = import_private_key(
            strand,
            &subtle,
            &pkcs8_der,
            SignatureScheme::Pkcs1V15,
            HashAlgorithm::Sha256,
        )
        .await?;
        Ok(Self {
            pkcs8_der,
            spki_der,
            n: comp.n.to_vec(),
            bits,
        })
    }

    pub(crate) async fn from_openssh<'v, 's>(
        strand: &mut Strand<'v, 's>,
        decoded: DecodedRsaOpenSshPrivate,
    ) -> Result<'v, 's, Self> {
        let precision_bytes = decoded.n.len();
        let dmp1 = compute_rsa_crt_exponent(&decoded.d, &decoded.p, precision_bytes)
            .map_err(|e| e.into_error(strand))?;
        let dmq1 = compute_rsa_crt_exponent(&decoded.d, &decoded.q, precision_bytes)
            .map_err(|e| e.into_error(strand))?;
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
        Self::from_components(strand, comp).await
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
            spki_der: self.spki_der.clone(),
            n: self.n.clone(),
            bits: self.bits,
        })
    }

    pub(crate) async fn sign<'v, 's>(
        &self,
        strand: &mut Strand<'v, 's>,
        message: &Value<'v>,
        scheme: SignatureScheme,
        hash: HashAlgorithm,
    ) -> Result<'v, 's, Vec<u8>> {
        let msg = message_to_u8_array(strand, message)?;
        self.sign_u8_array(strand, &msg, scheme, hash).await
    }

    pub(crate) async fn sign_bytes<'v, 's>(
        &self,
        strand: &mut Strand<'v, 's>,
        message: &[u8],
        scheme: SignatureScheme,
        hash: HashAlgorithm,
    ) -> Result<'v, 's, Vec<u8>> {
        let msg = Uint8Array::from(message);
        self.sign_u8_array(strand, &msg, scheme, hash).await
    }

    async fn sign_u8_array<'v, 's>(
        &self,
        strand: &mut Strand<'v, 's>,
        msg: &Uint8Array,
        scheme: SignatureScheme,
        hash: HashAlgorithm,
    ) -> Result<'v, 's, Vec<u8>> {
        let subtle = subtle_crypto(strand)?;
        let key = import_private_key(strand, &subtle, &self.pkcs8_der, scheme, hash).await?;
        let params = rsa_sign_params(strand, scheme, hash)?;
        let promise = subtle
            .sign_with_object_and_js_u8_array(&params, &key, msg)
            .map_err(|e| js_err(strand, e, "failed to sign RSA message"))?;
        let sig_buf = JsFuture::from(promise)
            .await
            .map_err(|e| js_err(strand, e, "failed to sign RSA message"))?;
        Ok(Uint8Array::new(&sig_buf).to_vec())
    }
}
