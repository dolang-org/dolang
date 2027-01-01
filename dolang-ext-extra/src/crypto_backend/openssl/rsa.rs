use dolang::runtime::{Error, Result, Strand, Value, value::View};
use openssl::{
    bn::{BigNum, BigNumContext},
    hash::MessageDigest,
    pkey::{PKey, Private, Public},
    rsa::{Padding, Rsa, RsaPrivateKeyBuilder},
    sign::{RsaPssSaltlen, Signer, Verifier},
};
use zeroize::Zeroizing;

use super::{SecretBigNum, openssl_err};
use crate::{
    crypto::{
        key_format::{
            DecodedRsaOpenSshPrivate, RsaPrivateComponents, RsaPublicComponents, cmp_unsigned_be,
            encode_rsa_pkcs8, encode_rsa_spki, strip_leading_zeros, validate_rsa_public,
        },
        rsa::{HashAlgorithm, SignatureScheme},
    },
    crypto_backend::offload::{BackendError, BackendResult, offload},
};

pub(crate) struct InnerPublicKey {
    key: PKey<Public>,
    spki_der: Vec<u8>,
    n: Vec<u8>,
    bits: u32,
}

pub(crate) struct InnerPrivateKey {
    private_key: PKey<Private>,
    public_key: PKey<Public>,
    pkcs8_der: Zeroizing<Vec<u8>>,
    spki_der: Vec<u8>,
    n: Vec<u8>,
    bits: u32,
}

fn message_digest(hash: HashAlgorithm) -> MessageDigest {
    match hash {
        HashAlgorithm::Sha256 => MessageDigest::sha256(),
        HashAlgorithm::Sha384 => MessageDigest::sha384(),
        HashAlgorithm::Sha512 => MessageDigest::sha512(),
    }
}

fn bn_from_slice_sync(bytes: &[u8], label: &str) -> BackendResult<BigNum> {
    BigNum::from_slice(bytes).map_err(|e| BackendError::data(format!("invalid RSA {label}: {e}")))
}

fn secret_bn_from_slice_sync(bytes: &[u8], label: &str) -> BackendResult<SecretBigNum> {
    let mut bn = SecretBigNum::new(
        BigNum::from_slice(bytes)
            .map_err(|e| BackendError::data(format!("invalid RSA {label}: {e}")))?,
    );
    bn.set_const_time();
    Ok(bn)
}

fn export_public_components<'v, 's>(
    strand: &mut Strand<'v, 's>,
    rsa: &Rsa<Public>,
) -> Result<'v, 's, (Vec<u8>, Vec<u8>, u32)> {
    let n = rsa.n().to_vec();
    let e = rsa.e().to_vec();
    let bits = validate_rsa_public(&n, &e).map_err(|err| err.into_error(strand))?;
    let spki = encode_rsa_spki(&n, &e);
    Ok((spki, n, bits))
}

fn export_private_components_sync(
    rsa: &Rsa<Private>,
) -> BackendResult<(Zeroizing<Vec<u8>>, Vec<u8>, u32)> {
    let n = Zeroizing::new(rsa.n().to_vec());
    let e = rsa.e().to_vec();
    let d = Zeroizing::new(rsa.d().to_vec());
    let p = Zeroizing::new(
        rsa.p()
            .ok_or_else(|| BackendError::runtime("RSA private key missing prime p"))?
            .to_vec(),
    );
    let q = Zeroizing::new(
        rsa.q()
            .ok_or_else(|| BackendError::runtime("RSA private key missing prime q"))?
            .to_vec(),
    );
    let dmp1 = Zeroizing::new(
        rsa.dmp1()
            .ok_or_else(|| BackendError::runtime("RSA private key missing dmp1"))?
            .to_vec(),
    );
    let dmq1 = Zeroizing::new(
        rsa.dmq1()
            .ok_or_else(|| BackendError::runtime("RSA private key missing dmq1"))?
            .to_vec(),
    );
    let iqmp = Zeroizing::new(
        rsa.iqmp()
            .ok_or_else(|| BackendError::runtime("RSA private key missing iqmp"))?
            .to_vec(),
    );
    let bits = validate_rsa_public(&n, &e)?;
    let spki = encode_rsa_spki(strip_leading_zeros(&n), strip_leading_zeros(&e));
    let comp = RsaPrivateComponents {
        n,
        e,
        d,
        p,
        q,
        dmp1,
        dmq1,
        iqmp,
    };
    let pkcs8 = encode_rsa_pkcs8(&comp);
    Ok((pkcs8, spki, bits))
}

fn wrap_private_sync(rsa: Rsa<Private>) -> BackendResult<InnerPrivateKey> {
    let valid = rsa
        .check_key()
        .map_err(|e| BackendError::data(format!("invalid RSA private key: {e}")))?;
    if !valid {
        return Err(BackendError::data(
            "invalid RSA private key: consistency check failed",
        ));
    }
    let (pkcs8_der, spki_der, bits) = export_private_components_sync(&rsa)?;
    let n_bytes = rsa.n().to_vec();
    let n_pub = rsa
        .n()
        .to_owned()
        .map_err(|e| BackendError::runtime(format!("failed to copy RSA modulus: {e}")))?;
    let e_pub = rsa
        .e()
        .to_owned()
        .map_err(|e| BackendError::runtime(format!("failed to copy RSA exponent: {e}")))?;
    let rsa_pub = Rsa::from_public_components(n_pub, e_pub)
        .map_err(|e| BackendError::runtime(format!("failed to construct RSA public key: {e}")))?;
    let private_key = PKey::from_rsa(rsa)
        .map_err(|e| BackendError::runtime(format!("failed to wrap RSA private key: {e}")))?;
    let public_key = PKey::from_rsa(rsa_pub)
        .map_err(|e| BackendError::runtime(format!("failed to wrap RSA public key: {e}")))?;
    Ok(InnerPrivateKey {
        private_key,
        public_key,
        pkcs8_der,
        spki_der,
        n: n_bytes,
        bits,
    })
}

impl InnerPublicKey {
    pub(crate) async fn from_components<'v, 's>(
        strand: &mut Strand<'v, 's>,
        comp: RsaPublicComponents,
    ) -> Result<'v, 's, Self> {
        let _ = validate_rsa_public(&comp.n, &comp.e).map_err(|err| err.into_error(strand))?;
        let n = bn_from_slice_sync(&comp.n, "modulus").map_err(|e| e.into_error(strand))?;
        let e = bn_from_slice_sync(&comp.e, "public exponent").map_err(|e| e.into_error(strand))?;
        let rsa = Rsa::from_public_components(n, e)
            .map_err(|err| Error::data(strand, format!("invalid RSA public key: {err}")))?;
        let (spki_der, n_bytes, bits) = export_public_components(strand, &rsa)?;
        let key = PKey::from_rsa(rsa)
            .map_err(|err| openssl_err(strand, err, "failed to wrap RSA public key"))?;
        Ok(Self {
            key,
            spki_der,
            n: n_bytes,
            bits,
        })
    }

    pub(crate) fn bits(&self) -> u32 {
        self.bits
    }

    pub(crate) fn spki_der(&self) -> &[u8] {
        &self.spki_der
    }

    pub(crate) fn verify_inline<'v, 's>(
        &self,
        strand: &mut Strand<'v, 's>,
        message: &Value<'v>,
        signature: &[u8],
        scheme: SignatureScheme,
        hash: HashAlgorithm,
    ) -> Result<'v, 's, bool> {
        if cmp_unsigned_be(signature, &self.n) != std::cmp::Ordering::Less {
            return Ok(false);
        }
        let md = message_digest(hash);
        let mut verifier = Verifier::new(md, &self.key)
            .map_err(|e| openssl_err(strand, e, "failed to verify RSA signature"))?;
        match scheme {
            SignatureScheme::Pkcs1V15 => {
                verifier
                    .set_rsa_padding(Padding::PKCS1)
                    .map_err(|e| openssl_err(strand, e, "failed to set RSA padding"))?;
            }
            SignatureScheme::Pss => {
                verifier
                    .set_rsa_padding(Padding::PKCS1_PSS)
                    .map_err(|e| openssl_err(strand, e, "failed to set RSA-PSS padding"))?;
                verifier
                    .set_rsa_mgf1_md(md)
                    .map_err(|e| openssl_err(strand, e, "failed to set RSA-PSS MGF1 hash"))?;
                verifier
                    .set_rsa_pss_saltlen(RsaPssSaltlen::DIGEST_LENGTH)
                    .map_err(|e| openssl_err(strand, e, "failed to set RSA-PSS salt length"))?;
            }
        }
        let res = match message.view(strand.vm()) {
            View::Str(s) => {
                strand.access(|x| verifier.verify_oneshot(signature, s.as_str(x).as_bytes()))
            }
            View::Bin(b) => strand.access(|x| verifier.verify_oneshot(signature, b.as_slice(x))),
            _ => return Err(Error::type_error(strand, "expected Str or Bin")),
        };
        match res {
            Ok(valid) => Ok(valid),
            Err(e) => Err(openssl_err(strand, e, "failed to verify RSA signature")),
        }
    }

    pub(crate) fn verify_bytes(
        &self,
        message: &[u8],
        signature: &[u8],
        scheme: SignatureScheme,
        hash: HashAlgorithm,
    ) -> BackendResult<bool> {
        if cmp_unsigned_be(signature, &self.n) != std::cmp::Ordering::Less {
            return Ok(false);
        }
        let md = message_digest(hash);
        let mut verifier = Verifier::new(md, &self.key)
            .map_err(|e| BackendError::runtime(format!("failed to verify RSA signature: {e}")))?;
        match scheme {
            SignatureScheme::Pkcs1V15 => {
                verifier.set_rsa_padding(Padding::PKCS1).map_err(|e| {
                    BackendError::runtime(format!("failed to set RSA padding: {e}"))
                })?;
            }
            SignatureScheme::Pss => {
                verifier.set_rsa_padding(Padding::PKCS1_PSS).map_err(|e| {
                    BackendError::runtime(format!("failed to set RSA-PSS padding: {e}"))
                })?;
                verifier.set_rsa_mgf1_md(md).map_err(|e| {
                    BackendError::runtime(format!("failed to set RSA-PSS MGF1 hash: {e}"))
                })?;
                verifier
                    .set_rsa_pss_saltlen(RsaPssSaltlen::DIGEST_LENGTH)
                    .map_err(|e| {
                        BackendError::runtime(format!("failed to set RSA-PSS salt length: {e}"))
                    })?;
            }
        }
        verifier
            .verify_oneshot(signature, message)
            .map_err(|e| BackendError::runtime(format!("failed to verify RSA signature: {e}")))
    }
}

impl InnerPrivateKey {
    pub(crate) async fn generate<'v, 's>(
        strand: &mut Strand<'v, 's>,
        bits: u32,
    ) -> Result<'v, 's, Self> {
        offload(move || {
            let rsa = Rsa::generate(bits)
                .map_err(|e| BackendError::runtime(format!("failed to generate RSA key: {e}")))?;
            wrap_private_sync(rsa)
        })
        .await
        .map_err(|e| e.into_error(strand))
    }

    pub(crate) async fn from_components<'v, 's>(
        strand: &mut Strand<'v, 's>,
        comp: RsaPrivateComponents,
    ) -> Result<'v, 's, Self> {
        offload(move || {
            let n = bn_from_slice_sync(&comp.n, "modulus")?;
            let e = bn_from_slice_sync(&comp.e, "public exponent")?;
            let d = secret_bn_from_slice_sync(&comp.d, "private exponent")?;
            let p = secret_bn_from_slice_sync(&comp.p, "prime p")?;
            let q = secret_bn_from_slice_sync(&comp.q, "prime q")?;
            let dmp1 = secret_bn_from_slice_sync(&comp.dmp1, "dmp1")?;
            let dmq1 = secret_bn_from_slice_sync(&comp.dmq1, "dmq1")?;
            let iqmp = secret_bn_from_slice_sync(&comp.iqmp, "iqmp")?;
            let builder = RsaPrivateKeyBuilder::new(n, e, d.into_inner())
                .map_err(|err| BackendError::data(format!("invalid RSA private key: {err}")))?;
            let builder = builder
                .set_factors(p.into_inner(), q.into_inner())
                .map_err(|err| BackendError::data(format!("invalid RSA private key: {err}")))?;
            let rsa = builder
                .set_crt_params(dmp1.into_inner(), dmq1.into_inner(), iqmp.into_inner())
                .map_err(|err| BackendError::data(format!("invalid RSA private key: {err}")))?
                .build();
            wrap_private_sync(rsa)
        })
        .await
        .map_err(|e| e.into_error(strand))
    }

    pub(crate) async fn from_openssh<'v, 's>(
        strand: &mut Strand<'v, 's>,
        decoded: DecodedRsaOpenSshPrivate,
    ) -> Result<'v, 's, Self> {
        offload(move || {
            let n = bn_from_slice_sync(&decoded.n, "modulus")?;
            let e = bn_from_slice_sync(&decoded.e, "public exponent")?;
            let d = secret_bn_from_slice_sync(&decoded.d, "private exponent")?;
            let p = secret_bn_from_slice_sync(&decoded.p, "prime p")?;
            let q = secret_bn_from_slice_sync(&decoded.q, "prime q")?;
            let iqmp = secret_bn_from_slice_sync(&decoded.iqmp, "iqmp")?;
            let one = BigNum::from_u32(1)
                .map_err(|err| BackendError::runtime(format!("failed to allocate BN: {err}")))?;
            let mut p_minus_1 =
                SecretBigNum::new(BigNum::new_secure().map_err(|err| {
                    BackendError::runtime(format!("failed to allocate BN: {err}"))
                })?);
            p_minus_1.set_const_time();
            let mut q_minus_1 =
                SecretBigNum::new(BigNum::new_secure().map_err(|err| {
                    BackendError::runtime(format!("failed to allocate BN: {err}"))
                })?);
            q_minus_1.set_const_time();
            let mut dmp1 =
                SecretBigNum::new(BigNum::new_secure().map_err(|err| {
                    BackendError::runtime(format!("failed to allocate BN: {err}"))
                })?);
            let mut dmq1 =
                SecretBigNum::new(BigNum::new_secure().map_err(|err| {
                    BackendError::runtime(format!("failed to allocate BN: {err}"))
                })?);
            let mut ctx = BigNumContext::new_secure().map_err(|err| {
                BackendError::runtime(format!("failed to allocate BigNum context: {err}"))
            })?;
            p_minus_1
                .checked_sub(&p, &one)
                .and_then(|()| q_minus_1.checked_sub(&q, &one))
                .and_then(|()| dmp1.nnmod(&d, &p_minus_1, &mut ctx))
                .and_then(|()| dmq1.nnmod(&d, &q_minus_1, &mut ctx))
                .map_err(|err| BackendError::data(format!("invalid RSA private key: {err}")))?;
            let builder = RsaPrivateKeyBuilder::new(n, e, d.into_inner())
                .map_err(|err| BackendError::data(format!("invalid RSA private key: {err}")))?;
            let builder = builder
                .set_factors(p.into_inner(), q.into_inner())
                .map_err(|err| BackendError::data(format!("invalid RSA private key: {err}")))?;
            let rsa = builder
                .set_crt_params(dmp1.into_inner(), dmq1.into_inner(), iqmp.into_inner())
                .map_err(|err| BackendError::data(format!("invalid RSA private key: {err}")))?
                .build();
            wrap_private_sync(rsa)
        })
        .await
        .map_err(|e| e.into_error(strand))
    }

    pub(crate) fn bits(&self) -> u32 {
        self.bits
    }

    pub(crate) fn pkcs8_der(&self) -> &[u8] {
        &self.pkcs8_der
    }

    pub(crate) fn spki_der(&self) -> &[u8] {
        &self.spki_der
    }

    pub(crate) fn public_key<'v, 's>(
        &self,
        _strand: &mut Strand<'v, 's>,
    ) -> Result<'v, 's, InnerPublicKey> {
        Ok(InnerPublicKey {
            key: self.public_key.clone(),
            spki_der: self.spki_der.clone(),
            n: self.n.clone(),
            bits: self.bits,
        })
    }

    pub(crate) fn sign_bytes(
        &self,
        message: &[u8],
        scheme: SignatureScheme,
        hash: HashAlgorithm,
    ) -> BackendResult<Vec<u8>> {
        let md = message_digest(hash);
        let mut signer = Signer::new(md, &self.private_key)
            .map_err(|e| BackendError::runtime(format!("failed to sign message: {e}")))?;
        match scheme {
            SignatureScheme::Pkcs1V15 => {
                signer.set_rsa_padding(Padding::PKCS1).map_err(|e| {
                    BackendError::runtime(format!("failed to set RSA padding: {e}"))
                })?;
            }
            SignatureScheme::Pss => {
                signer.set_rsa_padding(Padding::PKCS1_PSS).map_err(|e| {
                    BackendError::runtime(format!("failed to set RSA-PSS padding: {e}"))
                })?;
                signer.set_rsa_mgf1_md(md).map_err(|e| {
                    BackendError::runtime(format!("failed to set RSA-PSS MGF1 hash: {e}"))
                })?;
                signer
                    .set_rsa_pss_saltlen(RsaPssSaltlen::DIGEST_LENGTH)
                    .map_err(|e| {
                        BackendError::runtime(format!("failed to set RSA-PSS salt length: {e}"))
                    })?;
            }
        }
        signer
            .sign_oneshot_to_vec(message)
            .map_err(|e| BackendError::runtime(format!("failed to sign message: {e}")))
    }
}
