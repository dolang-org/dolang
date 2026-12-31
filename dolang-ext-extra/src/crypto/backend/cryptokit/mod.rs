use cryptokit::CryptoKitError;
use dolang::runtime::{Error, Strand};

pub(crate) mod ed25519;

pub(super) fn cryptokit_err<'v, 's>(
    strand: &mut Strand<'v, 's>,
    err: CryptoKitError,
    context: &str,
) -> Error<'v, 's> {
    Error::runtime(strand, format!("{context}: {err}"))
}
