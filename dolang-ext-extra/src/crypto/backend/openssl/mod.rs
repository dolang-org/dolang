use dolang::runtime::{Error, Strand};
use openssl::error::ErrorStack;

pub(crate) mod ed25519;

pub(super) fn openssl_err<'v, 's>(
    strand: &mut Strand<'v, 's>,
    err: ErrorStack,
    context: &str,
) -> Error<'v, 's> {
    Error::runtime(strand, format!("{context}: {err}"))
}
