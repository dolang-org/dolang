use cryptokit::{
    hmac::{Hmac, HmacSha256, HmacSha384, HmacSha512},
    insecure,
    sha::{Sha256, Sha384, Sha512},
    symmetric::SymmetricKey,
};
use dolang::runtime::{Result, Strand};
use zeroize::{Zeroize, Zeroizing};

use super::cryptokit_err;
use crate::crypto::hmac::{HmacHash, MacBytes, ct_eq_mac};

const SHA1_BLOCK_SIZE: usize = 64;

pub(crate) struct Sha1Hmac {
    inner: insecure::Sha1,
    opad: Zeroizing<[u8; SHA1_BLOCK_SIZE]>,
}

impl Sha1Hmac {
    fn new(key: &[u8]) -> std::result::Result<Self, cryptokit::CryptoKitError> {
        let mut key_block = Zeroizing::new([0u8; SHA1_BLOCK_SIZE]);
        if key.len() > SHA1_BLOCK_SIZE {
            let hashed = insecure::sha1_digest(key)?;
            key_block[..hashed.as_bytes().len()].copy_from_slice(hashed.as_bytes());
        } else {
            key_block[..key.len()].copy_from_slice(key);
        }
        let mut ipad = Zeroizing::new([0x36u8; SHA1_BLOCK_SIZE]);
        let mut opad = Zeroizing::new([0x5cu8; SHA1_BLOCK_SIZE]);
        for i in 0..SHA1_BLOCK_SIZE {
            ipad[i] ^= key_block[i];
            opad[i] ^= key_block[i];
        }
        let mut inner = insecure::Sha1::new()?;
        inner.update(ipad.as_slice())?;
        Ok(Self { inner, opad })
    }

    fn update(&mut self, data: &[u8]) -> std::result::Result<(), cryptokit::CryptoKitError> {
        self.inner.update(data)
    }

    fn finalize(mut self) -> std::result::Result<MacBytes, cryptokit::CryptoKitError> {
        let inner_digest = self.inner.finalize()?;
        let mut outer = insecure::Sha1::new()?;
        outer.update(self.opad.as_slice())?;
        self.opad.zeroize();
        outer.update(inner_digest.as_bytes())?;
        let mac = outer.finalize()?;
        Ok(MacBytes::new(mac.as_bytes()))
    }
}

pub(crate) enum InnerHmac {
    Sha1(Sha1Hmac),
    Sha256(HmacSha256),
    Sha384(HmacSha384),
    Sha512(HmacSha512),
}

// `cryptokit::hmac::Hmac` and `cryptokit::insecure::Sha1` wrap exclusively owned
// Swift bridge class instances (`CKHmacStateHolder` / `CKHashStateHolder`) with
// no thread-local or shared global state; `InnerHmac` is only accessed through
// `&mut self` or by value.
unsafe impl Send for InnerHmac {}

impl InnerHmac {
    pub(crate) async fn new<'v, 's>(
        strand: &mut Strand<'v, 's>,
        hash: HmacHash,
        key: &[u8],
    ) -> Result<'v, 's, Self> {
        let res = match hash {
            HmacHash::Sha1 => Sha1Hmac::new(key).map(Self::Sha1),
            HmacHash::Sha256 => {
                let sym = SymmetricKey::from_bytes(key.to_vec());
                Hmac::<Sha256>::new(&sym).map(Self::Sha256)
            }
            HmacHash::Sha384 => {
                let sym = SymmetricKey::from_bytes(key.to_vec());
                Hmac::<Sha384>::new(&sym).map(Self::Sha384)
            }
            HmacHash::Sha512 => {
                let sym = SymmetricKey::from_bytes(key.to_vec());
                Hmac::<Sha512>::new(&sym).map(Self::Sha512)
            }
        };
        res.map_err(|e| cryptokit_err(strand, e, "failed to initialize HMAC"))
    }

    pub(crate) fn update_raw(&mut self, data: &[u8]) -> std::result::Result<(), String> {
        let res = match self {
            Self::Sha1(h) => h.update(data),
            Self::Sha256(h) => h.update(data),
            Self::Sha384(h) => h.update(data),
            Self::Sha512(h) => h.update(data),
        };
        res.map_err(|e| format!("failed to update HMAC: {e}"))
    }

    pub(crate) async fn finalize<'v, 's>(
        self,
        strand: &mut Strand<'v, 's>,
    ) -> Result<'v, 's, MacBytes> {
        let res = match self {
            Self::Sha1(h) => h.finalize(),
            Self::Sha256(h) => h.finalize().map(|m| MacBytes::new(m.as_bytes())),
            Self::Sha384(h) => h.finalize().map(|m| MacBytes::new(m.as_bytes())),
            Self::Sha512(h) => h.finalize().map(|m| MacBytes::new(m.as_bytes())),
        };
        res.map_err(|e| cryptokit_err(strand, e, "failed to finalize HMAC"))
    }

    pub(crate) async fn verify<'v, 's>(
        self,
        strand: &mut Strand<'v, 's>,
        expected: &[u8],
    ) -> Result<'v, 's, bool> {
        let actual = self.finalize(strand).await?;
        Ok(ct_eq_mac(actual.as_ref(), expected))
    }
}
