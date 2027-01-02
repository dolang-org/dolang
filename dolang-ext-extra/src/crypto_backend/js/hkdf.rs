use dolang::runtime::{Error, Result, Strand};
use js_sys::{Object, Reflect};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::CryptoKey;
use zeroize::Zeroizing;

use super::{ZeroizingJsBytes, hmac, js_err, key_usages, subtle_crypto};
use crate::crypto::hkdf::HkdfHash;

fn hash_name(hash: HkdfHash) -> &'static str {
    match hash {
        HkdfHash::Sha256 => "SHA-256",
        HkdfHash::Sha384 => "SHA-384",
        HkdfHash::Sha512 => "SHA-512",
    }
}

fn block_size(hash: HkdfHash) -> usize {
    match hash {
        HkdfHash::Sha256 => 64,
        HkdfHash::Sha384 | HkdfHash::Sha512 => 128,
    }
}

pub(crate) async fn derive<'v, 's>(
    strand: &mut Strand<'v, 's>,
    hash: HkdfHash,
    ikm: &[u8],
    salt: &[u8],
    info: &[u8],
    out_len: usize,
) -> Result<'v, 's, Zeroizing<Vec<u8>>> {
    let subtle = subtle_crypto(strand)?;
    let ikm_js = ZeroizingJsBytes::from_slice(ikm);
    let usages = key_usages(&["deriveBits"]);
    let import_promise = subtle
        .import_key_with_str("raw", &ikm_js, "HKDF", false, &usages)
        .map_err(|e| js_err(strand, e, "failed to import HKDF key"))?;
    let base_key = JsFuture::from(import_promise)
        .await
        .map_err(|e| js_err(strand, e, "failed to import HKDF key"))?
        .unchecked_into::<CryptoKey>();
    drop(ikm_js);

    let params = Object::new();
    Reflect::set(
        &params,
        &JsValue::from_str("name"),
        &JsValue::from_str("HKDF"),
    )
    .map_err(|e| js_err(strand, e, "failed to construct HKDF parameters"))?;
    Reflect::set(
        &params,
        &JsValue::from_str("hash"),
        &JsValue::from_str(hash_name(hash)),
    )
    .map_err(|e| js_err(strand, e, "failed to construct HKDF parameters"))?;
    let salt_js = ZeroizingJsBytes::from_slice(salt);
    Reflect::set(&params, &JsValue::from_str("salt"), &salt_js)
        .map_err(|e| js_err(strand, e, "failed to construct HKDF parameters"))?;
    let info_js = ZeroizingJsBytes::from_slice(info);
    Reflect::set(&params, &JsValue::from_str("info"), &info_js)
        .map_err(|e| js_err(strand, e, "failed to construct HKDF parameters"))?;

    let bits = out_len
        .checked_mul(8)
        .and_then(|b| u32::try_from(b).ok())
        .ok_or_else(|| Error::value(strand, "HKDF output length overflow"))?;
    let promise = subtle
        .derive_bits_with_object(&params, &base_key, bits)
        .map_err(|e| js_err(strand, e, "failed to derive HKDF key"))?;
    let buf = JsFuture::from(promise)
        .await
        .map_err(|e| js_err(strand, e, "failed to derive HKDF key"))?;
    let out_js = ZeroizingJsBytes::from_buffer(&buf);
    let len = out_js.length() as usize;
    if len != out_len {
        return Err(Error::runtime(strand, "HKDF output has unexpected length"));
    }
    let mut out = Zeroizing::new(vec![0u8; len]);
    out_js.copy_to(&mut out);
    Ok(out)
}

pub(crate) async fn extract<'v, 's>(
    strand: &mut Strand<'v, 's>,
    hash: HkdfHash,
    ikm: &[u8],
    salt: &[u8],
) -> Result<'v, 's, Zeroizing<Vec<u8>>> {
    let subtle = subtle_crypto(strand)?;
    let zeros = [0u8; 64];
    let effective_salt = if salt.is_empty() {
        &zeros[..hash.output_len()]
    } else {
        salt
    };
    let key = hmac::import_hmac_key(
        strand,
        &subtle,
        hash_name(hash),
        block_size(hash),
        effective_salt,
        &["sign"],
    )
    .await?;
    let prk = hmac::sign_raw(strand, &subtle, &key, ikm, hash.output_len()).await?;
    Ok(Zeroizing::new(prk.as_ref().to_vec()))
}

pub(crate) async fn expand<'v, 's>(
    strand: &mut Strand<'v, 's>,
    hash: HkdfHash,
    prk: &[u8],
    info: &[u8],
    out_len: usize,
) -> Result<'v, 's, Zeroizing<Vec<u8>>> {
    let subtle = subtle_crypto(strand)?;
    let key = hmac::import_hmac_key(
        strand,
        &subtle,
        hash_name(hash),
        block_size(hash),
        prk,
        &["sign"],
    )
    .await?;
    let hash_len = hash.output_len();
    let n = out_len.div_ceil(hash_len);
    if n > 255 {
        return Err(Error::value(
            strand,
            "HKDF output length exceeds maximum of 255 * HashLen",
        ));
    }
    let mut okm = Zeroizing::new(Vec::with_capacity(out_len));
    let mut prev: Zeroizing<Vec<u8>> = Zeroizing::new(Vec::new());
    let mut block_input = Zeroizing::new(Vec::with_capacity(hash_len + info.len() + 1));
    for counter in 1..=n {
        block_input.clear();
        block_input.extend_from_slice(&prev);
        block_input.extend_from_slice(info);
        block_input.push(counter as u8);
        let t = hmac::sign_raw(strand, &subtle, &key, &block_input, hash_len).await?;
        let remaining = out_len - okm.len();
        let take = remaining.min(hash_len);
        okm.extend_from_slice(&t.as_ref()[..take]);
        prev.clear();
        prev.extend_from_slice(t.as_ref());
    }
    Ok(okm)
}
