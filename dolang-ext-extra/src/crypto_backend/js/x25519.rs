use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD as B64URL};
use dolang::runtime::{Error, Result, Strand};
use js_sys::{Object, Reflect, Uint8Array};
use subtle::ConstantTimeEq;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{CryptoKey, CryptoKeyPair};
use zeroize::{Zeroize, Zeroizing};

use super::{ZeroizingJsBytes, js_err, key_usages, subtle_crypto};
use crate::crypto::key_format::{decode_x25519_pkcs8, encode_x25519_pkcs8};

const ALGORITHM: &str = "X25519";

pub(crate) struct InnerPublicKey {
    key: CryptoKey,
    bytes: [u8; 32],
}

pub(crate) struct InnerPrivateKey {
    private_key: CryptoKey,
    public_key: CryptoKey,
    raw: [u8; 32],
    public_bytes: [u8; 32],
}

impl Drop for InnerPrivateKey {
    fn drop(&mut self) {
        self.raw.zeroize();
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
        let usages = key_usages(&[]);
        let promise = subtle
            .import_key_with_str("raw", &raw, ALGORITHM, true, &usages)
            .map_err(|e| js_err(strand, e, "invalid X25519 public key"))?;
        let key = JsFuture::from(promise)
            .await
            .map_err(|e| js_err(strand, e, "invalid X25519 public key"))?
            .unchecked_into::<CryptoKey>();
        Ok(Self { key, bytes })
    }

    pub(crate) fn as_bytes(&self) -> &[u8; 32] {
        &self.bytes
    }
}

impl InnerPrivateKey {
    pub(crate) async fn from_bytes<'v, 's>(
        strand: &mut Strand<'v, 's>,
        raw: &mut [u8; 32],
    ) -> Result<'v, 's, Self> {
        let own_raw = Zeroizing::new(*raw);
        raw.zeroize();
        let subtle = subtle_crypto(strand)?;

        let pkcs8 = encode_x25519_pkcs8(&own_raw);
        let pkcs8_js = ZeroizingJsBytes::from_slice(pkcs8.as_slice());

        let usages = key_usages(&["deriveBits"]);
        let import_promise = subtle
            .import_key_with_str("pkcs8", &pkcs8_js, ALGORITHM, true, &usages)
            .map_err(|e| js_err(strand, e, "invalid X25519 private key"))?;
        let private_key = JsFuture::from(import_promise)
            .await
            .map_err(|e| js_err(strand, e, "invalid X25519 private key"))?
            .unchecked_into::<CryptoKey>();
        drop(pkcs8_js);

        let jwk_promise = subtle
            .export_key("jwk", &private_key)
            .map_err(|e| js_err(strand, e, "failed to export X25519 public key"))?;
        let jwk = JsFuture::from(jwk_promise)
            .await
            .map_err(|e| js_err(strand, e, "failed to export X25519 public key"))?;
        // Unlink the private scalar field immediately before reading `x`.
        let _ = Reflect::set(&jwk, &JsValue::from_str("d"), &JsValue::UNDEFINED);
        let x = Reflect::get(&jwk, &JsValue::from_str("x"))
            .map_err(|e| js_err(strand, e, "failed to read JWK x field"))?
            .as_string()
            .ok_or_else(|| Error::runtime(strand, "exported X25519 JWK is missing x field"))?;
        let public_bytes = decode_base64url_32(&x)
            .ok_or_else(|| Error::runtime(strand, "exported X25519 JWK has invalid x field"))?;

        let public_key = InnerPublicKey::from_bytes(strand, public_bytes).await?.key;
        Ok(Self {
            private_key,
            public_key,
            raw: *own_raw,
            public_bytes,
        })
    }

    pub(crate) async fn generate<'v, 's>(strand: &mut Strand<'v, 's>) -> Result<'v, 's, Self> {
        let subtle = subtle_crypto(strand)?;
        let usages = key_usages(&["deriveBits"]);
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
            .map_err(|e| js_err(strand, e, "failed to export X25519 public key"))?;
        let pub_buf = JsFuture::from(pub_promise)
            .await
            .map_err(|e| js_err(strand, e, "failed to export X25519 public key"))?;
        let pub_js = Uint8Array::new(&pub_buf);
        if pub_js.length() != 32 {
            return Err(Error::runtime(
                strand,
                "exported X25519 public key has unexpected length",
            ));
        }
        let mut public_bytes = [0u8; 32];
        pub_js.copy_to(&mut public_bytes);

        let priv_promise = subtle
            .export_key("pkcs8", &private_key)
            .map_err(|e| js_err(strand, e, "failed to export X25519 private key"))?;
        let priv_buf = JsFuture::from(priv_promise)
            .await
            .map_err(|e| js_err(strand, e, "failed to export X25519 private key"))?;
        let priv_js = ZeroizingJsBytes::from_buffer(&priv_buf);
        let mut pkcs8 = Zeroizing::new(vec![0u8; priv_js.length() as usize]);
        priv_js.copy_to(&mut pkcs8);
        let decoded = decode_x25519_pkcs8(&pkcs8).map_err(|e| e.into_error(strand))?;

        Ok(Self {
            private_key,
            public_key,
            raw: *decoded.seed,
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
        &self.raw
    }

    pub(crate) async fn shared_secret<'v, 's>(
        &self,
        strand: &mut Strand<'v, 's>,
        peer: &InnerPublicKey,
    ) -> Result<'v, 's, Zeroizing<[u8; 32]>> {
        let subtle = subtle_crypto(strand)?;
        let params = Object::new();
        Reflect::set(
            &params,
            &JsValue::from_str("name"),
            &JsValue::from_str(ALGORITHM),
        )
        .map_err(|e| js_err(strand, e, "failed to construct X25519 parameters"))?;
        Reflect::set(&params, &JsValue::from_str("public"), &peer.key)
            .map_err(|e| js_err(strand, e, "failed to construct X25519 parameters"))?;

        let promise = subtle
            .derive_bits_with_object(&params, &self.private_key, 256)
            .map_err(|e| js_err(strand, e, "failed to derive X25519 shared secret"))?;
        let buf = JsFuture::from(promise).await.map_err(|e| {
            if let Some(exc) = e.dyn_ref::<web_sys::DomException>()
                && exc.name() == "OperationError"
            {
                return Error::data(
                    strand,
                    "X25519 shared secret is all-zero (low-order peer public key)",
                );
            }
            js_err(strand, e, "failed to derive X25519 shared secret")
        })?;
        let out_js = ZeroizingJsBytes::from_buffer(&buf);
        if out_js.length() != 32 {
            return Err(Error::runtime(
                strand,
                "X25519 shared secret has unexpected length",
            ));
        }
        let mut secret = Zeroizing::new([0u8; 32]);
        out_js.copy_to(&mut *secret);
        if bool::from(secret.ct_eq(&[0u8; 32])) {
            return Err(Error::data(
                strand,
                "X25519 shared secret is all-zero (low-order peer public key)",
            ));
        }
        Ok(secret)
    }
}
