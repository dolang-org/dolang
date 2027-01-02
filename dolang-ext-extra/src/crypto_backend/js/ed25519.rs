use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD as B64URL};
use dolang::runtime::{Error, Result, Strand, Value};
use js_sys::{Reflect, Uint8Array};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{CryptoKey, CryptoKeyPair};
use zeroize::{Zeroize, Zeroizing};

use super::{ZeroizingJsBytes, js_err, key_usages, message_to_u8_array, subtle_crypto};
use crate::crypto::key_format::{decode_ed25519_pkcs8, encode_ed25519_pkcs8};

const ALGORITHM: &str = "Ed25519";

pub(crate) struct InnerPublicKey {
    key: CryptoKey,
    bytes: [u8; 32],
}

pub(crate) struct InnerPrivateKey {
    private_key: CryptoKey,
    public_key: CryptoKey,
    // Kept alongside `CryptoKey` because `Object::eq` and `Object::hash` are
    // synchronous while `SubtleCrypto.exportKey` is async.
    seed: [u8; 32],
    public_bytes: [u8; 32],
}

impl Drop for InnerPrivateKey {
    fn drop(&mut self) {
        self.seed.zeroize();
    }
}

fn decode_base64url_32(input: &str) -> Option<[u8; 32]> {
    let mut out = [0u8; 32];
    let n = B64URL.decode_slice(input, &mut out).ok()?;
    (n == 32).then_some(out)
}

impl InnerPublicKey {
    pub(crate) async fn from_bytes<'v, 's>(
        strand: &mut Strand<'v, 's>,
        bytes: [u8; 32],
    ) -> Result<'v, 's, Self> {
        let subtle = subtle_crypto(strand)?;
        let raw = Uint8Array::from(bytes.as_slice());
        let usages = key_usages(&["verify"]);
        let promise = subtle
            .import_key_with_str("raw", &raw, ALGORITHM, true, &usages)
            .map_err(|e| js_err(strand, e, "invalid Ed25519 public key"))?;
        let key = JsFuture::from(promise)
            .await
            .map_err(|e| js_err(strand, e, "invalid Ed25519 public key"))?
            .unchecked_into::<CryptoKey>();
        Ok(Self { key, bytes })
    }

    pub(crate) fn as_bytes(&self) -> &[u8; 32] {
        &self.bytes
    }

    pub(crate) async fn verify<'v, 's>(
        &self,
        strand: &mut Strand<'v, 's>,
        message: &Value<'v>,
        signature: [u8; 64],
    ) -> Result<'v, 's, bool> {
        let msg = message_to_u8_array(strand, message)?;
        self.verify_u8_array(strand, &msg, signature).await
    }

    pub(crate) async fn verify_bytes<'v, 's>(
        &self,
        strand: &mut Strand<'v, 's>,
        message: &[u8],
        signature: [u8; 64],
    ) -> Result<'v, 's, bool> {
        let msg = Uint8Array::from(message);
        self.verify_u8_array(strand, &msg, signature).await
    }

    async fn verify_u8_array<'v, 's>(
        &self,
        strand: &mut Strand<'v, 's>,
        msg: &Uint8Array,
        signature: [u8; 64],
    ) -> Result<'v, 's, bool> {
        let subtle = subtle_crypto(strand)?;
        let sig = Uint8Array::from(signature.as_slice());
        let promise = subtle
            .verify_with_str_and_js_u8_array_and_js_u8_array(ALGORITHM, &self.key, &sig, msg)
            .map_err(|e| js_err(strand, e, "failed to verify Ed25519 signature"))?;
        let valid = JsFuture::from(promise)
            .await
            .map_err(|e| js_err(strand, e, "failed to verify Ed25519 signature"))?;
        Ok(valid.as_bool().unwrap_or(false))
    }
}

impl InnerPrivateKey {
    pub(crate) async fn from_seed<'v, 's>(
        strand: &mut Strand<'v, 's>,
        seed: &mut [u8; 32],
    ) -> Result<'v, 's, Self> {
        let own_seed = Zeroizing::new(*seed);
        seed.zeroize();
        let subtle = subtle_crypto(strand)?;

        let pkcs8 = encode_ed25519_pkcs8(&own_seed);
        let pkcs8_js = ZeroizingJsBytes::from_slice(pkcs8.as_slice());

        let usages = key_usages(&["sign"]);
        // Extractable so we can derive the public key via JWK export (`x`).
        let import_promise = subtle
            .import_key_with_str("pkcs8", &pkcs8_js, ALGORITHM, true, &usages)
            .map_err(|e| js_err(strand, e, "invalid Ed25519 private key"))?;
        let private_key = JsFuture::from(import_promise)
            .await
            .map_err(|e| js_err(strand, e, "invalid Ed25519 private key"))?
            .unchecked_into::<CryptoKey>();
        drop(pkcs8_js);

        let jwk_promise = subtle
            .export_key("jwk", &private_key)
            .map_err(|e| js_err(strand, e, "failed to export Ed25519 public key"))?;
        let jwk = JsFuture::from(jwk_promise)
            .await
            .map_err(|e| js_err(strand, e, "failed to export Ed25519 public key"))?;
        // Unlink the private scalar field immediately before reading `x`.
        let _ = Reflect::set(&jwk, &JsValue::from_str("d"), &JsValue::UNDEFINED);
        let x = Reflect::get(&jwk, &JsValue::from_str("x"))
            .map_err(|e| js_err(strand, e, "failed to read JWK x field"))?
            .as_string()
            .ok_or_else(|| Error::runtime(strand, "exported Ed25519 JWK is missing x field"))?;
        let public_bytes = decode_base64url_32(&x)
            .ok_or_else(|| Error::runtime(strand, "exported Ed25519 JWK has invalid x field"))?;

        let public_key = InnerPublicKey::from_bytes(strand, public_bytes).await?.key;
        Ok(Self {
            private_key,
            public_key,
            seed: *own_seed,
            public_bytes,
        })
    }

    pub(crate) async fn generate<'v, 's>(strand: &mut Strand<'v, 's>) -> Result<'v, 's, Self> {
        let subtle = subtle_crypto(strand)?;
        let usages = key_usages(&["sign", "verify"]);
        let promise = subtle
            .generate_key_with_str(ALGORITHM, true, &usages)
            .map_err(|e| js_err(strand, e, "failed to generate key"))?;
        let pair = JsFuture::from(promise)
            .await
            .map_err(|e| js_err(strand, e, "failed to generate key"))?
            .unchecked_into::<CryptoKeyPair>();
        let private_key = pair.get_private_key();
        let public_key = pair.get_public_key();

        let pub_promise = subtle
            .export_key("raw", &public_key)
            .map_err(|e| js_err(strand, e, "failed to export Ed25519 public key"))?;
        let pub_buf = JsFuture::from(pub_promise)
            .await
            .map_err(|e| js_err(strand, e, "failed to export Ed25519 public key"))?;
        let pub_js = Uint8Array::new(&pub_buf);
        if pub_js.length() != 32 {
            return Err(Error::runtime(
                strand,
                "exported Ed25519 public key has unexpected length",
            ));
        }
        let mut public_bytes = [0u8; 32];
        pub_js.copy_to(&mut public_bytes);

        let priv_promise = subtle
            .export_key("pkcs8", &private_key)
            .map_err(|e| js_err(strand, e, "failed to export Ed25519 private key"))?;
        let priv_buf = JsFuture::from(priv_promise)
            .await
            .map_err(|e| js_err(strand, e, "failed to export Ed25519 private key"))?;
        let priv_js = ZeroizingJsBytes::from_buffer(&priv_buf);
        let mut pkcs8 = Zeroizing::new(vec![0u8; priv_js.length() as usize]);
        priv_js.copy_to(&mut pkcs8);
        let decoded = decode_ed25519_pkcs8(&pkcs8).map_err(|e| e.into_error(strand))?;

        Ok(Self {
            private_key,
            public_key,
            seed: *decoded.seed,
            public_bytes,
        })
    }

    pub(crate) fn public_key(&self) -> InnerPublicKey {
        InnerPublicKey {
            key: self.public_key.clone(),
            bytes: self.public_bytes,
        }
    }

    pub(crate) fn public_key_bytes(&self) -> [u8; 32] {
        self.public_bytes
    }

    pub(crate) fn as_bytes(&self) -> &[u8; 32] {
        &self.seed
    }

    pub(crate) async fn sign<'v, 's>(
        &self,
        strand: &mut Strand<'v, 's>,
        message: &Value<'v>,
    ) -> Result<'v, 's, [u8; 64]> {
        let msg = message_to_u8_array(strand, message)?;
        self.sign_u8_array(strand, &msg).await
    }

    pub(crate) async fn sign_bytes<'v, 's>(
        &self,
        strand: &mut Strand<'v, 's>,
        message: &[u8],
    ) -> Result<'v, 's, [u8; 64]> {
        let msg = Uint8Array::from(message);
        self.sign_u8_array(strand, &msg).await
    }

    async fn sign_u8_array<'v, 's>(
        &self,
        strand: &mut Strand<'v, 's>,
        msg: &Uint8Array,
    ) -> Result<'v, 's, [u8; 64]> {
        let subtle = subtle_crypto(strand)?;
        let promise = subtle
            .sign_with_str_and_js_u8_array(ALGORITHM, &self.private_key, msg)
            .map_err(|e| js_err(strand, e, "failed to sign message"))?;
        let sig_buf = JsFuture::from(promise)
            .await
            .map_err(|e| js_err(strand, e, "failed to sign message"))?;
        let sig_js = Uint8Array::new(&sig_buf);
        if sig_js.length() != 64 {
            return Err(Error::runtime(
                strand,
                "Ed25519 signature has unexpected length",
            ));
        }
        let mut sig = [0u8; 64];
        sig_js.copy_to(&mut sig);
        Ok(sig)
    }
}
