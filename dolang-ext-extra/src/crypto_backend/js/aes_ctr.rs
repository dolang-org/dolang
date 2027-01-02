use dolang::runtime::{Result, Strand};
use js_sys::{Object, Reflect, Uint8Array};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{CryptoKey, SubtleCrypto};
use zeroize::Zeroizing;

use super::{ZeroizingJsBytes, js_err, key_usages, subtle_crypto};

async fn import_aes_ctr_key<'v, 's>(
    strand: &mut Strand<'v, 's>,
    subtle: &SubtleCrypto,
    key: &[u8],
) -> Result<'v, 's, CryptoKey> {
    let alg = Object::new();
    Reflect::set(
        &alg,
        &JsValue::from_str("name"),
        &JsValue::from_str("AES-CTR"),
    )
    .map_err(|e| js_err(strand, e, "failed to construct AES-CTR algorithm"))?;

    let key_js = ZeroizingJsBytes::from_slice(key);
    let usages_js = key_usages(&["encrypt"]);
    let promise = subtle
        .import_key_with_object("raw", &key_js, &alg, false, &usages_js)
        .map_err(|e| js_err(strand, e, "failed to import AES-CTR key"))?;
    Ok(JsFuture::from(promise)
        .await
        .map_err(|e| js_err(strand, e, "failed to import AES-CTR key"))?
        .unchecked_into::<CryptoKey>())
}

fn aes_ctr_params<'v, 's>(strand: &mut Strand<'v, 's>, iv: &[u8; 16]) -> Result<'v, 's, Object> {
    let params = Object::new();
    Reflect::set(
        &params,
        &JsValue::from_str("name"),
        &JsValue::from_str("AES-CTR"),
    )
    .map_err(|e| js_err(strand, e, "failed to construct AES-CTR parameters"))?;
    let counter_js = Uint8Array::from(iv.as_slice());
    Reflect::set(&params, &JsValue::from_str("counter"), &counter_js)
        .map_err(|e| js_err(strand, e, "failed to construct AES-CTR parameters"))?;
    Reflect::set(
        &params,
        &JsValue::from_str("length"),
        &JsValue::from_f64(128.0),
    )
    .map_err(|e| js_err(strand, e, "failed to construct AES-CTR parameters"))?;
    Ok(params)
}

/// Encrypts or decrypts `input` with AES-128-CTR or AES-256-CTR using a
/// 128-bit big-endian initial counter `iv`.
pub(crate) async fn apply<'v, 's>(
    strand: &mut Strand<'v, 's>,
    key: &[u8],
    iv: &[u8; 16],
    input: &[u8],
) -> Result<'v, 's, Zeroizing<Vec<u8>>> {
    if input.is_empty() {
        return Ok(Zeroizing::new(Vec::new()));
    }
    let subtle = subtle_crypto(strand)?;
    let crypto_key = import_aes_ctr_key(strand, &subtle, key).await?;
    let params = aes_ctr_params(strand, iv)?;
    let promise = subtle
        .encrypt_with_object_and_u8_array(&params, &crypto_key, input)
        .map_err(|e| js_err(strand, e, "failed to process AES-CTR data"))?;
    let buf = JsFuture::from(promise)
        .await
        .map_err(|e| js_err(strand, e, "failed to process AES-CTR data"))?;
    let out_js = ZeroizingJsBytes::from_buffer(&buf);
    let mut out = Zeroizing::new(vec![0u8; out_js.length() as usize]);
    out_js.copy_to(&mut out);
    Ok(out)
}
