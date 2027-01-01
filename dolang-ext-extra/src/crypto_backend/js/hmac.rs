use dolang::runtime::{Error, Result, Strand};
use js_sys::{Object, Reflect, Uint8Array};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{CryptoKey, SubtleCrypto};
use zeroize::Zeroizing;

use super::{ZeroizingJsBytes, js_err, key_usages, subtle_crypto};
use crate::crypto::hmac::{HmacHash, MacBytes};

pub(super) fn hash_name(hash: HmacHash) -> &'static str {
    match hash {
        HmacHash::Sha1 => "SHA-1",
        HmacHash::Sha256 => "SHA-256",
        HmacHash::Sha384 => "SHA-384",
        HmacHash::Sha512 => "SHA-512",
    }
}

pub(super) fn hmac_params<'v, 's>(
    strand: &mut Strand<'v, 's>,
    hash_str: &str,
) -> Result<'v, 's, Object> {
    let params = Object::new();
    Reflect::set(
        &params,
        &JsValue::from_str("name"),
        &JsValue::from_str("HMAC"),
    )
    .map_err(|e| js_err(strand, e, "failed to construct HMAC parameters"))?;
    Reflect::set(
        &params,
        &JsValue::from_str("hash"),
        &JsValue::from_str(hash_str),
    )
    .map_err(|e| js_err(strand, e, "failed to construct HMAC parameters"))?;
    Ok(params)
}

pub(super) fn hmac_alg<'v, 's>(strand: &mut Strand<'v, 's>) -> Result<'v, 's, Object> {
    let alg = Object::new();
    Reflect::set(&alg, &JsValue::from_str("name"), &JsValue::from_str("HMAC"))
        .map_err(|e| js_err(strand, e, "failed to construct HMAC parameters"))?;
    Ok(alg)
}

pub(super) async fn import_hmac_key<'v, 's>(
    strand: &mut Strand<'v, 's>,
    subtle: &SubtleCrypto,
    hash_str: &str,
    block_size: usize,
    key: &[u8],
    usages: &[&str],
) -> Result<'v, 's, CryptoKey> {
    let params = hmac_params(strand, hash_str)?;
    // SubtleCrypto rejects zero-length HMAC keys with DataError. Per RFC 2104,
    // an empty key is equivalent to a block-size array of zero bytes.
    let zeros = [0u8; 128];
    let key_bytes = if key.is_empty() {
        &zeros[..block_size]
    } else {
        key
    };
    let key_js = ZeroizingJsBytes::from_slice(key_bytes);
    let usages_js = key_usages(usages);
    let promise = subtle
        .import_key_with_object("raw", &key_js, &params, false, &usages_js)
        .map_err(|e| js_err(strand, e, "failed to import HMAC key"))?;
    let key = JsFuture::from(promise)
        .await
        .map_err(|e| js_err(strand, e, "failed to import HMAC key"))?
        .unchecked_into::<CryptoKey>();
    Ok(key)
}

pub(super) async fn sign_raw<'v, 's>(
    strand: &mut Strand<'v, 's>,
    subtle: &SubtleCrypto,
    key: &CryptoKey,
    data: &[u8],
    expected_len: usize,
) -> Result<'v, 's, MacBytes> {
    let alg = hmac_alg(strand)?;
    let data_js = ZeroizingJsBytes::from_slice(data);
    let promise = subtle
        .sign_with_object_and_js_u8_array(&alg, key, &data_js)
        .map_err(|e| js_err(strand, e, "failed to compute HMAC"))?;
    let buf = JsFuture::from(promise)
        .await
        .map_err(|e| js_err(strand, e, "failed to compute HMAC"))?;
    drop(data_js);
    let bytes_js = ZeroizingJsBytes::from_buffer(&buf);
    let len = bytes_js.length() as usize;
    if len != expected_len {
        return Err(Error::runtime(strand, "HMAC output has unexpected length"));
    }
    let mut out = Zeroizing::new([0u8; 64]);
    bytes_js.copy_to(&mut out[..len]);
    Ok(MacBytes::new(&out[..len]))
}

pub(crate) struct InnerHmac {
    key: CryptoKey,
    hash: HmacHash,
    buf: Zeroizing<Vec<u8>>,
}

impl InnerHmac {
    pub(crate) async fn new<'v, 's>(
        strand: &mut Strand<'v, 's>,
        hash: HmacHash,
        key: &[u8],
    ) -> Result<'v, 's, Self> {
        let subtle = subtle_crypto(strand)?;
        let key = import_hmac_key(
            strand,
            &subtle,
            hash_name(hash),
            hash.block_size(),
            key,
            &["sign", "verify"],
        )
        .await?;
        Ok(Self {
            key,
            hash,
            buf: Zeroizing::new(Vec::new()),
        })
    }

    pub(crate) fn update_raw(&mut self, data: &[u8]) -> std::result::Result<(), String> {
        self.buf.extend_from_slice(data);
        Ok(())
    }

    pub(crate) async fn finalize<'v, 's>(
        self,
        strand: &mut Strand<'v, 's>,
    ) -> Result<'v, 's, MacBytes> {
        let subtle = subtle_crypto(strand)?;
        sign_raw(
            strand,
            &subtle,
            &self.key,
            &self.buf,
            self.hash.output_len(),
        )
        .await
    }

    pub(crate) async fn verify<'v, 's>(
        self,
        strand: &mut Strand<'v, 's>,
        expected: &[u8],
    ) -> Result<'v, 's, bool> {
        let subtle = subtle_crypto(strand)?;
        let alg = hmac_alg(strand)?;
        let sig_js = Uint8Array::from(expected);
        let data_js = ZeroizingJsBytes::from_slice(self.buf.as_slice());
        let promise = subtle
            .verify_with_object_and_js_u8_array_and_js_u8_array(&alg, &self.key, &sig_js, &data_js)
            .map_err(|e| js_err(strand, e, "failed to verify HMAC"))?;
        let valid = JsFuture::from(promise)
            .await
            .map_err(|e| js_err(strand, e, "failed to verify HMAC"))?;
        Ok(valid.as_bool().unwrap_or(false))
    }
}
