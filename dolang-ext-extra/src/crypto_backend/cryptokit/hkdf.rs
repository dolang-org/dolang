use cryptokit::{
    hkdf::{self, HkdfAlgorithm},
    hmac::HashedAuthenticationCode,
    sha::{Sha256, Sha384, Sha512},
    symmetric::SymmetricKey,
};
use dolang::runtime::{Result, Strand};

use super::cryptokit_err;
use crate::crypto::hkdf::HkdfHash;

pub(crate) async fn derive<'v, 's>(
    strand: &mut Strand<'v, 's>,
    hash: HkdfHash,
    ikm: &[u8],
    salt: &[u8],
    info: &[u8],
    out_len: usize,
) -> Result<'v, 's, Vec<u8>> {
    let alg = match hash {
        HkdfHash::Sha256 => HkdfAlgorithm::Sha256,
        HkdfHash::Sha384 => HkdfAlgorithm::Sha384,
        HkdfHash::Sha512 => HkdfAlgorithm::Sha512,
    };
    let key = SymmetricKey::from_bytes(ikm.to_vec());
    let derived = hkdf::hkdf(alg, &key, salt, info, out_len)
        .map_err(|e| cryptokit_err(strand, e, "failed to derive HKDF key"))?;
    Ok(derived.as_bytes().to_vec())
}

pub(crate) async fn extract<'v, 's>(
    strand: &mut Strand<'v, 's>,
    hash: HkdfHash,
    ikm: &[u8],
    salt: &[u8],
) -> Result<'v, 's, Vec<u8>> {
    let key = SymmetricKey::from_bytes(ikm.to_vec());
    let salt_opt = (!salt.is_empty()).then_some(salt);
    let res = match hash {
        HkdfHash::Sha256 => hkdf::extract::<Sha256>(&key, salt_opt).map(|p| p.as_bytes().to_vec()),
        HkdfHash::Sha384 => hkdf::extract::<Sha384>(&key, salt_opt).map(|p| p.as_bytes().to_vec()),
        HkdfHash::Sha512 => hkdf::extract::<Sha512>(&key, salt_opt).map(|p| p.as_bytes().to_vec()),
    };
    res.map_err(|e| cryptokit_err(strand, e, "failed to extract HKDF PRK"))
}

pub(crate) async fn expand<'v, 's>(
    strand: &mut Strand<'v, 's>,
    hash: HkdfHash,
    prk: &[u8],
    info: &[u8],
    out_len: usize,
) -> Result<'v, 's, Vec<u8>> {
    let info_opt = (!info.is_empty()).then_some(info);
    let res = match hash {
        HkdfHash::Sha256 => {
            let prk = HashedAuthenticationCode::<Sha256>::from_bytes(prk.to_vec());
            prk.and_then(|p| hkdf::expand::<Sha256>(&p, info_opt, out_len))
        }
        HkdfHash::Sha384 => {
            let prk = HashedAuthenticationCode::<Sha384>::from_bytes(prk.to_vec());
            prk.and_then(|p| hkdf::expand::<Sha384>(&p, info_opt, out_len))
        }
        HkdfHash::Sha512 => {
            let prk = HashedAuthenticationCode::<Sha512>::from_bytes(prk.to_vec());
            prk.and_then(|p| hkdf::expand::<Sha512>(&p, info_opt, out_len))
        }
    };
    let derived = res.map_err(|e| cryptokit_err(strand, e, "failed to expand HKDF PRK"))?;
    Ok(derived.as_bytes().to_vec())
}
