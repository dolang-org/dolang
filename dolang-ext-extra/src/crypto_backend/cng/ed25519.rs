use dolang::runtime::{Error, Result, Strand, Value, value::View};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use zeroize::Zeroize;

use crate::crypto_backend::offload::BackendResult;

pub(crate) struct InnerPublicKey(VerifyingKey);

pub(crate) struct InnerPrivateKey(SigningKey);

impl InnerPublicKey {
    pub(crate) async fn from_bytes<'v, 's>(
        strand: &mut Strand<'v, 's>,
        bytes: [u8; 32],
    ) -> Result<'v, 's, Self> {
        VerifyingKey::from_bytes(&bytes)
            .map(Self)
            .map_err(|e| Error::data(strand, format!("invalid Ed25519 public key: {e}")))
    }

    pub(crate) fn as_bytes(&self) -> &[u8; 32] {
        self.0.as_bytes()
    }

    pub(crate) fn verify_inline<'v, 's>(
        &self,
        strand: &mut Strand<'v, 's>,
        message: &Value<'v>,
        signature: [u8; 64],
    ) -> Result<'v, 's, bool> {
        let sig = Signature::from_bytes(&signature);
        let valid = match message.view(strand.vm()) {
            View::Str(s) => {
                strand.access(|x| self.0.verify_strict(s.as_str(x).as_bytes(), &sig).is_ok())
            }
            View::Bin(b) => strand.access(|x| self.0.verify_strict(b.as_slice(x), &sig).is_ok()),
            _ => return Err(Error::type_error(strand, "expected Str or Bin")),
        };
        Ok(valid)
    }

    pub(crate) fn verify_bytes(&self, message: &[u8], signature: [u8; 64]) -> BackendResult<bool> {
        let sig = Signature::from_bytes(&signature);
        Ok(self.0.verify_strict(message, &sig).is_ok())
    }
}

impl InnerPrivateKey {
    pub(crate) async fn from_seed<'v, 's>(
        _strand: &mut Strand<'v, 's>,
        seed: &mut [u8; 32],
    ) -> Result<'v, 's, Self> {
        let inner = SigningKey::from_bytes(seed);
        seed.zeroize();
        Ok(Self(inner))
    }

    pub(crate) async fn generate<'v, 's>(strand: &mut Strand<'v, 's>) -> Result<'v, 's, Self> {
        let mut seed = zeroize::Zeroizing::new([0u8; 32]);
        getrandom::fill(&mut *seed)
            .map_err(|e| Error::runtime(strand, format!("failed to generate key: {e}")))?;
        let inner = SigningKey::from_bytes(&seed);
        Ok(Self(inner))
    }

    pub(crate) fn public_key(&self) -> InnerPublicKey {
        InnerPublicKey(self.0.verifying_key())
    }

    pub(crate) fn public_key_bytes(&self) -> [u8; 32] {
        self.0.verifying_key().to_bytes()
    }

    pub(crate) fn as_bytes(&self) -> &[u8; 32] {
        self.0.as_bytes()
    }

    pub(crate) fn sign_inline<'v, 's>(
        &self,
        strand: &mut Strand<'v, 's>,
        message: &Value<'v>,
    ) -> Result<'v, 's, [u8; 64]> {
        let sig = match message.view(strand.vm()) {
            View::Str(s) => strand.access(|x| self.0.sign(s.as_str(x).as_bytes())),
            View::Bin(b) => strand.access(|x| self.0.sign(b.as_slice(x))),
            _ => return Err(Error::type_error(strand, "expected Str or Bin")),
        };
        Ok(sig.to_bytes())
    }

    pub(crate) fn sign_bytes(&self, message: &[u8]) -> BackendResult<[u8; 64]> {
        Ok(self.0.sign(message).to_bytes())
    }
}
