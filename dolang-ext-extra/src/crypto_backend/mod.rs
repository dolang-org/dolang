#[cfg(feature = "crypto")]
pub(crate) mod offload;

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
mod js;
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
pub(crate) use js::*;

#[cfg(target_os = "macos")]
mod cryptokit;
#[cfg(target_os = "macos")]
pub(crate) use cryptokit::*;

#[cfg(target_os = "windows")]
mod cng;
#[cfg(target_os = "windows")]
pub(crate) use cng::*;

#[cfg(not(any(
    target_os = "windows",
    target_os = "macos",
    all(target_arch = "wasm32", target_os = "unknown"),
)))]
mod openssl;
#[cfg(not(any(
    target_os = "windows",
    target_os = "macos",
    all(target_arch = "wasm32", target_os = "unknown"),
)))]
pub(crate) use openssl::*;

#[cfg(all(
    feature = "crypto",
    not(all(target_arch = "wasm32", target_os = "unknown"))
))]
pub(crate) fn pkcs7_pad(plaintext: &[u8]) -> zeroize::Zeroizing<Vec<u8>> {
    const BLOCK: usize = 16;
    let pad_len = BLOCK - (plaintext.len() % BLOCK);
    let mut out = zeroize::Zeroizing::new(Vec::with_capacity(plaintext.len() + pad_len));
    out.extend_from_slice(plaintext);
    out.resize(plaintext.len() + pad_len, pad_len as u8);
    out
}

#[cfg(all(
    feature = "crypto",
    not(all(target_arch = "wasm32", target_os = "unknown"))
))]
pub(crate) fn pkcs7_unpad(buf: &mut zeroize::Zeroizing<Vec<u8>>) -> bool {
    use subtle::{Choice, ConstantTimeEq};

    const BLOCK: usize = 16;
    if buf.is_empty() || !buf.len().is_multiple_of(BLOCK) {
        return false;
    }
    let pad = buf[buf.len() - 1];
    // `pad` must be in 1..=16: `(pad - 1) & !0x0f == 0`.
    let mut valid = (pad.wrapping_sub(1) & !0x0f).ct_eq(&0);
    let tail = &buf[buf.len() - BLOCK..];
    for (i, &b) in tail.iter().enumerate() {
        let pos_from_end = (BLOCK - i) as u8;
        let in_pad =
            Choice::from((((i16::from(pad) - i16::from(pos_from_end)) >> 8) as u8 & 1) ^ 1);
        let byte_ok = b.ct_eq(&pad);
        valid &= !in_pad | byte_ok;
    }
    if bool::from(valid) {
        let new_len = buf.len() - usize::from(pad);
        buf.truncate(new_len);
        true
    } else {
        false
    }
}
