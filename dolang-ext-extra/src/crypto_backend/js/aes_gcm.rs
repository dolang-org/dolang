use dolang::runtime::{Error, Result, Strand};
use js_sys::{Object, Reflect, Uint8Array};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{CryptoKey, DomException, SubtleCrypto};
use zeroize::Zeroizing;

use super::{ZeroizingJsBytes, js_err, key_usages, subtle_crypto};
use crate::crypto::{
    aes_gcm::{NONCE_LEN, TAG_LEN},
    error::auth_error,
};

async fn import_aes_gcm_key<'v, 's>(
    strand: &mut Strand<'v, 's>,
    subtle: &SubtleCrypto,
    key: &[u8],
    usages: &[&str],
) -> Result<'v, 's, CryptoKey> {
    let alg = Object::new();
    Reflect::set(
        &alg,
        &JsValue::from_str("name"),
        &JsValue::from_str("AES-GCM"),
    )
    .map_err(|e| js_err(strand, e, "failed to construct AES-GCM algorithm"))?;

    let key_js = ZeroizingJsBytes::from_slice(key);
    let usages_js = key_usages(usages);
    let promise = subtle
        .import_key_with_object("raw", &key_js, &alg, false, &usages_js)
        .map_err(|e| js_err(strand, e, "failed to import AES-GCM key"))?;
    Ok(JsFuture::from(promise)
        .await
        .map_err(|e| js_err(strand, e, "failed to import AES-GCM key"))?
        .unchecked_into::<CryptoKey>())
}

fn aes_gcm_params<'v, 's>(
    strand: &mut Strand<'v, 's>,
    nonce: &[u8],
    aad: &[u8],
) -> Result<'v, 's, Object> {
    let params = Object::new();
    Reflect::set(
        &params,
        &JsValue::from_str("name"),
        &JsValue::from_str("AES-GCM"),
    )
    .map_err(|e| js_err(strand, e, "failed to construct AES-GCM parameters"))?;
    let iv = Uint8Array::from(nonce);
    Reflect::set(&params, &JsValue::from_str("iv"), &iv)
        .map_err(|e| js_err(strand, e, "failed to construct AES-GCM parameters"))?;
    Reflect::set(
        &params,
        &JsValue::from_str("tagLength"),
        &JsValue::from_f64((TAG_LEN * 8) as f64),
    )
    .map_err(|e| js_err(strand, e, "failed to construct AES-GCM parameters"))?;
    if !aad.is_empty() {
        let aad_js = Uint8Array::from(aad);
        Reflect::set(&params, &JsValue::from_str("additionalData"), &aad_js)
            .map_err(|e| js_err(strand, e, "failed to construct AES-GCM parameters"))?;
    }
    Ok(params)
}

pub(crate) async fn encrypt<'v, 's>(
    strand: &mut Strand<'v, 's>,
    key: &[u8],
    nonce: &[u8; NONCE_LEN],
    aad: &[u8],
    plaintext: &[u8],
) -> Result<'v, 's, Vec<u8>> {
    let subtle = subtle_crypto(strand)?;
    let crypto_key = import_aes_gcm_key(strand, &subtle, key, &["encrypt"]).await?;
    let params = aes_gcm_params(strand, nonce, aad)?;
    let promise = subtle
        .encrypt_with_object_and_u8_array(&params, &crypto_key, plaintext)
        .map_err(|e| js_err(strand, e, "failed to encrypt AES-GCM plaintext"))?;
    let buf = JsFuture::from(promise)
        .await
        .map_err(|e| js_err(strand, e, "failed to encrypt AES-GCM plaintext"))?;
    let ct_and_tag = Uint8Array::new(&buf);
    let len = ct_and_tag.length() as usize;
    let mut out = vec![0u8; NONCE_LEN + len];
    out[..NONCE_LEN].copy_from_slice(nonce);
    ct_and_tag.copy_to(&mut out[NONCE_LEN..]);
    Ok(out)
}

pub(crate) async fn decrypt<'v, 's>(
    strand: &mut Strand<'v, 's>,
    key: &[u8],
    aad: &[u8],
    sealed: &[u8],
) -> Result<'v, 's, Zeroizing<Vec<u8>>> {
    if sealed.len() < NONCE_LEN + TAG_LEN {
        return Err(Error::data(
            strand,
            "AES-GCM sealed data must be at least 28 bytes (12-byte nonce + 16-byte tag)",
        ));
    }
    let subtle = subtle_crypto(strand)?;
    let crypto_key = import_aes_gcm_key(strand, &subtle, key, &["decrypt"]).await?;
    let nonce = &sealed[..NONCE_LEN];
    let ct_and_tag = &sealed[NONCE_LEN..];
    let params = aes_gcm_params(strand, nonce, aad)?;
    let promise = subtle
        .decrypt_with_object_and_u8_array(&params, &crypto_key, ct_and_tag)
        .map_err(|e| js_err(strand, e, "failed to decrypt AES-GCM ciphertext"))?;
    let buf = JsFuture::from(promise).await.map_err(|e| {
        if let Some(exc) = e.dyn_ref::<DomException>()
            && exc.name() == "OperationError"
        {
            return auth_error(strand, "AES-GCM authentication failed");
        }
        js_err(strand, e, "failed to decrypt AES-GCM ciphertext")
    })?;
    let pt_js = ZeroizingJsBytes::from_buffer(&buf);
    let len = pt_js.length() as usize;
    let mut out = Zeroizing::new(vec![0u8; len]);
    pt_js.copy_to(&mut out);
    Ok(out)
}
