// Windows CNG (`BCrypt*` / `NCrypt*`) backend.
//
// CNG exposes no Ed25519/EdDSA algorithm, so `ed25519` delegates to
// `ed25519-dalek` and `getrandom` while future algorithms (AES-GCM,
// ChaCha20-Poly1305, P-256, X25519, HKDF, PBKDF2) can live here.

pub(crate) mod ed25519;
