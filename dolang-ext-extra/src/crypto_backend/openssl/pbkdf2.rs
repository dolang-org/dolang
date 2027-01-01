use dolang::runtime::{Result, Strand};
use openssl::{hash::MessageDigest, pkcs5::pbkdf2_hmac};
use zeroize::Zeroize;

use super::openssl_err;
use crate::crypto::pbkdf2::Pbkdf2Hash;

fn digest_for(hash: Pbkdf2Hash) -> MessageDigest {
    match hash {
        Pbkdf2Hash::Sha1 => MessageDigest::sha1(),
        Pbkdf2Hash::Sha256 => MessageDigest::sha256(),
        Pbkdf2Hash::Sha384 => MessageDigest::sha384(),
        Pbkdf2Hash::Sha512 => MessageDigest::sha512(),
    }
}

pub(crate) async fn derive<'v, 's>(
    strand: &mut Strand<'v, 's>,
    hash: Pbkdf2Hash,
    password: &[u8],
    salt: &[u8],
    iterations: u32,
    out_len: usize,
) -> Result<'v, 's, Vec<u8>> {
    let mut out = vec![0u8; out_len];
    if let Err(e) = pbkdf2_hmac(
        password,
        salt,
        iterations as usize,
        digest_for(hash),
        &mut out,
    ) {
        out.zeroize();
        return Err(openssl_err(strand, e, "failed to derive PBKDF2 key"));
    }
    Ok(out)
}
