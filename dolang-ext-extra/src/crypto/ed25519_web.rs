use dolang::runtime::{Error, Result, Strand, Value, value::View};
use js_sys::{Array, Reflect, Uint8Array};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{Crypto, CryptoKey, CryptoKeyPair, DomException, SubtleCrypto};
use zeroize::Zeroize;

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

/// The 8 canonically encoded small-order (8-torsion) points on Ed25519.
///
/// Chromium/BoringSSL's `SubtleCrypto.verify` does not reject small-order `A`
/// or `R` points, so we check them here to match `ed25519-dalek::verify_strict`.
const SMALL_ORDER_POINTS: [[u8; 32]; 8] = [
    // (0, 1) — order 1 (identity)
    [
        0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00,
    ],
    // (0, -1) — order 2
    [
        0xec, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, 0x7f,
    ],
    // (sqrt(-1), 0) — order 4
    [
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00,
    ],
    // (-sqrt(-1), 0) — order 4
    [
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x80,
    ],
    // order 8
    [
        0x26, 0xe8, 0x95, 0x8f, 0xc2, 0xb2, 0x27, 0xb0, 0x45, 0xc3, 0xf4, 0x89, 0xf2, 0xef, 0x98,
        0xf0, 0xd5, 0xdf, 0xac, 0x05, 0xd3, 0xc6, 0x33, 0x39, 0xb1, 0x38, 0x02, 0x88, 0x6d, 0x53,
        0xfc, 0x05,
    ],
    // order 8
    [
        0x26, 0xe8, 0x95, 0x8f, 0xc2, 0xb2, 0x27, 0xb0, 0x45, 0xc3, 0xf4, 0x89, 0xf2, 0xef, 0x98,
        0xf0, 0xd5, 0xdf, 0xac, 0x05, 0xd3, 0xc6, 0x33, 0x39, 0xb1, 0x38, 0x02, 0x88, 0x6d, 0x53,
        0xfc, 0x85,
    ],
    // order 8
    [
        0xc7, 0x17, 0x6a, 0x70, 0x3d, 0x4d, 0xd8, 0x4f, 0xba, 0x3c, 0x0b, 0x76, 0x0d, 0x10, 0x67,
        0x0f, 0x2a, 0x20, 0x53, 0xfa, 0x2c, 0x39, 0xcc, 0xc6, 0x4e, 0xc7, 0xfd, 0x77, 0x92, 0xac,
        0x03, 0x7a,
    ],
    // order 8
    [
        0xc7, 0x17, 0x6a, 0x70, 0x3d, 0x4d, 0xd8, 0x4f, 0xba, 0x3c, 0x0b, 0x76, 0x0d, 0x10, 0x67,
        0x0f, 0x2a, 0x20, 0x53, 0xfa, 0x2c, 0x39, 0xcc, 0xc6, 0x4e, 0xc7, 0xfd, 0x77, 0x92, 0xac,
        0x03, 0xfa,
    ],
];

fn is_small_order(point: &[u8]) -> bool {
    SMALL_ORDER_POINTS.iter().any(|p| p.as_slice() == point)
}

pub(super) struct InnerPublicKey {
    key: CryptoKey,
    bytes: [u8; 32],
}

pub(super) struct InnerPrivateKey {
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

fn subtle_crypto<'v, 's>(strand: &mut Strand<'v, 's>) -> Result<'v, 's, SubtleCrypto> {
    let crypto = Reflect::get(&js_sys::global(), &JsValue::from_str("crypto"))
        .map_err(|e| js_err(strand, e, "failed to access global crypto"))?;
    let crypto = crypto
        .dyn_into::<Crypto>()
        .map_err(|_| Error::unsupported(strand, "Web Crypto API (SubtleCrypto)"))?;
    // `crypto.subtle` is `undefined` outside a secure context.
    let subtle = Reflect::get(&crypto, &JsValue::from_str("subtle"))
        .map_err(|e| js_err(strand, e, "failed to access crypto.subtle"))?;
    if subtle.is_undefined() || subtle.is_null() {
        return Err(Error::unsupported(strand, "Web Crypto API (SubtleCrypto)"));
    }
    Ok(crypto.subtle())
}

fn js_err<'v, 's>(strand: &mut Strand<'v, 's>, err: JsValue, context: &str) -> Error<'v, 's> {
    if let Some(exc) = err.dyn_ref::<DomException>() {
        let name = exc.name();
        let message = exc.message();
        return match name.as_str() {
            "NotSupportedError" => Error::unsupported(strand, format!("{context}: {message}")),
            "DataError" => Error::data(strand, format!("{context}: {message}")),
            _ => Error::runtime(strand, format!("{context}: {name}: {message}")),
        };
    }
    if let Some(e) = err.dyn_ref::<js_sys::Error>() {
        return Error::runtime(strand, format!("{context}: {}", String::from(e.message())));
    }
    Error::runtime(strand, format!("{context}: {err:?}"))
}

fn key_usages(usages: &[&str]) -> Array {
    let arr = Array::new_with_length(usages.len() as u32);
    for (i, usage) in usages.iter().enumerate() {
        arr.set(i as u32, JsValue::from_str(usage));
    }
    arr
}

fn message_to_u8_array<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: &Value<'v>,
) -> Result<'v, 's, Uint8Array> {
    match value.view(strand.vm()) {
        View::Str(s) => Ok(strand.access(|x| Uint8Array::from(s.as_str(x).as_bytes()))),
        View::Bin(b) => Ok(strand.access(|x| Uint8Array::from(b.as_slice(x)))),
        _ => Err(Error::type_error(strand, "expected Str or Bin")),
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
    pub(super) async fn from_bytes<'v, 's>(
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

    pub(super) fn as_bytes(&self) -> &[u8; 32] {
        &self.bytes
    }

    pub(super) async fn verify<'v, 's>(
        &self,
        strand: &mut Strand<'v, 's>,
        message: &Value<'v>,
        signature: [u8; 64],
    ) -> Result<'v, 's, bool> {
        // Validate message type before short-circuiting so invalid calls still raise TypeError.
        let msg = message_to_u8_array(strand, message)?;
        if is_small_order(&self.bytes) || is_small_order(&signature[..32]) {
            return Ok(false);
        }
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
    pub(super) async fn from_seed<'v, 's>(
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

    pub(super) async fn generate<'v, 's>(strand: &mut Strand<'v, 's>) -> Result<'v, 's, Self> {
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

    pub(super) fn public_key(&self) -> InnerPublicKey {
        InnerPublicKey {
            key: self.public_key.clone(),
            bytes: self.public_bytes,
        }
    }

    pub(super) fn public_key_bytes(&self) -> [u8; 32] {
        self.public_bytes
    }

    pub(super) fn as_bytes(&self) -> &[u8; 32] {
        &self.seed
    }

    pub(super) async fn sign<'v, 's>(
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
