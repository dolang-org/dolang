#[cfg(feature = "crypto")]
pub(crate) mod aes_gcm;
#[cfg(feature = "digest")]
pub(crate) mod digest;
#[cfg(feature = "crypto")]
pub(crate) mod ed25519;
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
pub(crate) fn random_bytes<'v, 's>(
    strand: &mut dolang::runtime::Strand<'v, 's>,
    out: &mut [u8],
) -> dolang::runtime::Result<'v, 's, ()> {
    openssl::rand::rand_bytes(out)
        .map_err(|e| openssl_err(strand, e, "failed to generate random bytes"))
}

#[cfg(feature = "crypto")]
pub(super) fn openssl_err<'v, 's>(
    strand: &mut dolang::runtime::Strand<'v, 's>,
    err: openssl::error::ErrorStack,
    context: &str,
) -> dolang::runtime::Error<'v, 's> {
    dolang::runtime::Error::runtime(strand, format!("{context}: {err}"))
}
