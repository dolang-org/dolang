use dolang::runtime::{Error, Result, Strand, Value, value::View};
use js_sys::{Array, Reflect, Uint8Array};
use wasm_bindgen::{JsCast, JsValue};
use web_sys::{Crypto, DomException, SubtleCrypto};

pub(crate) mod ed25519;
pub(crate) mod hkdf;
pub(crate) mod hmac;

pub(super) fn subtle_crypto<'v, 's>(strand: &mut Strand<'v, 's>) -> Result<'v, 's, SubtleCrypto> {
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

pub(super) fn js_err<'v, 's>(
    strand: &mut Strand<'v, 's>,
    err: JsValue,
    context: &str,
) -> Error<'v, 's> {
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

pub(super) fn key_usages(usages: &[&str]) -> Array {
    let arr = Array::new_with_length(usages.len() as u32);
    for (i, usage) in usages.iter().enumerate() {
        arr.set(i as u32, JsValue::from_str(usage));
    }
    arr
}

pub(super) fn message_to_u8_array<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: &Value<'v>,
) -> Result<'v, 's, Uint8Array> {
    match value.view(strand.vm()) {
        View::Str(s) => Ok(strand.access(|x| Uint8Array::from(s.as_str(x).as_bytes()))),
        View::Bin(b) => Ok(strand.access(|x| Uint8Array::from(b.as_slice(x)))),
        _ => Err(Error::type_error(strand, "expected Str or Bin")),
    }
}
