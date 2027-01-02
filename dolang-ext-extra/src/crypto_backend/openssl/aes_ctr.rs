use dolang::runtime::{Result, Strand};
use openssl::symm::{Cipher, Crypter, Mode};
use zeroize::Zeroizing;

use super::openssl_err;

const CHUNK_SIZE: usize = 1 << 30;

fn cipher_for(key: &[u8]) -> Cipher {
    match key.len() {
        16 => Cipher::aes_128_ctr(),
        32 => Cipher::aes_256_ctr(),
        _ => unreachable!("AES-CTR key length validated by caller"),
    }
}

/// Encrypts or decrypts `input` with AES-128-CTR or AES-256-CTR using a
/// 128-bit big-endian initial counter `iv`.
pub(crate) async fn apply<'v, 's>(
    strand: &mut Strand<'v, 's>,
    key: &[u8],
    iv: &[u8; 16],
    input: &[u8],
) -> Result<'v, 's, Zeroizing<Vec<u8>>> {
    if input.is_empty() {
        return Ok(Zeroizing::new(Vec::new()));
    }
    let cipher = cipher_for(key);
    let mut c = Crypter::new(cipher, Mode::Encrypt, key, Some(iv))
        .map_err(|e| openssl_err(strand, e, "failed to initialize AES-CTR"))?;
    let mut out = Zeroizing::new(vec![0u8; input.len() + cipher.block_size()]);
    let mut count = 0;
    for chunk in input.chunks(CHUNK_SIZE) {
        count += c
            .update(chunk, &mut out[count..])
            .map_err(|e| openssl_err(strand, e, "failed to process AES-CTR data"))?;
    }
    let rest = c
        .finalize(&mut out[count..])
        .map_err(|e| openssl_err(strand, e, "failed to finalize AES-CTR"))?;
    out.truncate(count + rest);
    Ok(out)
}
