// Windows CNG (`BCrypt*` / `NCrypt*`) backend.
//
// CNG exposes no Ed25519/EdDSA algorithm, so `ed25519` delegates to
// `ed25519-dalek` and `getrandom` while `hmac` and `hkdf` delegate to CNG
// (`BCrypt*`).

pub(crate) mod ed25519;
pub(crate) mod hkdf;
pub(crate) mod hmac;

#[cfg(windows)]
pub(super) fn bcrypt_err<'v, 's>(
    strand: &mut dolang::runtime::Strand<'v, 's>,
    status: i32,
    context: &str,
) -> dolang::runtime::Error<'v, 's> {
    dolang::runtime::Error::runtime(strand, format!("{context}: NTSTATUS {status:#010x}"))
}
