use cryptokit::p256::{
    P256KeyAgreementPrivateKey, P256KeyAgreementPublicKey, P256SigningPrivateKey,
    P256SigningPublicKey,
};
use dolang::runtime::{Error, Result, Strand, Value, value::View};
use subtle::ConstantTimeEq;
use zeroize::{Zeroize, Zeroizing};

use super::cryptokit_err;
use crate::{
    crypto::key_format::{
        P256_COMPRESSED_POINT_LEN, P256_POINT_LEN, P256_SCALAR_LEN, P256_SIG_LEN,
        is_valid_p256_scalar,
    },
    crypto_backend::offload::{BackendError, BackendResult},
};

pub(crate) struct InnerPublicKey {
    key: P256SigningPublicKey,
    bytes: [u8; P256_POINT_LEN],
}

// SAFETY: Apple CryptoKit `P256.Signing.PublicKey` is an immutable `Sendable`
// value with no thread affinity; exclusive access is enforced by `KeySlot<T>`.
unsafe impl Send for InnerPublicKey {}

pub(crate) struct InnerPrivateKey {
    private_key: P256SigningPrivateKey,
    public_key: P256SigningPublicKey,
    scalar: [u8; P256_SCALAR_LEN],
    public_bytes: [u8; P256_POINT_LEN],
}

// SAFETY: Apple CryptoKit `P256.Signing.PrivateKey` is an immutable `Sendable`
// value with no thread affinity; exclusive access is enforced by `KeySlot<T>`.
unsafe impl Send for InnerPrivateKey {}

impl Drop for InnerPrivateKey {
    fn drop(&mut self) {
        self.scalar.zeroize();
    }
}

fn slice_to_32<'v, 's>(
    strand: &mut Strand<'v, 's>,
    bytes: &[u8],
    label: &str,
) -> Result<'v, 's, [u8; P256_SCALAR_LEN]> {
    bytes.try_into().map_err(|_| {
        Error::runtime(
            strand,
            format!("exported P-256 {label} has unexpected length"),
        )
    })
}

fn slice_to_65<'v, 's>(
    strand: &mut Strand<'v, 's>,
    bytes: &[u8],
    label: &str,
) -> Result<'v, 's, [u8; P256_POINT_LEN]> {
    bytes.try_into().map_err(|_| {
        Error::runtime(
            strand,
            format!("exported P-256 {label} has unexpected length"),
        )
    })
}

impl InnerPublicKey {
    pub(crate) async fn from_bytes<'v, 's>(
        strand: &mut Strand<'v, 's>,
        bytes: &[u8],
    ) -> Result<'v, 's, Self> {
        let key = match (bytes.len(), bytes.first().copied()) {
            (P256_POINT_LEN, Some(0x04)) => {
                P256SigningPublicKey::from_x963_representation(bytes)
                    .map_err(|e| Error::data(strand, format!("invalid P-256 public key: {e}")))?
            }
            (P256_COMPRESSED_POINT_LEN, Some(0x02 | 0x03)) => {
                P256SigningPublicKey::from_compressed_representation(bytes)
                    .map_err(|e| Error::data(strand, format!("invalid P-256 public key: {e}")))?
            }
            _ => {
                return Err(Error::data(
                    strand,
                    "P-256 public key must be a 65-byte uncompressed (0x04) or 33-byte compressed (0x02/0x03) SEC1 point",
                ));
            }
        };
        let x963 = key
            .x963_representation()
            .map_err(|e| cryptokit_err(strand, e, "failed to export P-256 public key"))?;
        let canonical = slice_to_65(strand, &x963, "public key")?;
        Ok(Self {
            key,
            bytes: canonical,
        })
    }

    pub(crate) fn as_bytes(&self) -> &[u8; P256_POINT_LEN] {
        &self.bytes
    }

    pub(crate) fn verify_inline<'v, 's>(
        &self,
        strand: &mut Strand<'v, 's>,
        message: &Value<'v>,
        signature: [u8; P256_SIG_LEN],
    ) -> Result<'v, 's, bool> {
        let res = match message.view(strand.vm()) {
            View::Str(s) => strand.access(|x| self.key.verify(s.as_str(x).as_bytes(), &signature)),
            View::Bin(b) => strand.access(|x| self.key.verify(b.as_slice(x), &signature)),
            _ => return Err(Error::type_error(strand, "expected Str or Bin")),
        };
        res.map_err(|e| cryptokit_err(strand, e, "failed to verify P-256 signature"))
    }

    pub(crate) fn verify_bytes(
        &self,
        message: &[u8],
        signature: [u8; P256_SIG_LEN],
    ) -> BackendResult<bool> {
        self.key
            .verify(message, &signature)
            .map_err(|e| BackendError::runtime(format!("failed to verify P-256 signature: {e}")))
    }
}

impl InnerPrivateKey {
    pub(crate) async fn from_scalar<'v, 's>(
        strand: &mut Strand<'v, 's>,
        scalar: &mut [u8; P256_SCALAR_LEN],
        expected_pub: Option<[u8; P256_POINT_LEN]>,
    ) -> Result<'v, 's, Self> {
        let own_scalar = Zeroizing::new(*scalar);
        scalar.zeroize();
        if !is_valid_p256_scalar(&own_scalar) {
            return Err(Error::data(
                strand,
                "P-256 private scalar is out of range (must satisfy 1 <= d < n)",
            ));
        }
        let private_key = P256SigningPrivateKey::from_raw_representation(own_scalar.as_slice())
            .map_err(|e| Error::data(strand, format!("invalid P-256 private key: {e}")))?;
        let public_key = private_key
            .public_key()
            .map_err(|e| cryptokit_err(strand, e, "failed to derive P-256 public key"))?;
        let x963 = public_key
            .x963_representation()
            .map_err(|e| cryptokit_err(strand, e, "failed to export P-256 public key"))?;
        let public_bytes = slice_to_65(strand, &x963, "public key")?;
        if let Some(expected) = expected_pub
            && !bool::from(public_bytes.ct_eq(&expected))
        {
            return Err(Error::data(
                strand,
                "public key in encoded private key does not match private scalar",
            ));
        }
        Ok(Self {
            private_key,
            public_key,
            scalar: *own_scalar,
            public_bytes,
        })
    }

    pub(crate) async fn generate<'v, 's>(strand: &mut Strand<'v, 's>) -> Result<'v, 's, Self> {
        let private_key = P256SigningPrivateKey::generate()
            .map_err(|e| cryptokit_err(strand, e, "failed to generate P-256 key"))?;
        let scalar = Zeroizing::new(slice_to_32(
            strand,
            private_key.raw_representation(),
            "private key",
        )?);
        let public_key = private_key
            .public_key()
            .map_err(|e| cryptokit_err(strand, e, "failed to derive P-256 public key"))?;
        let x963 = public_key
            .x963_representation()
            .map_err(|e| cryptokit_err(strand, e, "failed to export P-256 public key"))?;
        let public_bytes = slice_to_65(strand, &x963, "public key")?;
        Ok(Self {
            private_key,
            public_key,
            scalar: *scalar,
            public_bytes,
        })
    }

    pub(crate) fn public_key<'v, 's>(
        &self,
        _strand: &mut Strand<'v, 's>,
    ) -> Result<'v, 's, InnerPublicKey> {
        Ok(InnerPublicKey {
            key: self.public_key.clone(),
            bytes: self.public_bytes,
        })
    }

    pub(crate) fn public_key_bytes(&self) -> [u8; P256_POINT_LEN] {
        self.public_bytes
    }

    pub(crate) fn as_bytes(&self) -> &[u8; P256_SCALAR_LEN] {
        &self.scalar
    }

    pub(crate) fn sign_inline<'v, 's>(
        &self,
        strand: &mut Strand<'v, 's>,
        message: &Value<'v>,
    ) -> Result<'v, 's, [u8; P256_SIG_LEN]> {
        let res = match message.view(strand.vm()) {
            View::Str(s) => strand.access(|x| self.private_key.sign(s.as_str(x).as_bytes())),
            View::Bin(b) => strand.access(|x| self.private_key.sign(b.as_slice(x))),
            _ => return Err(Error::type_error(strand, "expected Str or Bin")),
        };
        let sig = res.map_err(|e| cryptokit_err(strand, e, "failed to sign message"))?;
        sig.try_into()
            .map_err(|_| Error::runtime(strand, "P-256 signature has unexpected length"))
    }

    pub(crate) fn sign_bytes(&self, message: &[u8]) -> BackendResult<[u8; P256_SIG_LEN]> {
        let sig = self
            .private_key
            .sign(message)
            .map_err(|e| BackendError::runtime(format!("failed to sign message: {e}")))?;
        sig.try_into()
            .map_err(|_| BackendError::runtime("P-256 signature has unexpected length"))
    }

    pub(crate) fn shared_secret_inline<'v, 's>(
        &self,
        strand: &mut Strand<'v, 's>,
        peer: &InnerPublicKey,
    ) -> Result<'v, 's, Zeroizing<[u8; P256_SCALAR_LEN]>> {
        let priv_ka =
            P256KeyAgreementPrivateKey::from_raw_representation(self.scalar.as_slice())
                .map_err(|e| cryptokit_err(strand, e, "failed to import P-256 ECDH private key"))?;
        let peer_ka = P256KeyAgreementPublicKey::from_x963_representation(peer.bytes)
            .map_err(|e| cryptokit_err(strand, e, "failed to import P-256 ECDH peer key"))?;
        let shared = priv_ka
            .shared_secret(&peer_ka)
            .map_err(|e| cryptokit_err(strand, e, "failed to derive P-256 shared secret"))?;
        let raw = Zeroizing::new(shared.hazmat_raw_bytes());
        let mut out = Zeroizing::new([0u8; P256_SCALAR_LEN]);
        if raw.len() != P256_SCALAR_LEN {
            return Err(Error::runtime(
                strand,
                "P-256 ECDH shared secret has unexpected length",
            ));
        }
        out.copy_from_slice(&raw);
        Ok(out)
    }
}
