use dolang::runtime::{Error, Result, Strand, Value, value::View};
use openssl::{
    bn::{BigNum, BigNumContext},
    derive::Deriver,
    ec::{EcGroup, EcKey, EcPoint, PointConversionForm},
    hash::MessageDigest,
    nid::Nid,
    pkey::{PKey, Private, Public},
    sign::{Signer, Verifier},
};
use subtle::ConstantTimeEq;
use zeroize::{Zeroize, Zeroizing};

use super::{SecretBigNum, openssl_err};
use crate::{
    crypto::key_format::{
        P256_COMPRESSED_POINT_LEN, P256_POINT_LEN, P256_SCALAR_LEN, P256_SIG_LEN,
        decode_p256_sig_der, encode_p256_sig_der, is_valid_p256_scalar,
    },
    crypto_backend::offload::{BackendError, BackendResult},
};

pub(crate) struct InnerPublicKey {
    key: PKey<Public>,
    bytes: [u8; P256_POINT_LEN],
}

pub(crate) struct InnerPrivateKey {
    private_key: PKey<Private>,
    public_key: PKey<Public>,
    scalar: [u8; P256_SCALAR_LEN],
    public_bytes: [u8; P256_POINT_LEN],
}

impl Drop for InnerPrivateKey {
    fn drop(&mut self) {
        self.scalar.zeroize();
    }
}

fn p256_group<'v, 's>(strand: &mut Strand<'v, 's>) -> Result<'v, 's, EcGroup> {
    EcGroup::from_curve_name(Nid::X9_62_PRIME256V1)
        .map_err(|e| openssl_err(strand, e, "failed to load P-256 curve"))
}

fn export_uncompressed<'v, 's>(
    strand: &mut Strand<'v, 's>,
    group: &EcGroup,
    point: &openssl::ec::EcPointRef,
    ctx: &mut BigNumContext,
) -> Result<'v, 's, [u8; P256_POINT_LEN]> {
    let encoded = point
        .to_bytes(group, PointConversionForm::UNCOMPRESSED, ctx)
        .map_err(|e| openssl_err(strand, e, "failed to export P-256 public key"))?;
    encoded
        .as_slice()
        .try_into()
        .map_err(|_| Error::runtime(strand, "exported P-256 public key has unexpected length"))
}

fn validate_raw_prefix<'v, 's>(strand: &mut Strand<'v, 's>, bytes: &[u8]) -> Result<'v, 's, ()> {
    match (bytes.len(), bytes.first().copied()) {
        (P256_POINT_LEN, Some(0x04)) | (P256_COMPRESSED_POINT_LEN, Some(0x02 | 0x03)) => Ok(()),
        _ => Err(Error::data(
            strand,
            "P-256 public key must be a 65-byte uncompressed (0x04) or 33-byte compressed (0x02/0x03) SEC1 point",
        )),
    }
}

impl InnerPublicKey {
    pub(crate) async fn from_bytes<'v, 's>(
        strand: &mut Strand<'v, 's>,
        bytes: &[u8],
    ) -> Result<'v, 's, Self> {
        validate_raw_prefix(strand, bytes)?;
        let group = p256_group(strand)?;
        let mut ctx = BigNumContext::new()
            .map_err(|e| openssl_err(strand, e, "failed to allocate OpenSSL BigNum context"))?;
        let point = EcPoint::from_bytes(&group, bytes, &mut ctx)
            .map_err(|e| Error::data(strand, format!("invalid P-256 public key: {e}")))?;
        let ec_key = EcKey::from_public_key(&group, &point)
            .map_err(|e| Error::data(strand, format!("invalid P-256 public key: {e}")))?;
        ec_key
            .check_key()
            .map_err(|e| Error::data(strand, format!("invalid P-256 public key: {e}")))?;
        let canonical = export_uncompressed(strand, &group, ec_key.public_key(), &mut ctx)?;
        let key = PKey::from_ec_key(ec_key)
            .map_err(|e| openssl_err(strand, e, "failed to wrap P-256 public key"))?;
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
        let der_sig = encode_p256_sig_der(&signature);
        let mut verifier = Verifier::new(MessageDigest::sha256(), &self.key)
            .map_err(|e| openssl_err(strand, e, "failed to verify P-256 signature"))?;
        let res = match message.view(strand.vm()) {
            View::Str(s) => {
                strand.access(|x| verifier.verify_oneshot(&der_sig, s.as_str(x).as_bytes()))
            }
            View::Bin(b) => strand.access(|x| verifier.verify_oneshot(&der_sig, b.as_slice(x))),
            _ => return Err(Error::type_error(strand, "expected Str or Bin")),
        };
        res.map_err(|e| openssl_err(strand, e, "failed to verify P-256 signature"))
    }

    pub(crate) fn verify_bytes(
        &self,
        message: &[u8],
        signature: [u8; P256_SIG_LEN],
    ) -> BackendResult<bool> {
        let der_sig = encode_p256_sig_der(&signature);
        let mut verifier = Verifier::new(MessageDigest::sha256(), &self.key)
            .map_err(|e| BackendError::runtime(format!("failed to verify P-256 signature: {e}")))?;
        verifier
            .verify_oneshot(&der_sig, message)
            .map_err(|e| BackendError::runtime(format!("failed to verify P-256 signature: {e}")))
    }
}

impl InnerPrivateKey {
    pub(crate) async fn from_scalar<'v, 's>(
        strand: &mut Strand<'v, 's>,
        scalar: &mut [u8; P256_SCALAR_LEN],
        expected_pub: Option<[u8; P256_POINT_LEN]>,
    ) -> Result<'v, 's, Self> {
        if !is_valid_p256_scalar(scalar) {
            scalar.zeroize();
            return Err(Error::data(
                strand,
                "P-256 private scalar is out of range (must satisfy 1 <= d < n)",
            ));
        }
        let group = p256_group(strand)?;
        let mut ctx = BigNumContext::new_secure()
            .map_err(|e| openssl_err(strand, e, "failed to allocate OpenSSL BigNum context"))?;
        let mut d = SecretBigNum::new(
            BigNum::from_slice(scalar)
                .map_err(|e| Error::data(strand, format!("invalid P-256 private key: {e}")))?,
        );
        d.set_const_time();
        let mut pub_point = EcPoint::new(&group)
            .map_err(|e| openssl_err(strand, e, "failed to allocate P-256 point"))?;
        pub_point
            .mul_generator2(&group, &d, &mut ctx)
            .map_err(|e| Error::data(strand, format!("invalid P-256 private key: {e}")))?;
        let public_bytes = export_uncompressed(strand, &group, &pub_point, &mut ctx)?;
        if let Some(expected) = expected_pub
            && !bool::from(public_bytes.ct_eq(&expected))
        {
            scalar.zeroize();
            return Err(Error::data(
                strand,
                "public key in encoded private key does not match private scalar",
            ));
        }
        let ec_priv = EcKey::from_private_components(&group, &d, &pub_point)
            .map_err(|e| Error::data(strand, format!("invalid P-256 private key: {e}")))?;
        ec_priv
            .check_key()
            .map_err(|e| Error::data(strand, format!("invalid P-256 private key: {e}")))?;
        let ec_pub = EcKey::from_public_key(&group, &pub_point)
            .map_err(|e| openssl_err(strand, e, "failed to construct P-256 public key"))?;
        let private_key = PKey::from_ec_key(ec_priv)
            .map_err(|e| openssl_err(strand, e, "failed to wrap P-256 private key"))?;
        let public_key = PKey::from_ec_key(ec_pub)
            .map_err(|e| openssl_err(strand, e, "failed to wrap P-256 public key"))?;
        let own_scalar = *scalar;
        scalar.zeroize();
        Ok(Self {
            private_key,
            public_key,
            scalar: own_scalar,
            public_bytes,
        })
    }

    pub(crate) async fn generate<'v, 's>(strand: &mut Strand<'v, 's>) -> Result<'v, 's, Self> {
        let group = p256_group(strand)?;
        let mut ctx = BigNumContext::new()
            .map_err(|e| openssl_err(strand, e, "failed to allocate OpenSSL BigNum context"))?;
        let ec_priv = EcKey::generate(&group)
            .map_err(|e| openssl_err(strand, e, "failed to generate P-256 key"))?;
        let scalar_vec = Zeroizing::new(
            ec_priv
                .private_key()
                .to_vec_padded(P256_SCALAR_LEN as i32)
                .map_err(|e| openssl_err(strand, e, "failed to export P-256 private key"))?,
        );
        let mut scalar = Zeroizing::new([0u8; P256_SCALAR_LEN]);
        scalar.copy_from_slice(&scalar_vec);
        let public_bytes = export_uncompressed(strand, &group, ec_priv.public_key(), &mut ctx)?;
        let ec_pub = EcKey::from_public_key(&group, ec_priv.public_key())
            .map_err(|e| openssl_err(strand, e, "failed to construct P-256 public key"))?;
        let private_key = PKey::from_ec_key(ec_priv)
            .map_err(|e| openssl_err(strand, e, "failed to wrap P-256 private key"))?;
        let public_key = PKey::from_ec_key(ec_pub)
            .map_err(|e| openssl_err(strand, e, "failed to wrap P-256 public key"))?;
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
        let mut signer = Signer::new(MessageDigest::sha256(), &self.private_key)
            .map_err(|e| openssl_err(strand, e, "failed to sign message"))?;
        let res = match message.view(strand.vm()) {
            View::Str(s) => strand.access(|x| signer.sign_oneshot_to_vec(s.as_str(x).as_bytes())),
            View::Bin(b) => strand.access(|x| signer.sign_oneshot_to_vec(b.as_slice(x))),
            _ => return Err(Error::type_error(strand, "expected Str or Bin")),
        };
        let der = res.map_err(|e| openssl_err(strand, e, "failed to sign message"))?;
        let raw = decode_p256_sig_der(&der).map_err(|e| e.into_error(strand))?;
        if !is_valid_p256_scalar(raw[..32].try_into().expect("32 bytes"))
            || !is_valid_p256_scalar(raw[32..].try_into().expect("32 bytes"))
        {
            return Err(Error::runtime(
                strand,
                "OpenSSL produced out-of-range P-256 signature component",
            ));
        }
        Ok(raw)
    }

    pub(crate) fn sign_bytes(&self, message: &[u8]) -> BackendResult<[u8; P256_SIG_LEN]> {
        let mut signer = Signer::new(MessageDigest::sha256(), &self.private_key)
            .map_err(|e| BackendError::runtime(format!("failed to sign message: {e}")))?;
        let der = signer
            .sign_oneshot_to_vec(message)
            .map_err(|e| BackendError::runtime(format!("failed to sign message: {e}")))?;
        let raw = decode_p256_sig_der(&der)?;
        if !is_valid_p256_scalar(raw[..32].try_into().expect("32 bytes"))
            || !is_valid_p256_scalar(raw[32..].try_into().expect("32 bytes"))
        {
            return Err(BackendError::runtime(
                "OpenSSL produced out-of-range P-256 signature component",
            ));
        }
        Ok(raw)
    }

    pub(crate) fn shared_secret_inline<'v, 's>(
        &self,
        strand: &mut Strand<'v, 's>,
        peer: &InnerPublicKey,
    ) -> Result<'v, 's, Zeroizing<[u8; P256_SCALAR_LEN]>> {
        let mut deriver = Deriver::new(&self.private_key)
            .map_err(|e| openssl_err(strand, e, "failed to initialize P-256 ECDH"))?;
        deriver
            .set_peer(&peer.key)
            .map_err(|e| openssl_err(strand, e, "failed to set P-256 ECDH peer key"))?;
        let mut secret = Zeroizing::new([0u8; P256_SCALAR_LEN]);
        let len = deriver
            .derive(&mut *secret)
            .map_err(|e| openssl_err(strand, e, "failed to derive P-256 shared secret"))?;
        if len != P256_SCALAR_LEN {
            return Err(Error::runtime(
                strand,
                "P-256 ECDH shared secret has unexpected length",
            ));
        }
        Ok(secret)
    }
}
