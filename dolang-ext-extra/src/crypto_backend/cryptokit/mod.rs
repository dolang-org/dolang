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
    _strand: &mut dolang::runtime::Strand<'v, 's>,
    out: &mut [u8],
) -> dolang::runtime::Result<'v, 's, ()> {
    unsafe extern "C" {
        fn arc4random_buf(buf: *mut std::ffi::c_void, nbytes: usize);
    }
    // SAFETY: `out` is a valid, exclusively borrowed buffer of `out.len()` bytes.
    unsafe {
        arc4random_buf(out.as_mut_ptr().cast(), out.len());
    }
    Ok(())
}

#[cfg(feature = "crypto")]
pub(super) fn cryptokit_err<'v, 's>(
    strand: &mut dolang::runtime::Strand<'v, 's>,
    err: cryptokit::CryptoKitError,
    context: &str,
) -> dolang::runtime::Error<'v, 's> {
    dolang::runtime::Error::runtime(strand, format!("{context}: {err}"))
}
