use dolang::runtime::{Result, Strand};
use openssl::{hash::MessageDigest, pkcs5::pbkdf2_hmac};
use zeroize::Zeroizing;

use crate::{
    crypto::pbkdf2::Pbkdf2Hash,
    crypto_backend::offload::{BackendError, BackendResult, offload, should_offload_pbkdf2},
};

fn digest_for(hash: Pbkdf2Hash) -> MessageDigest {
    match hash {
        Pbkdf2Hash::Sha1 => MessageDigest::sha1(),
        Pbkdf2Hash::Sha256 => MessageDigest::sha256(),
        Pbkdf2Hash::Sha384 => MessageDigest::sha384(),
        Pbkdf2Hash::Sha512 => MessageDigest::sha512(),
    }
}

fn derive_sync(
    hash: Pbkdf2Hash,
    password: &[u8],
    salt: &[u8],
    iterations: u32,
    out_len: usize,
) -> BackendResult<Zeroizing<Vec<u8>>> {
    if i32::try_from(password.len()).is_err() {
        return Err(BackendError::value(
            "PBKDF2 password exceeds OpenSSL maximum length",
        ));
    }
    if i32::try_from(salt.len()).is_err() {
        return Err(BackendError::value(
            "PBKDF2 salt exceeds OpenSSL maximum length",
        ));
    }
    if i32::try_from(iterations).is_err() {
        return Err(BackendError::value(
            "PBKDF2 iterations exceed OpenSSL maximum",
        ));
    }
    if i32::try_from(out_len).is_err() {
        return Err(BackendError::value(
            "PBKDF2 output length exceeds OpenSSL maximum length",
        ));
    }
    let mut out = Zeroizing::new(Vec::new());
    out.try_reserve_exact(out_len)
        .map_err(|_| BackendError::runtime("failed to allocate PBKDF2 output buffer"))?;
    out.resize(out_len, 0u8);
    pbkdf2_hmac(
        password,
        salt,
        iterations as usize,
        digest_for(hash),
        &mut out,
    )
    .map_err(|e| BackendError::runtime(format!("failed to derive PBKDF2 key: {e}")))?;
    Ok(out)
}

pub(crate) async fn derive<'v, 's>(
    strand: &mut Strand<'v, 's>,
    hash: Pbkdf2Hash,
    password: &[u8],
    salt: &[u8],
    iterations: u32,
    out_len: usize,
) -> Result<'v, 's, Zeroizing<Vec<u8>>> {
    if should_offload_pbkdf2(
        hash.output_len(),
        password.len().saturating_add(salt.len()),
        iterations,
        out_len,
    ) {
        let pw = Zeroizing::new(password.to_vec());
        let salt = salt.to_vec();
        return offload(move || derive_sync(hash, &pw, &salt, iterations, out_len))
            .await
            .map_err(|e| e.into_error(strand));
    }
    derive_sync(hash, password, salt, iterations, out_len).map_err(|e| e.into_error(strand))
}
