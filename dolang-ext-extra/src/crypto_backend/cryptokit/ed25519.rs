use cryptokit::curve25519::{Ed25519PrivateKey, Ed25519PublicKey};
use dolang::runtime::{Error, Result, Strand, Value, value::View};
use zeroize::Zeroize;

use super::cryptokit_err;
use crate::crypto_backend::offload::{BackendError, BackendResult};

pub(crate) struct InnerPublicKey {
    key: Ed25519PublicKey,
    bytes: [u8; 32],
}

// SAFETY: Apple CryptoKit `Curve25519.Signing.PublicKey` is an immutable
// `Sendable` value with no thread affinity; exclusive access is enforced by
// `KeySlot<T>`.
unsafe impl Send for InnerPublicKey {}

pub(crate) struct InnerPrivateKey {
    private_key: Ed25519PrivateKey,
    public_key: Ed25519PublicKey,
    seed: [u8; 32],
    public_bytes: [u8; 32],
}

// SAFETY: Apple CryptoKit `Curve25519.Signing.PrivateKey` is an immutable
// `Sendable` value with no thread affinity; exclusive access is enforced by
// `KeySlot<T>`.
unsafe impl Send for InnerPrivateKey {}

impl Drop for InnerPrivateKey {
    fn drop(&mut self) {
        self.seed.zeroize();
    }
}

fn slice_to_32<'v, 's>(
    strand: &mut Strand<'v, 's>,
    bytes: &[u8],
    label: &str,
) -> Result<'v, 's, [u8; 32]> {
    bytes.try_into().map_err(|_| {
        Error::runtime(
            strand,
            format!("exported Ed25519 {label} has unexpected length"),
        )
    })
}

impl InnerPublicKey {
    pub(crate) async fn from_bytes<'v, 's>(
        strand: &mut Strand<'v, 's>,
        bytes: [u8; 32],
    ) -> Result<'v, 's, Self> {
        let key = Ed25519PublicKey::from_raw_representation(bytes)
            .map_err(|e| Error::data(strand, format!("invalid Ed25519 public key: {e}")))?;
        Ok(Self { key, bytes })
    }

    pub(crate) fn as_bytes(&self) -> &[u8; 32] {
        &self.bytes
    }

    pub(crate) fn verify_inline<'v, 's>(
        &self,
        strand: &mut Strand<'v, 's>,
        message: &Value<'v>,
        signature: [u8; 64],
    ) -> Result<'v, 's, bool> {
        let res = match message.view(strand.vm()) {
            View::Str(s) => strand.access(|x| self.key.verify(s.as_str(x).as_bytes(), &signature)),
            View::Bin(b) => strand.access(|x| self.key.verify(b.as_slice(x), &signature)),
            _ => return Err(Error::type_error(strand, "expected Str or Bin")),
        };
        res.map_err(|e| cryptokit_err(strand, e, "failed to verify Ed25519 signature"))
    }

    pub(crate) fn verify_bytes(&self, message: &[u8], signature: [u8; 64]) -> BackendResult<bool> {
        self.key
            .verify(message, &signature)
            .map_err(|e| BackendError::runtime(format!("failed to verify Ed25519 signature: {e}")))
    }
}

impl InnerPrivateKey {
    pub(crate) async fn from_seed<'v, 's>(
        strand: &mut Strand<'v, 's>,
        seed: &mut [u8; 32],
    ) -> Result<'v, 's, Self> {
        let own_seed = zeroize::Zeroizing::new(*seed);
        seed.zeroize();
        let private_key = Ed25519PrivateKey::from_raw_representation(own_seed.as_slice())
            .map_err(|e| Error::data(strand, format!("invalid Ed25519 private key: {e}")))?;
        let public_key = private_key
            .public_key()
            .map_err(|e| cryptokit_err(strand, e, "failed to derive Ed25519 public key"))?;
        let public_bytes = slice_to_32(strand, public_key.raw_representation(), "public key")?;
        Ok(Self {
            private_key,
            public_key,
            seed: *own_seed,
            public_bytes,
        })
    }

    pub(crate) async fn generate<'v, 's>(strand: &mut Strand<'v, 's>) -> Result<'v, 's, Self> {
        let private_key = Ed25519PrivateKey::generate()
            .map_err(|e| cryptokit_err(strand, e, "failed to generate key"))?;
        let seed = zeroize::Zeroizing::new(slice_to_32(
            strand,
            private_key.raw_representation(),
            "private key",
        )?);
        let public_key = private_key
            .public_key()
            .map_err(|e| cryptokit_err(strand, e, "failed to derive Ed25519 public key"))?;
        let public_bytes = slice_to_32(strand, public_key.raw_representation(), "public key")?;
        Ok(Self {
            private_key,
            public_key,
            seed: *seed,
            public_bytes,
        })
    }

    pub(crate) fn public_key(&self) -> InnerPublicKey {
        InnerPublicKey {
            key: self.public_key.clone(),
            bytes: self.public_bytes,
        }
    }

    pub(crate) fn public_key_bytes(&self) -> [u8; 32] {
        self.public_bytes
    }

    pub(crate) fn as_bytes(&self) -> &[u8; 32] {
        &self.seed
    }

    pub(crate) fn sign_inline<'v, 's>(
        &self,
        strand: &mut Strand<'v, 's>,
        message: &Value<'v>,
    ) -> Result<'v, 's, [u8; 64]> {
        let res = match message.view(strand.vm()) {
            View::Str(s) => strand.access(|x| self.private_key.sign(s.as_str(x).as_bytes())),
            View::Bin(b) => strand.access(|x| self.private_key.sign(b.as_slice(x))),
            _ => return Err(Error::type_error(strand, "expected Str or Bin")),
        };
        let sig = res.map_err(|e| cryptokit_err(strand, e, "failed to sign message"))?;
        sig.try_into()
            .map_err(|_| Error::runtime(strand, "Ed25519 signature has unexpected length"))
    }

    pub(crate) fn sign_bytes(&self, message: &[u8]) -> BackendResult<[u8; 64]> {
        let sig = self
            .private_key
            .sign(message)
            .map_err(|e| BackendError::runtime(format!("failed to sign message: {e}")))?;
        sig.try_into()
            .map_err(|_| BackendError::runtime("Ed25519 signature has unexpected length"))
    }
}
