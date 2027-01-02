use dolang::runtime::{Error, Result, Strand};
use openssl::{
    derive::Deriver,
    pkey::{Id, PKey, Private, Public},
};
use subtle::ConstantTimeEq;
use zeroize::{Zeroize, Zeroizing};

use super::openssl_err;

pub(crate) struct InnerPublicKey {
    key: PKey<Public>,
    bytes: [u8; 32],
}

pub(crate) struct InnerPrivateKey {
    private_key: PKey<Private>,
    public_key: PKey<Public>,
    raw: [u8; 32],
    public_bytes: [u8; 32],
}

impl Drop for InnerPrivateKey {
    fn drop(&mut self) {
        self.raw.zeroize();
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
            format!("exported X25519 {label} has unexpected length"),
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
        let key = PKey::public_key_from_raw_bytes(&bytes, Id::X25519)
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
        let private_key = PKey::private_key_from_raw_bytes(&*own_raw, Id::X25519)
            .map_err(|e| Error::data(strand, format!("invalid X25519 private key: {e}")))?;
        let raw_pub = private_key
            .raw_public_key()
            .map_err(|e| openssl_err(strand, e, "failed to export X25519 public key"))?;
        let public_bytes = raw_key_32(strand, raw_pub, false, "public key")?;
        let public_key = PKey::public_key_from_raw_bytes(&public_bytes, Id::X25519)
            .map_err(|e| openssl_err(strand, e, "failed to import X25519 public key"))?;
        Ok(Self {
            private_key,
            public_key,
            raw: *own_raw,
            public_bytes,
        })
    }

    pub(crate) async fn generate<'v, 's>(strand: &mut Strand<'v, 's>) -> Result<'v, 's, Self> {
        let private_key = PKey::generate_x25519()
            .map_err(|e| openssl_err(strand, e, "failed to generate key"))?;
        let raw_priv = private_key
            .raw_private_key()
            .map_err(|e| openssl_err(strand, e, "failed to export X25519 private key"))?;
        let raw = Zeroizing::new(raw_key_32(strand, raw_priv, true, "private key")?);
        let raw_pub = private_key
            .raw_public_key()
            .map_err(|e| openssl_err(strand, e, "failed to export X25519 public key"))?;
        let public_bytes = raw_key_32(strand, raw_pub, false, "public key")?;
        let public_key = PKey::public_key_from_raw_bytes(&public_bytes, Id::X25519)
            .map_err(|e| openssl_err(strand, e, "failed to import X25519 public key"))?;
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
        let mut deriver = Deriver::new(&self.private_key)
            .map_err(|e| openssl_err(strand, e, "failed to initialize X25519 key agreement"))?;
        deriver
            .set_peer(&peer.key)
            .map_err(|e| Error::data(strand, format!("invalid X25519 peer public key: {e}")))?;
        let mut secret = Zeroizing::new([0u8; 32]);
        let len = deriver.derive(&mut *secret).map_err(|e| {
            Error::data(
                strand,
                format!("X25519 key agreement failed (low-order peer public key): {e}"),
            )
        })?;
        if len != 32 {
            return Err(Error::runtime(
                strand,
                "X25519 shared secret has unexpected length",
            ));
        }
        if bool::from(secret.ct_eq(&[0u8; 32])) {
            return Err(Error::data(
                strand,
                "X25519 shared secret is all-zero (low-order peer public key)",
            ));
        }
        Ok(secret)
    }
}
