use std::sync::OnceLock;

use dolang::runtime::{Result, Strand};
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_SHA256_ALGORITHM, BCRYPT_SHA384_ALGORITHM, BCRYPT_SHA512_ALGORITHM,
};

use super::{AlgInfo, bcrypt_err, hash_bytes_sync, open_provider};
use crate::crypto::rsa::HashAlgorithm;

fn hash_provider(alg: HashAlgorithm) -> std::result::Result<&'static AlgInfo, i32> {
    static SHA256: OnceLock<std::result::Result<AlgInfo, i32>> = OnceLock::new();
    static SHA384: OnceLock<std::result::Result<AlgInfo, i32>> = OnceLock::new();
    static SHA512: OnceLock<std::result::Result<AlgInfo, i32>> = OnceLock::new();
    let (cell, alg_id) = match alg {
        HashAlgorithm::Sha256 => (&SHA256, BCRYPT_SHA256_ALGORITHM),
        HashAlgorithm::Sha384 => (&SHA384, BCRYPT_SHA384_ALGORITHM),
        HashAlgorithm::Sha512 => (&SHA512, BCRYPT_SHA512_ALGORITHM),
    };
    cell.get_or_init(|| open_provider(alg_id, 0))
        .as_ref()
        .map_err(|&s| s)
}

pub(crate) async fn hash<'v, 's>(
    strand: &mut Strand<'v, 's>,
    alg: HashAlgorithm,
    data: &[u8],
) -> Result<'v, 's, Vec<u8>> {
    let provider = hash_provider(alg)
        .map_err(|status| bcrypt_err(strand, status, "failed to open hash algorithm provider"))?;
    let mut out = vec![0u8; alg.digest_len()];
    hash_bytes_sync(provider, data, &mut out).map_err(|e| e.into_error(strand))?;
    Ok(out)
}
