use cryptokit::CryptoKitError;
use dolang::runtime::{Error, Strand};

pub(crate) mod ed25519;
pub(crate) mod hkdf;
pub(crate) mod hmac;

pub(super) fn cryptokit_err<'v, 's>(
    strand: &mut Strand<'v, 's>,
    err: CryptoKitError,
    context: &str,
) -> Error<'v, 's> {
    Error::runtime(strand, format!("{context}: {err}"))
}
