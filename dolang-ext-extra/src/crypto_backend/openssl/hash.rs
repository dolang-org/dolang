use dolang::runtime::{Result, Strand};
use openssl::hash::MessageDigest;

use super::openssl_err;
use crate::crypto::rsa::HashAlgorithm;

pub(crate) async fn hash<'v, 's>(
    strand: &mut Strand<'v, 's>,
    alg: HashAlgorithm,
    data: &[u8],
) -> Result<'v, 's, Vec<u8>> {
    let md = match alg {
        HashAlgorithm::Sha256 => MessageDigest::sha256(),
        HashAlgorithm::Sha384 => MessageDigest::sha384(),
        HashAlgorithm::Sha512 => MessageDigest::sha512(),
    };
    let digest = openssl::hash::hash(md, data)
        .map_err(|e| openssl_err(strand, e, "failed to compute digest"))?;
    Ok(digest.to_vec())
}
