#[cfg(feature = "crypto")]
pub(crate) mod aes_cbc;
#[cfg(feature = "crypto")]
pub(crate) mod aes_ctr;
#[cfg(feature = "crypto")]
pub(crate) mod aes_gcm;
#[cfg(feature = "digest")]
pub(crate) mod digest;
#[cfg(feature = "crypto")]
pub(crate) mod ed25519;
#[cfg(feature = "crypto")]
pub(crate) mod hash;
#[cfg(feature = "crypto")]
pub(crate) mod hkdf;
#[cfg(feature = "crypto")]
pub(crate) mod hmac;
#[cfg(feature = "crypto")]
pub(crate) mod p256;
#[cfg(feature = "crypto")]
pub(crate) mod pbkdf2;
#[cfg(feature = "crypto")]
pub(crate) mod rsa;
#[cfg(feature = "crypto")]
pub(crate) mod x25519;

#[cfg(feature = "crypto")]
pub(crate) fn random_bytes<'v, 's>(
    strand: &mut dolang::runtime::Strand<'v, 's>,
    out: &mut [u8],
) -> dolang::runtime::Result<'v, 's, ()> {
    use wasm_bindgen::{JsCast, JsValue};
    if out.is_empty() {
        return Ok(());
    }
    let crypto = js_sys::Reflect::get(&js_sys::global(), &JsValue::from_str("crypto"))
        .map_err(|e| js_err(strand, e, "failed to access global crypto"))?;
    let crypto = crypto.dyn_into::<web_sys::Crypto>().map_err(|_| {
        dolang::runtime::Error::unsupported(strand, "Web Crypto API (crypto.getRandomValues)")
    })?;
    // WebCrypto getRandomValues throws QuotaExceededError for buffers > 65536 bytes.
    for chunk in out.chunks_mut(65_536) {
        crypto
            .get_random_values_with_u8_array(chunk)
            .map_err(|e| js_err(strand, e, "failed to generate random bytes"))?;
    }
    Ok(())
}

/// RAII guard for a JS `Uint8Array` containing secret bytes that zeroes the
/// buffer on drop (including early returns, errors, and future cancellation).
#[cfg(feature = "crypto")]
pub(super) struct ZeroizingJsBytes(js_sys::Uint8Array);

#[cfg(feature = "crypto")]
impl ZeroizingJsBytes {
    pub(super) fn from_slice(bytes: &[u8]) -> Self {
        Self(js_sys::Uint8Array::from(bytes))
    }

    pub(super) fn from_buffer(buf: &wasm_bindgen::JsValue) -> Self {
        Self(js_sys::Uint8Array::new(buf))
    }
}

#[cfg(feature = "crypto")]
impl std::ops::Deref for ZeroizingJsBytes {
    type Target = js_sys::Uint8Array;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[cfg(feature = "crypto")]
impl Drop for ZeroizingJsBytes {
    fn drop(&mut self) {
        self.0.fill(0, 0, self.0.length());
    }
}

#[cfg(feature = "crypto")]
pub(super) fn subtle_crypto<'v, 's>(
    strand: &mut dolang::runtime::Strand<'v, 's>,
) -> dolang::runtime::Result<'v, 's, web_sys::SubtleCrypto> {
    use wasm_bindgen::{JsCast, JsValue};
    let crypto = js_sys::Reflect::get(&js_sys::global(), &JsValue::from_str("crypto"))
        .map_err(|e| js_err(strand, e, "failed to access global crypto"))?;
    let crypto = crypto.dyn_into::<web_sys::Crypto>().map_err(|_| {
        dolang::runtime::Error::unsupported(strand, "Web Crypto API (SubtleCrypto)")
    })?;
    // `crypto.subtle` is `undefined` outside a secure context.
    let subtle = js_sys::Reflect::get(&crypto, &JsValue::from_str("subtle"))
        .map_err(|e| js_err(strand, e, "failed to access crypto.subtle"))?;
    subtle
        .dyn_into::<web_sys::SubtleCrypto>()
        .map_err(|_| dolang::runtime::Error::unsupported(strand, "Web Crypto API (SubtleCrypto)"))
}

#[cfg(feature = "crypto")]
pub(super) fn js_err<'v, 's>(
    strand: &mut dolang::runtime::Strand<'v, 's>,
    err: wasm_bindgen::JsValue,
    context: &str,
) -> dolang::runtime::Error<'v, 's> {
    use dolang::runtime::Error;
    use wasm_bindgen::JsCast;
    if let Some(exc) = err.dyn_ref::<web_sys::DomException>() {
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

#[cfg(feature = "crypto")]
pub(super) fn key_usages(usages: &[&str]) -> js_sys::Array {
    let arr = js_sys::Array::new_with_length(usages.len() as u32);
    for (i, usage) in usages.iter().enumerate() {
        arr.set(i as u32, wasm_bindgen::JsValue::from_str(usage));
    }
    arr
}

#[cfg(feature = "crypto")]
pub(super) fn message_to_u8_array<'v, 's>(
    strand: &mut dolang::runtime::Strand<'v, 's>,
    value: &dolang::runtime::Value<'v>,
) -> dolang::runtime::Result<'v, 's, js_sys::Uint8Array> {
    use dolang::runtime::{Error, value::View};
    match value.view(strand.vm()) {
        View::Str(s) => Ok(strand.access(|x| js_sys::Uint8Array::from(s.as_str(x).as_bytes()))),
        View::Bin(b) => Ok(strand.access(|x| js_sys::Uint8Array::from(b.as_slice(x)))),
        _ => Err(Error::type_error(strand, "expected Str or Bin")),
    }
}
