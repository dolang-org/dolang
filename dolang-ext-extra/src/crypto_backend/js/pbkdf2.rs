use dolang::runtime::{Error, Result, Strand};
use js_sys::{Object, Reflect, Uint8Array};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::CryptoKey;
use zeroize::Zeroizing;

use super::{ZeroizingJsBytes, js_err, key_usages, subtle_crypto};
use crate::crypto::pbkdf2::Pbkdf2Hash;

fn hash_name(hash: Pbkdf2Hash) -> &'static str {
    match hash {
        Pbkdf2Hash::Sha1 => "SHA-1",
        Pbkdf2Hash::Sha256 => "SHA-256",
        Pbkdf2Hash::Sha384 => "SHA-384",
        Pbkdf2Hash::Sha512 => "SHA-512",
    }
}

pub(crate) async fn derive<'v, 's>(
    strand: &mut Strand<'v, 's>,
    hash: Pbkdf2Hash,
    password: &[u8],
    salt: &[u8],
    iterations: u32,
    out_len: usize,
) -> Result<'v, 's, Vec<u8>> {
    let subtle = subtle_crypto(strand)?;
    let pw_js = ZeroizingJsBytes::from_slice(password);
    let usages = key_usages(&["deriveBits"]);
    let import_promise = subtle
        .import_key_with_str("raw", &pw_js, "PBKDF2", false, &usages)
        .map_err(|e| js_err(strand, e, "failed to import PBKDF2 password"))?;
    let base_key = JsFuture::from(import_promise)
        .await
        .map_err(|e| js_err(strand, e, "failed to import PBKDF2 password"))?
        .unchecked_into::<CryptoKey>();
    drop(pw_js);

    let params = Object::new();
    Reflect::set(
        &params,
        &JsValue::from_str("name"),
        &JsValue::from_str("PBKDF2"),
    )
    .map_err(|e| js_err(strand, e, "failed to construct PBKDF2 parameters"))?;
    Reflect::set(
        &params,
        &JsValue::from_str("hash"),
        &JsValue::from_str(hash_name(hash)),
    )
    .map_err(|e| js_err(strand, e, "failed to construct PBKDF2 parameters"))?;
    let salt_js = Uint8Array::from(salt);
    Reflect::set(&params, &JsValue::from_str("salt"), &salt_js)
        .map_err(|e| js_err(strand, e, "failed to construct PBKDF2 parameters"))?;
    Reflect::set(
        &params,
        &JsValue::from_str("iterations"),
        &JsValue::from_f64(f64::from(iterations)),
    )
    .map_err(|e| js_err(strand, e, "failed to construct PBKDF2 parameters"))?;

    let bits = out_len
        .checked_mul(8)
        .and_then(|b| u32::try_from(b).ok())
        .ok_or_else(|| Error::value(strand, "PBKDF2 output length overflow"))?;
    let promise = subtle
        .derive_bits_with_object(&params, &base_key, bits)
        .map_err(|e| js_err(strand, e, "failed to derive PBKDF2 key"))?;
    let buf = JsFuture::from(promise)
        .await
        .map_err(|e| js_err(strand, e, "failed to derive PBKDF2 key"))?;
    let out_js = ZeroizingJsBytes::from_buffer(&buf);
    let len = out_js.length() as usize;
    if len != out_len {
        return Err(Error::runtime(
            strand,
            "PBKDF2 output has unexpected length",
        ));
    }
    let mut out = Zeroizing::new(vec![0u8; len]);
    out_js.copy_to(&mut out);
    Ok(std::mem::take(&mut *out))
}
