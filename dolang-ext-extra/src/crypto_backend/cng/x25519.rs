use dolang::runtime::{Error, Result, Strand};
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::{Zeroize, Zeroizing};

pub(crate) struct InnerPublicKey {
    key: PublicKey,
    bytes: [u8; 32],
}

pub(crate) struct InnerPrivateKey {
    secret: StaticSecret,
    raw: [u8; 32],
    public_bytes: [u8; 32],
}

impl Drop for InnerPrivateKey {
    fn drop(&mut self) {
        self.raw.zeroize();
    }
}

impl InnerPublicKey {
    pub(crate) async fn from_bytes<'v, 's>(
        _strand: &mut Strand<'v, 's>,
        bytes: [u8; 32],
    ) -> Result<'v, 's, Self> {
        Ok(Self {
            key: PublicKey::from(bytes),
            bytes,
        })
    }

    pub(crate) fn as_bytes(&self) -> &[u8; 32] {
        &self.bytes
    }
}

impl InnerPrivateKey {
    pub(crate) async fn from_bytes<'v, 's>(
        _strand: &mut Strand<'v, 's>,
        raw: &mut [u8; 32],
    ) -> Result<'v, 's, Self> {
        let own_raw = *raw;
        raw.zeroize();
        let secret = StaticSecret::from(own_raw);
        let public_bytes = PublicKey::from(&secret).to_bytes();
        Ok(Self {
            secret,
            raw: own_raw,
            public_bytes,
        })
    }

    pub(crate) async fn generate<'v, 's>(strand: &mut Strand<'v, 's>) -> Result<'v, 's, Self> {
        let mut raw = Zeroizing::new([0u8; 32]);
        getrandom::fill(&mut *raw)
            .map_err(|e| Error::runtime(strand, format!("failed to generate key: {e}")))?;
        let secret = StaticSecret::from(*raw);
        let public_bytes = PublicKey::from(&secret).to_bytes();
        Ok(Self {
            secret,
            raw: *raw,
            public_bytes,
        })
    }

    pub(crate) fn public_key(&self) -> InnerPublicKey {
        InnerPublicKey {
            key: PublicKey::from(self.public_bytes),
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
        let shared = self.secret.diffie_hellman(&peer.key);
        if !shared.was_contributory() {
            return Err(Error::data(
                strand,
                "X25519 shared secret is all-zero (low-order peer public key)",
            ));
        }
        Ok(Zeroizing::new(*shared.as_bytes()))
    }
}
