use cryptokit::{
    hkdf::{self, HkdfAlgorithm},
    hmac::HashedAuthenticationCode,
    sha::{Sha256, Sha384, Sha512},
    symmetric::SymmetricKey,
};
use dolang::runtime::{Result, Strand};
use zeroize::Zeroizing;

use crate::{
    crypto::hkdf::HkdfHash,
    crypto_backend::offload::{BackendError, BackendResult, offload, should_offload_bytes},
};

fn derive_sync(
    hash: HkdfHash,
    ikm: &[u8],
    salt: &[u8],
    info: &[u8],
    out_len: usize,
) -> BackendResult<Zeroizing<Vec<u8>>> {
    let alg = match hash {
        HkdfHash::Sha256 => HkdfAlgorithm::Sha256,
        HkdfHash::Sha384 => HkdfAlgorithm::Sha384,
        HkdfHash::Sha512 => HkdfAlgorithm::Sha512,
    };
    let key = SymmetricKey::from_bytes(ikm.to_vec());
    let derived = hkdf::hkdf(alg, &key, salt, info, out_len)
        .map_err(|e| BackendError::runtime(format!("failed to derive HKDF key: {e}")))?;
    Ok(Zeroizing::new(derived.as_bytes().to_vec()))
}

fn extract_sync(hash: HkdfHash, ikm: &[u8], salt: &[u8]) -> BackendResult<Zeroizing<Vec<u8>>> {
    let key = SymmetricKey::from_bytes(ikm.to_vec());
    let salt_opt = (!salt.is_empty()).then_some(salt);
    let res =
        match hash {
            HkdfHash::Sha256 => hkdf::extract::<Sha256>(&key, salt_opt)
                .map(|p| Zeroizing::new(p.as_bytes().to_vec())),
            HkdfHash::Sha384 => hkdf::extract::<Sha384>(&key, salt_opt)
                .map(|p| Zeroizing::new(p.as_bytes().to_vec())),
            HkdfHash::Sha512 => hkdf::extract::<Sha512>(&key, salt_opt)
                .map(|p| Zeroizing::new(p.as_bytes().to_vec())),
        };
    res.map_err(|e| BackendError::runtime(format!("failed to extract HKDF PRK: {e}")))
}

fn expand_sync(
    hash: HkdfHash,
    prk: &[u8],
    info: &[u8],
    out_len: usize,
) -> BackendResult<Zeroizing<Vec<u8>>> {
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
    let derived =
        res.map_err(|e| BackendError::runtime(format!("failed to expand HKDF PRK: {e}")))?;
    Ok(Zeroizing::new(derived.as_bytes().to_vec()))
}

pub(crate) async fn derive<'v, 's>(
    strand: &mut Strand<'v, 's>,
    hash: HkdfHash,
    ikm: &[u8],
    salt: &[u8],
    info: &[u8],
    out_len: usize,
) -> Result<'v, 's, Zeroizing<Vec<u8>>> {
    if should_offload_bytes(
        ikm.len()
            .saturating_add(salt.len())
            .saturating_add(info.len()),
    ) {
        let ikm = Zeroizing::new(ikm.to_vec());
        let salt = Zeroizing::new(salt.to_vec());
        let info = Zeroizing::new(info.to_vec());
        return offload(move || derive_sync(hash, &ikm, &salt, &info, out_len))
            .await
            .map_err(|e| e.into_error(strand));
    }
    derive_sync(hash, ikm, salt, info, out_len).map_err(|e| e.into_error(strand))
}

pub(crate) async fn extract<'v, 's>(
    strand: &mut Strand<'v, 's>,
    hash: HkdfHash,
    ikm: &[u8],
    salt: &[u8],
) -> Result<'v, 's, Zeroizing<Vec<u8>>> {
    if should_offload_bytes(ikm.len().saturating_add(salt.len())) {
        let ikm = Zeroizing::new(ikm.to_vec());
        let salt = Zeroizing::new(salt.to_vec());
        return offload(move || extract_sync(hash, &ikm, &salt))
            .await
            .map_err(|e| e.into_error(strand));
    }
    extract_sync(hash, ikm, salt).map_err(|e| e.into_error(strand))
}

pub(crate) async fn expand<'v, 's>(
    strand: &mut Strand<'v, 's>,
    hash: HkdfHash,
    prk: &[u8],
    info: &[u8],
    out_len: usize,
) -> Result<'v, 's, Zeroizing<Vec<u8>>> {
    if should_offload_bytes(info.len()) {
        let prk = Zeroizing::new(prk.to_vec());
        let info = Zeroizing::new(info.to_vec());
        return offload(move || expand_sync(hash, &prk, &info, out_len))
            .await
            .map_err(|e| e.into_error(strand));
    }
    expand_sync(hash, prk, info, out_len).map_err(|e| e.into_error(strand))
}
