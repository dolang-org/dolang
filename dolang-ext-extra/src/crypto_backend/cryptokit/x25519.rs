use cryptokit::curve25519::{X25519PrivateKey, X25519PublicKey};
use dolang::runtime::{Error, Result, Strand};
use subtle::ConstantTimeEq;
use zeroize::{Zeroize, Zeroizing};

use super::cryptokit_err;

pub(crate) struct InnerPublicKey {
    key: X25519PublicKey,
    bytes: [u8; 32],
}

pub(crate) struct InnerPrivateKey {
    private_key: X25519PrivateKey,
    public_key: X25519PublicKey,
    raw: [u8; 32],
    public_bytes: [u8; 32],
}

impl Drop for InnerPrivateKey {
    fn drop(&mut self) {
        self.raw.zeroize();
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
            format!("exported X25519 {label} has unexpected length"),
        )
    })
}

impl InnerPublicKey {
    pub(crate) async fn from_bytes<'v, 's>(
        strand: &mut Strand<'v, 's>,
        bytes: [u8; 32],
    ) -> Result<'v, 's, Self> {
        let key = X25519PublicKey::from_raw_representation(bytes)
            .map_err(|e| Error::data(strand, format!("invalid X25519 public key: {e}")))?;
        Ok(Self { key, bytes })
    }

    pub(crate) fn as_bytes(&self) -> &[u8; 32] {
        &self.bytes
    }
}

impl InnerPrivateKey {
    pub(crate) async fn from_bytes<'v, 's>(
        strand: &mut Strand<'v, 's>,
        raw: &mut [u8; 32],
    ) -> Result<'v, 's, Self> {
        let own_raw = Zeroizing::new(*raw);
        raw.zeroize();
        let private_key = X25519PrivateKey::from_raw_representation(own_raw.as_slice())
            .map_err(|e| Error::data(strand, format!("invalid X25519 private key: {e}")))?;
        let public_key = private_key
            .public_key()
            .map_err(|e| cryptokit_err(strand, e, "failed to derive X25519 public key"))?;
        let public_bytes = slice_to_32(strand, public_key.raw_representation(), "public key")?;
        Ok(Self {
            private_key,
            public_key,
            raw: *own_raw,
            public_bytes,
        })
    }

    pub(crate) async fn generate<'v, 's>(strand: &mut Strand<'v, 's>) -> Result<'v, 's, Self> {
        let private_key = X25519PrivateKey::generate()
            .map_err(|e| cryptokit_err(strand, e, "failed to generate key"))?;
        let raw = Zeroizing::new(slice_to_32(
            strand,
            private_key.raw_representation(),
            "private key",
        )?);
        let public_key = private_key
            .public_key()
            .map_err(|e| cryptokit_err(strand, e, "failed to derive X25519 public key"))?;
        let public_bytes = slice_to_32(strand, public_key.raw_representation(), "public key")?;
        Ok(Self {
            private_key,
            public_key,
            raw: *raw,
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
        &self.raw
    }

    pub(crate) async fn shared_secret<'v, 's>(
        &self,
        strand: &mut Strand<'v, 's>,
        peer: &InnerPublicKey,
    ) -> Result<'v, 's, Zeroizing<[u8; 32]>> {
        let shared = self.private_key.shared_secret(&peer.key).map_err(|e| {
            Error::data(
                strand,
                format!("X25519 key agreement failed (low-order peer public key): {e}"),
            )
        })?;
        let raw = shared.hazmat_raw_bytes();
        let arr: [u8; 32] = raw
            .as_slice()
            .try_into()
            .map_err(|_| Error::runtime(strand, "X25519 shared secret has unexpected length"))?;
        let secret = Zeroizing::new(arr);
        if bool::from(secret.ct_eq(&[0u8; 32])) {
            return Err(Error::data(
                strand,
                "X25519 shared secret is all-zero (low-order peer public key)",
            ));
        }
        Ok(secret)
    }
}
