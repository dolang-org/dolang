use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD as B64URL};
use dolang::runtime::{Error, Result, Strand, Value};
use js_sys::{Object, Reflect, Uint8Array};
use subtle::ConstantTimeEq;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{CryptoKey, CryptoKeyPair, SubtleCrypto};
use zeroize::{Zeroize, Zeroizing};

use super::{js_err, key_usages, message_to_u8_array, subtle_crypto};
use crate::crypto::{
    key_format::{
        P256_COMPRESSED_POINT_LEN, P256_POINT_LEN, P256_SCALAR_LEN, P256_SIG_LEN,
        is_valid_p256_scalar,
    },
    p256_util,
};

pub(crate) struct InnerPublicKey {
    key: CryptoKey,
    bytes: [u8; P256_POINT_LEN],
}

pub(crate) struct InnerPrivateKey {
    private_key: CryptoKey,
    public_key: CryptoKey,
    scalar: [u8; P256_SCALAR_LEN],
    public_bytes: [u8; P256_POINT_LEN],
}

impl Drop for InnerPrivateKey {
    fn drop(&mut self) {
        self.scalar.zeroize();
    }
}

fn ec_key_alg<'v, 's>(strand: &mut Strand<'v, 's>, name: &str) -> Result<'v, 's, Object> {
    let alg = Object::new();
    Reflect::set(&alg, &JsValue::from_str("name"), &JsValue::from_str(name))
        .map_err(|e| js_err(strand, e, "failed to construct P-256 algorithm"))?;
    Reflect::set(
        &alg,
        &JsValue::from_str("namedCurve"),
        &JsValue::from_str("P-256"),
    )
    .map_err(|e| js_err(strand, e, "failed to construct P-256 algorithm"))?;
    Ok(alg)
}

fn ecdsa_sign_params<'v, 's>(strand: &mut Strand<'v, 's>) -> Result<'v, 's, Object> {
    let params = Object::new();
    Reflect::set(
        &params,
        &JsValue::from_str("name"),
        &JsValue::from_str("ECDSA"),
    )
    .map_err(|e| js_err(strand, e, "failed to construct ECDSA parameters"))?;
    let hash = Object::new();
    Reflect::set(
        &hash,
        &JsValue::from_str("name"),
        &JsValue::from_str("SHA-256"),
    )
    .map_err(|e| js_err(strand, e, "failed to construct ECDSA parameters"))?;
    Reflect::set(&params, &JsValue::from_str("hash"), &hash)
        .map_err(|e| js_err(strand, e, "failed to construct ECDSA parameters"))?;
    Ok(params)
}

fn normalize_public_bytes<'v, 's>(
    strand: &mut Strand<'v, 's>,
    bytes: &[u8],
) -> Result<'v, 's, [u8; P256_POINT_LEN]> {
    match (bytes.len(), bytes.first().copied()) {
        (P256_POINT_LEN, Some(0x04)) | (P256_COMPRESSED_POINT_LEN, Some(0x02 | 0x03)) => {
            p256_util::normalize_public_key(bytes)
                .ok_or_else(|| Error::data(strand, "invalid P-256 public key"))
        }
        _ => Err(Error::data(
            strand,
            "P-256 public key must be a 65-byte uncompressed (0x04) or 33-byte compressed (0x02/0x03) SEC1 point",
        )),
    }
}

fn build_jwk_private<'v, 's>(
    strand: &mut Strand<'v, 's>,
    pub_bytes: &[u8; P256_POINT_LEN],
    scalar: &[u8; P256_SCALAR_LEN],
) -> Result<'v, 's, Object> {
    let jwk = Object::new();
    let x = B64URL.encode(&pub_bytes[1..33]);
    let y = B64URL.encode(&pub_bytes[33..65]);
    let d = Zeroizing::new(B64URL.encode(scalar));
    Reflect::set(&jwk, &JsValue::from_str("kty"), &JsValue::from_str("EC"))
        .map_err(|e| js_err(strand, e, "failed to construct P-256 JWK"))?;
    Reflect::set(&jwk, &JsValue::from_str("crv"), &JsValue::from_str("P-256"))
        .map_err(|e| js_err(strand, e, "failed to construct P-256 JWK"))?;
    Reflect::set(&jwk, &JsValue::from_str("x"), &JsValue::from_str(&x))
        .map_err(|e| js_err(strand, e, "failed to construct P-256 JWK"))?;
    Reflect::set(&jwk, &JsValue::from_str("y"), &JsValue::from_str(&y))
        .map_err(|e| js_err(strand, e, "failed to construct P-256 JWK"))?;
    Reflect::set(&jwk, &JsValue::from_str("d"), &JsValue::from_str(&d))
        .map_err(|e| js_err(strand, e, "failed to construct P-256 JWK"))?;
    Reflect::set(&jwk, &JsValue::from_str("ext"), &JsValue::from_bool(true))
        .map_err(|e| js_err(strand, e, "failed to construct P-256 JWK"))?;
    Ok(jwk)
}

async fn import_ecdsa_public<'v, 's>(
    strand: &mut Strand<'v, 's>,
    subtle: &SubtleCrypto,
    canonical: &[u8; P256_POINT_LEN],
) -> Result<'v, 's, CryptoKey> {
    let alg = ec_key_alg(strand, "ECDSA")?;
    let raw = Uint8Array::from(canonical.as_slice());
    let usages = key_usages(&["verify"]);
    let promise = subtle
        .import_key_with_object("raw", &raw, &alg, true, &usages)
        .map_err(|e| js_err(strand, e, "invalid P-256 public key"))?;
    Ok(JsFuture::from(promise)
        .await
        .map_err(|e| js_err(strand, e, "invalid P-256 public key"))?
        .unchecked_into::<CryptoKey>())
}

async fn import_jwk_private<'v, 's>(
    strand: &mut Strand<'v, 's>,
    subtle: &SubtleCrypto,
    alg_name: &str,
    pub_bytes: &[u8; P256_POINT_LEN],
    scalar: &[u8; P256_SCALAR_LEN],
    usages: &[&str],
) -> Result<'v, 's, CryptoKey> {
    let alg = ec_key_alg(strand, alg_name)?;
    let jwk = build_jwk_private(strand, pub_bytes, scalar)?;
    let usages_js = key_usages(usages);
    let res = match subtle.import_key_with_object("jwk", &jwk, &alg, false, &usages_js) {
        Ok(p) => JsFuture::from(p).await,
        Err(e) => Err(e),
    };
    let _ = Reflect::set(&jwk, &JsValue::from_str("d"), &JsValue::UNDEFINED);
    Ok(res
        .map_err(|e| js_err(strand, e, "invalid P-256 private key"))?
        .unchecked_into::<CryptoKey>())
}

impl InnerPublicKey {
    pub(crate) async fn from_bytes<'v, 's>(
        strand: &mut Strand<'v, 's>,
        bytes: &[u8],
    ) -> Result<'v, 's, Self> {
        let canonical = normalize_public_bytes(strand, bytes)?;
        let subtle = subtle_crypto(strand)?;
        let key = import_ecdsa_public(strand, &subtle, &canonical).await?;
        Ok(Self {
            key,
            bytes: canonical,
        })
    }

    pub(crate) fn as_bytes(&self) -> &[u8; P256_POINT_LEN] {
        &self.bytes
    }

    pub(crate) async fn verify<'v, 's>(
        &self,
        strand: &mut Strand<'v, 's>,
        message: &Value<'v>,
        signature: [u8; P256_SIG_LEN],
    ) -> Result<'v, 's, bool> {
        let msg = message_to_u8_array(strand, message)?;
        let subtle = subtle_crypto(strand)?;
        let params = ecdsa_sign_params(strand)?;
        let sig = Uint8Array::from(signature.as_slice());
        let promise = subtle
            .verify_with_object_and_js_u8_array_and_js_u8_array(&params, &self.key, &sig, &msg)
            .map_err(|e| js_err(strand, e, "failed to verify P-256 signature"))?;
        let valid = JsFuture::from(promise)
            .await
            .map_err(|e| js_err(strand, e, "failed to verify P-256 signature"))?;
        Ok(valid.as_bool().unwrap_or(false))
    }
}

impl InnerPrivateKey {
    pub(crate) async fn from_scalar<'v, 's>(
        strand: &mut Strand<'v, 's>,
        scalar: &mut [u8; P256_SCALAR_LEN],
        expected_pub: Option<[u8; P256_POINT_LEN]>,
    ) -> Result<'v, 's, Self> {
        if !is_valid_p256_scalar(scalar) {
            scalar.zeroize();
            return Err(Error::data(
                strand,
                "P-256 private scalar is out of range (must satisfy 1 <= d < n)",
            ));
        }
        let derived_pub = match p256_util::public_key_from_scalar(scalar) {
            Some(p) => p,
            None => {
                scalar.zeroize();
                return Err(Error::data(strand, "invalid P-256 private scalar"));
            }
        };
        if let Some(expected) = expected_pub
            && !bool::from(derived_pub.ct_eq(&expected))
        {
            scalar.zeroize();
            return Err(Error::data(
                strand,
                "public key in encoded private key does not match private scalar",
            ));
        }
        let subtle = subtle_crypto(strand)?;
        let private_key =
            import_jwk_private(strand, &subtle, "ECDSA", &derived_pub, scalar, &["sign"])
                .await
                .inspect_err(|_| scalar.zeroize())?;
        let public_key = import_ecdsa_public(strand, &subtle, &derived_pub)
            .await
            .inspect_err(|_| scalar.zeroize())?;
        let own_scalar = *scalar;
        scalar.zeroize();
        Ok(Self {
            private_key,
            public_key,
            scalar: own_scalar,
            public_bytes: derived_pub,
        })
    }

    pub(crate) async fn generate<'v, 's>(strand: &mut Strand<'v, 's>) -> Result<'v, 's, Self> {
        let subtle = subtle_crypto(strand)?;
        let alg = ec_key_alg(strand, "ECDSA")?;
        let usages = key_usages(&["sign", "verify"]);
        let promise = subtle
            .generate_key_with_object(&alg, true, &usages)
            .map_err(|e| js_err(strand, e, "failed to generate P-256 key"))?;
        let pair = JsFuture::from(promise)
            .await
            .map_err(|e| js_err(strand, e, "failed to generate P-256 key"))?
            .unchecked_into::<CryptoKeyPair>();
        let private_key = pair.get_private_key();
        let public_key = pair.get_public_key();

        let pub_promise = subtle
            .export_key("raw", &public_key)
            .map_err(|e| js_err(strand, e, "failed to export P-256 public key"))?;
        let pub_buf = JsFuture::from(pub_promise)
            .await
            .map_err(|e| js_err(strand, e, "failed to export P-256 public key"))?;
        let pub_js = Uint8Array::new(&pub_buf);
        if pub_js.length() != P256_POINT_LEN as u32 {
            return Err(Error::runtime(
                strand,
                "exported P-256 public key has unexpected length",
            ));
        }
        let mut public_bytes = [0u8; P256_POINT_LEN];
        pub_js.copy_to(&mut public_bytes);

        let priv_promise = subtle
            .export_key("jwk", &private_key)
            .map_err(|e| js_err(strand, e, "failed to export P-256 private key"))?;
        let jwk = JsFuture::from(priv_promise)
            .await
            .map_err(|e| js_err(strand, e, "failed to export P-256 private key"))?;
        let d_str = Zeroizing::new(
            Reflect::get(&jwk, &JsValue::from_str("d"))
                .map_err(|e| js_err(strand, e, "failed to read JWK d field"))?
                .as_string()
                .ok_or_else(|| Error::runtime(strand, "exported P-256 JWK is missing d field"))?,
        );
        let _ = Reflect::set(&jwk, &JsValue::from_str("d"), &JsValue::UNDEFINED);
        let mut scalar = [0u8; P256_SCALAR_LEN];
        let mut decoded = Zeroizing::new(Vec::with_capacity(P256_SCALAR_LEN));
        B64URL
            .decode_vec(&*d_str, &mut decoded)
            .map_err(|_| Error::runtime(strand, "exported P-256 JWK has invalid d field"))?;
        if decoded.len() != P256_SCALAR_LEN {
            return Err(Error::runtime(
                strand,
                "exported P-256 private key has unexpected length",
            ));
        }
        scalar.copy_from_slice(&decoded);

        Ok(Self {
            private_key,
            public_key,
            scalar,
            public_bytes,
        })
    }

    pub(crate) fn public_key(&self) -> InnerPublicKey {
        InnerPublicKey {
            key: self.public_key.clone(),
            bytes: self.public_bytes,
        }
    }

    pub(crate) fn public_key_bytes(&self) -> [u8; P256_POINT_LEN] {
        self.public_bytes
    }

    pub(crate) fn as_bytes(&self) -> &[u8; P256_SCALAR_LEN] {
        &self.scalar
    }

    pub(crate) async fn sign<'v, 's>(
        &self,
        strand: &mut Strand<'v, 's>,
        message: &Value<'v>,
    ) -> Result<'v, 's, [u8; P256_SIG_LEN]> {
        let subtle = subtle_crypto(strand)?;
        let params = ecdsa_sign_params(strand)?;
        let msg = message_to_u8_array(strand, message)?;
        let promise = subtle
            .sign_with_object_and_js_u8_array(&params, &self.private_key, &msg)
            .map_err(|e| js_err(strand, e, "failed to sign message"))?;
        let sig_buf = JsFuture::from(promise)
            .await
            .map_err(|e| js_err(strand, e, "failed to sign message"))?;
        let sig_js = Uint8Array::new(&sig_buf);
        if sig_js.length() != P256_SIG_LEN as u32 {
            return Err(Error::runtime(
                strand,
                "P-256 signature has unexpected length",
            ));
        }
        let mut sig = [0u8; P256_SIG_LEN];
        sig_js.copy_to(&mut sig);
        Ok(sig)
    }

    pub(crate) async fn shared_secret<'v, 's>(
        &self,
        strand: &mut Strand<'v, 's>,
        peer: &InnerPublicKey,
    ) -> Result<'v, 's, Zeroizing<[u8; P256_SCALAR_LEN]>> {
        let subtle = subtle_crypto(strand)?;
        let priv_ecdh = import_jwk_private(
            strand,
            &subtle,
            "ECDH",
            &self.public_bytes,
            &self.scalar,
            &["deriveBits"],
        )
        .await?;
        let ecdh_alg = ec_key_alg(strand, "ECDH")?;
        let peer_raw = Uint8Array::from(peer.bytes.as_slice());
        let empty_usages = key_usages(&[]);
        let peer_promise = subtle
            .import_key_with_object("raw", &peer_raw, &ecdh_alg, false, &empty_usages)
            .map_err(|e| js_err(strand, e, "failed to import P-256 ECDH peer key"))?;
        let peer_ecdh = JsFuture::from(peer_promise)
            .await
            .map_err(|e| js_err(strand, e, "failed to import P-256 ECDH peer key"))?
            .unchecked_into::<CryptoKey>();

        let params = Object::new();
        Reflect::set(
            &params,
            &JsValue::from_str("name"),
            &JsValue::from_str("ECDH"),
        )
        .map_err(|e| js_err(strand, e, "failed to construct ECDH parameters"))?;
        Reflect::set(&params, &JsValue::from_str("public"), &peer_ecdh)
            .map_err(|e| js_err(strand, e, "failed to construct ECDH parameters"))?;

        let promise = subtle
            .derive_bits_with_object(&params, &priv_ecdh, 256)
            .map_err(|e| js_err(strand, e, "failed to derive P-256 shared secret"))?;
        let buf = JsFuture::from(promise)
            .await
            .map_err(|e| js_err(strand, e, "failed to derive P-256 shared secret"))?;
        let out_js = Uint8Array::new(&buf);
        if out_js.length() != P256_SCALAR_LEN as u32 {
            out_js.fill(0, 0, out_js.length());
            return Err(Error::runtime(
                strand,
                "P-256 ECDH shared secret has unexpected length",
            ));
        }
        let mut out = Zeroizing::new([0u8; P256_SCALAR_LEN]);
        out_js.copy_to(&mut *out);
        out_js.fill(0, 0, P256_SCALAR_LEN as u32);
        Ok(out)
    }
}
