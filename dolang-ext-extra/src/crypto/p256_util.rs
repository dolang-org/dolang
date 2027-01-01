use p256::{PublicKey, SecretKey, elliptic_curve::sec1::ToSec1Point as _};

use crate::crypto::key_format::{P256_POINT_LEN, P256_SCALAR_LEN};

/// Derives the 65-byte uncompressed SEC1 public key `Q = d * G` from a 32-byte
/// big-endian private scalar `d` in constant time using `p256`.
pub(crate) fn public_key_from_scalar(
    scalar: &[u8; P256_SCALAR_LEN],
) -> Option<[u8; P256_POINT_LEN]> {
    let secret = SecretKey::from_slice(scalar).ok()?;
    let encoded = secret.public_key().to_sec1_point(false);
    encoded.as_bytes().try_into().ok()
}

/// Validates a 65-byte uncompressed or 33-byte compressed SEC1 P-256 public key
/// point and returns its canonical 65-byte uncompressed representation (`0x04 || x || y`).
pub(crate) fn normalize_public_key(bytes: &[u8]) -> Option<[u8; P256_POINT_LEN]> {
    let pub_key = PublicKey::from_sec1_bytes(bytes).ok()?;
    let encoded = pub_key.to_sec1_point(false);
    encoded.as_bytes().try_into().ok()
}
