use dolang::runtime::{Result, Strand};
use wasm_bindgen_futures::JsFuture;

use super::{js_err, subtle_crypto};
use crate::crypto::rsa::HashAlgorithm;

pub(crate) async fn hash<'v, 's>(
    strand: &mut Strand<'v, 's>,
    alg: HashAlgorithm,
    data: &[u8],
) -> Result<'v, 's, Vec<u8>> {
    let subtle = subtle_crypto(strand)?;
    let alg_name = match alg {
        HashAlgorithm::Sha256 => "SHA-256",
        HashAlgorithm::Sha384 => "SHA-384",
        HashAlgorithm::Sha512 => "SHA-512",
    };
    let input = js_sys::Uint8Array::from(data);
    let promise = subtle
        .digest_with_str_and_buffer_source(alg_name, &input)
        .map_err(|e| js_err(strand, e, "failed to compute digest"))?;
    let result = JsFuture::from(promise)
        .await
        .map_err(|e| js_err(strand, e, "failed to compute digest"))?;
    Ok(js_sys::Uint8Array::new(&result).to_vec())
}
