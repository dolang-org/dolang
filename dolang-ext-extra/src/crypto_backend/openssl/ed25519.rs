use dolang::runtime::{Error, Result, Strand, Value, value::View};
use openssl::{
    pkey::{Id, PKey, Private, Public},
    sign::{Signer, Verifier},
};
use zeroize::Zeroize;

use super::openssl_err;
use crate::crypto_backend::offload::{BackendError, BackendResult};

pub(crate) struct InnerPublicKey {
    key: PKey<Public>,
    bytes: [u8; 32],
}

pub(crate) struct InnerPrivateKey {
    private_key: PKey<Private>,
    public_key: PKey<Public>,
    seed: [u8; 32],
    public_bytes: [u8; 32],
}

impl Drop for InnerPrivateKey {
    fn drop(&mut self) {
        self.seed.zeroize();
    }
}

fn raw_key_32<'v, 's>(
    strand: &mut Strand<'v, 's>,
    mut raw: Vec<u8>,
    zeroize_raw: bool,
    label: &str,
) -> Result<'v, 's, [u8; 32]> {
    if raw.len() != 32 {
        if zeroize_raw {
            raw.zeroize();
        }
        return Err(Error::runtime(
            strand,
            format!("exported Ed25519 {label} has unexpected length"),
        ));
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&raw);
    if zeroize_raw {
        raw.zeroize();
    }
    Ok(out)
}

impl InnerPublicKey {
    pub(crate) async fn from_bytes<'v, 's>(
        strand: &mut Strand<'v, 's>,
        bytes: [u8; 32],
    ) -> Result<'v, 's, Self> {
        let key = PKey::public_key_from_raw_bytes(&bytes, Id::ED25519)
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
        let mut verifier = Verifier::new_without_digest(&self.key)
            .map_err(|e| openssl_err(strand, e, "failed to verify Ed25519 signature"))?;
        let res = match message.view(strand.vm()) {
            View::Str(s) => {
                strand.access(|x| verifier.verify_oneshot(&signature, s.as_str(x).as_bytes()))
            }
            View::Bin(b) => strand.access(|x| verifier.verify_oneshot(&signature, b.as_slice(x))),
            _ => return Err(Error::type_error(strand, "expected Str or Bin")),
        };
        res.map_err(|e| openssl_err(strand, e, "failed to verify Ed25519 signature"))
    }

    pub(crate) fn verify_bytes(&self, message: &[u8], signature: [u8; 64]) -> BackendResult<bool> {
        let mut verifier = Verifier::new_without_digest(&self.key).map_err(|e| {
            BackendError::runtime(format!("failed to verify Ed25519 signature: {e}"))
        })?;
        verifier
            .verify_oneshot(&signature, message)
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
        let private_key = PKey::private_key_from_raw_bytes(&*own_seed, Id::ED25519)
            .map_err(|e| Error::data(strand, format!("invalid Ed25519 private key: {e}")))?;
        let raw_pub = private_key
            .raw_public_key()
            .map_err(|e| openssl_err(strand, e, "failed to export Ed25519 public key"))?;
        let public_bytes = raw_key_32(strand, raw_pub, false, "public key")?;
        let public_key = PKey::public_key_from_raw_bytes(&public_bytes, Id::ED25519)
            .map_err(|e| openssl_err(strand, e, "failed to import Ed25519 public key"))?;
        Ok(Self {
            private_key,
            public_key,
            seed: *own_seed,
            public_bytes,
        })
    }

    pub(crate) async fn generate<'v, 's>(strand: &mut Strand<'v, 's>) -> Result<'v, 's, Self> {
        let private_key = PKey::generate_ed25519()
            .map_err(|e| openssl_err(strand, e, "failed to generate key"))?;
        let raw_priv = private_key
            .raw_private_key()
            .map_err(|e| openssl_err(strand, e, "failed to export Ed25519 private key"))?;
        let seed = zeroize::Zeroizing::new(raw_key_32(strand, raw_priv, true, "private key")?);
        let raw_pub = private_key
            .raw_public_key()
            .map_err(|e| openssl_err(strand, e, "failed to export Ed25519 public key"))?;
        let public_bytes = raw_key_32(strand, raw_pub, false, "public key")?;
        let public_key = PKey::public_key_from_raw_bytes(&public_bytes, Id::ED25519)
            .map_err(|e| openssl_err(strand, e, "failed to import Ed25519 public key"))?;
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
        let mut signer = Signer::new_without_digest(&self.private_key)
            .map_err(|e| openssl_err(strand, e, "failed to sign message"))?;
        let mut sig = [0u8; 64];
        let res = match message.view(strand.vm()) {
            View::Str(s) => {
                strand.access(|x| signer.sign_oneshot(&mut sig, s.as_str(x).as_bytes()))
            }
            View::Bin(b) => strand.access(|x| signer.sign_oneshot(&mut sig, b.as_slice(x))),
            _ => return Err(Error::type_error(strand, "expected Str or Bin")),
        };
        let len = res.map_err(|e| openssl_err(strand, e, "failed to sign message"))?;
        if len != 64 {
            return Err(Error::runtime(
                strand,
                "Ed25519 signature has unexpected length",
            ));
        }
        Ok(sig)
    }

    pub(crate) fn sign_bytes(&self, message: &[u8]) -> BackendResult<[u8; 64]> {
        let mut signer = Signer::new_without_digest(&self.private_key)
            .map_err(|e| BackendError::runtime(format!("failed to sign message: {e}")))?;
        let mut sig = [0u8; 64];
        let len = signer
            .sign_oneshot(&mut sig, message)
            .map_err(|e| BackendError::runtime(format!("failed to sign message: {e}")))?;
        if len != 64 {
            return Err(BackendError::runtime(
                "Ed25519 signature has unexpected length",
            ));
        }
        Ok(sig)
    }
}
