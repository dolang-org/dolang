use dolang::runtime::{Result, Strand};
use js_sys::{Object, Reflect, Uint8Array};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{CryptoKey, DomException, SubtleCrypto};
use zeroize::Zeroizing;

use super::{ZeroizingJsBytes, js_err, key_usages, subtle_crypto};

async fn import_aes_cbc_key<'v, 's>(
    strand: &mut Strand<'v, 's>,
    subtle: &SubtleCrypto,
    key: &[u8],
    usages: &[&str],
) -> Result<'v, 's, CryptoKey> {
    let alg = Object::new();
    Reflect::set(
        &alg,
        &JsValue::from_str("name"),
        &JsValue::from_str("AES-CBC"),
    )
    .map_err(|e| js_err(strand, e, "failed to construct AES-CBC algorithm"))?;

    let key_js = ZeroizingJsBytes::from_slice(key);
    let usages_js = key_usages(usages);
    let promise = subtle
        .import_key_with_object("raw", &key_js, &alg, false, &usages_js)
        .map_err(|e| js_err(strand, e, "failed to import AES-CBC key"))?;
    Ok(JsFuture::from(promise)
        .await
        .map_err(|e| js_err(strand, e, "failed to import AES-CBC key"))?
        .unchecked_into::<CryptoKey>())
}

fn aes_cbc_params<'v, 's>(strand: &mut Strand<'v, 's>, iv: &[u8; 16]) -> Result<'v, 's, Object> {
    let params = Object::new();
    Reflect::set(
        &params,
        &JsValue::from_str("name"),
        &JsValue::from_str("AES-CBC"),
    )
    .map_err(|e| js_err(strand, e, "failed to construct AES-CBC parameters"))?;
    let iv_js = Uint8Array::from(iv.as_slice());
    Reflect::set(&params, &JsValue::from_str("iv"), &iv_js)
        .map_err(|e| js_err(strand, e, "failed to construct AES-CBC parameters"))?;
    Ok(params)
}

pub(crate) async fn encrypt<'v, 's>(
    strand: &mut Strand<'v, 's>,
    key: &[u8],
    iv: &[u8; 16],
    plaintext: &[u8],
) -> Result<'v, 's, Vec<u8>> {
    let subtle = subtle_crypto(strand)?;
    let crypto_key = import_aes_cbc_key(strand, &subtle, key, &["encrypt"]).await?;
    let params = aes_cbc_params(strand, iv)?;
    let promise = subtle
        .encrypt_with_object_and_u8_array(&params, &crypto_key, plaintext)
        .map_err(|e| js_err(strand, e, "failed to encrypt AES-CBC plaintext"))?;
    let buf = JsFuture::from(promise)
        .await
        .map_err(|e| js_err(strand, e, "failed to encrypt AES-CBC plaintext"))?;
    let ct = Uint8Array::new(&buf);
    let mut out = vec![0u8; ct.length() as usize];
    ct.copy_to(&mut out);
    Ok(out)
}

pub(crate) async fn decrypt<'v, 's>(
    strand: &mut Strand<'v, 's>,
    key: &[u8],
    iv: &[u8; 16],
    ciphertext: &[u8],
) -> Result<'v, 's, Option<Zeroizing<Vec<u8>>>> {
    if ciphertext.is_empty() || !ciphertext.len().is_multiple_of(16) {
        return Ok(None);
    }
    let subtle = subtle_crypto(strand)?;
    let crypto_key = import_aes_cbc_key(strand, &subtle, key, &["decrypt"]).await?;
    let params = aes_cbc_params(strand, iv)?;
    let promise = subtle
        .decrypt_with_object_and_u8_array(&params, &crypto_key, ciphertext)
        .map_err(|e| js_err(strand, e, "failed to decrypt AES-CBC ciphertext"))?;
    let buf = match JsFuture::from(promise).await {
        Ok(buf) => buf,
        Err(e) => {
            if let Some(exc) = e.dyn_ref::<DomException>()
                && exc.name() == "OperationError"
            {
                return Ok(None);
            }
            return Err(js_err(strand, e, "failed to decrypt AES-CBC ciphertext"));
        }
    };
    let pt_js = ZeroizingJsBytes::from_buffer(&buf);
    let mut out = Zeroizing::new(vec![0u8; pt_js.length() as usize]);
    pt_js.copy_to(&mut out);
    Ok(Some(out))
}
