#[cfg(feature = "digest")]
pub(crate) mod digest;
#[cfg(feature = "crypto")]
pub(crate) mod ed25519;
#[cfg(feature = "crypto")]
pub(crate) mod hkdf;
#[cfg(feature = "crypto")]
pub(crate) mod hmac;

#[cfg(feature = "crypto")]
pub(super) fn cryptokit_err<'v, 's>(
    strand: &mut dolang::runtime::Strand<'v, 's>,
    err: cryptokit::CryptoKitError,
    context: &str,
) -> dolang::runtime::Error<'v, 's> {
    dolang::runtime::Error::runtime(strand, format!("{context}: {err}"))
}
