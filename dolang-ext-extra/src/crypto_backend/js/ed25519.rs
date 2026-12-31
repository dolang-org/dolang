use dolang::runtime::{Error, Result, Strand, Value};
use js_sys::{Reflect, Uint8Array};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{CryptoKey, CryptoKeyPair};
use zeroize::Zeroize;

use super::{js_err, key_usages, message_to_u8_array, subtle_crypto};

/// ASN.1 DER PKCS#8 `PrivateKeyInfo` prefix for a 32-byte Ed25519 seed (RFC 8410).
const PKCS8_PREFIX: [u8; 16] = [
    0x30, 0x2e, // SEQUENCE (46 bytes)
    0x02, 0x01, 0x00, // INTEGER 0 (version v1)
    0x30, 0x05, // SEQUENCE (5 bytes) AlgorithmIdentifier
    0x06, 0x03, 0x2b, 0x65, 0x70, // OID 1.3.101.112 (id-Ed25519)
    0x04, 0x22, // OCTET STRING (34 bytes)
    0x04, 0x20, // OCTET STRING (32 bytes)
];

const PKCS8_LEN: usize = PKCS8_PREFIX.len() + 32;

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

fn b64url_val(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'-' => Some(62),
        b'_' => Some(63),
        _ => None,
    }
}

/// Decodes a 43-character unpadded base64url string (RFC 4648) into 32 bytes.
fn decode_base64url_32(input: &str) -> Option<[u8; 32]> {
    let src = input.as_bytes();
    if src.len() != 43 {
        return None;
    }
    let mut out = [0u8; 32];
    for (chunk_in, chunk_out) in src[..40]
        .as_chunks::<4>()
        .0
        .iter()
        .zip(out[..30].as_chunks_mut::<3>().0.iter_mut())
    {
        let a = b64url_val(chunk_in[0])?;
        let b = b64url_val(chunk_in[1])?;
        let c = b64url_val(chunk_in[2])?;
        let d = b64url_val(chunk_in[3])?;
        chunk_out[0] = (a << 2) | (b >> 4);
        chunk_out[1] = (b << 4) | (c >> 2);
        chunk_out[2] = (c << 6) | d;
    }
    let a = b64url_val(src[40])?;
    let b = b64url_val(src[41])?;
    let c = b64url_val(src[42])?;
    // Trailing 2 padding bits in the final base64url character must be zero.
    if (c & 0x03) != 0 {
        return None;
    }
    out[30] = (a << 2) | (b >> 4);
    out[31] = (b << 4) | (c >> 2);
    Some(out)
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
        let subtle = subtle_crypto(strand)?;
        let sig = Uint8Array::from(signature.as_slice());
        let promise = subtle
            .verify_with_str_and_js_u8_array_and_js_u8_array(ALGORITHM, &self.key, &sig, &msg)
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
        let subtle = subtle_crypto(strand)?;

        let mut pkcs8 = [0u8; PKCS8_LEN];
        pkcs8[..PKCS8_PREFIX.len()].copy_from_slice(&PKCS8_PREFIX);
        pkcs8[PKCS8_PREFIX.len()..].copy_from_slice(seed);
        let pkcs8_js = Uint8Array::from(pkcs8.as_slice());
        pkcs8.zeroize();

        let usages = key_usages(&["sign"]);
        // Extractable so we can derive the public key via JWK export (`x`).
        let import_promise =
            subtle.import_key_with_str("pkcs8", &pkcs8_js, ALGORITHM, true, &usages);
        let import_result = match import_promise {
            Ok(promise) => JsFuture::from(promise).await,
            Err(e) => Err(e),
        };
        pkcs8_js.fill(0, 0, PKCS8_LEN as u32);
        let private_key = import_result
            .map_err(|e| js_err(strand, e, "invalid Ed25519 private key"))?
            .unchecked_into::<CryptoKey>();

        let jwk_promise = subtle
            .export_key("jwk", &private_key)
            .map_err(|e| js_err(strand, e, "failed to export Ed25519 public key"))?;
        let jwk = JsFuture::from(jwk_promise)
            .await
            .map_err(|e| js_err(strand, e, "failed to export Ed25519 public key"))?;
        let x = Reflect::get(&jwk, &JsValue::from_str("x"))
            .map_err(|e| js_err(strand, e, "failed to read JWK x field"))?
            .as_string()
            .ok_or_else(|| Error::runtime(strand, "exported Ed25519 JWK is missing x field"))?;
        let public_bytes = decode_base64url_32(&x)
            .ok_or_else(|| Error::runtime(strand, "exported Ed25519 JWK has invalid x field"))?;

        let public_key = InnerPublicKey::from_bytes(strand, public_bytes).await?.key;
        let own_seed = *seed;
        seed.zeroize();
        Ok(Self {
            private_key,
            public_key,
            seed: own_seed,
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
        let priv_js = Uint8Array::new(&priv_buf);
        let len = priv_js.length() as usize;
        if len != PKCS8_LEN {
            priv_js.fill(0, 0, len as u32);
            return Err(Error::runtime(
                strand,
                "exported Ed25519 private key has unexpected PKCS#8 length",
            ));
        }
        let mut pkcs8 = [0u8; PKCS8_LEN];
        priv_js.copy_to(&mut pkcs8);
        priv_js.fill(0, 0, PKCS8_LEN as u32);
        if pkcs8[..PKCS8_PREFIX.len()] != PKCS8_PREFIX {
            pkcs8.zeroize();
            return Err(Error::runtime(
                strand,
                "exported Ed25519 private key has unexpected PKCS#8 header",
            ));
        }
        let mut seed = [0u8; 32];
        seed.copy_from_slice(&pkcs8[PKCS8_PREFIX.len()..]);
        pkcs8.zeroize();

        Ok(Self {
            private_key,
            public_key,
            seed,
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
        let subtle = subtle_crypto(strand)?;
        let msg = message_to_u8_array(strand, message)?;
        let promise = subtle
            .sign_with_str_and_js_u8_array(ALGORITHM, &self.private_key, &msg)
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
