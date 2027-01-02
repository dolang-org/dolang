use dolang::runtime::{Result, Strand};
use openssl::symm::{Cipher, Crypter, Mode};
use zeroize::Zeroizing;

use crate::crypto_backend::offload::{BackendError, BackendResult, offload, should_offload_bytes};

const CHUNK_SIZE: usize = 1 << 30;

fn cipher_for(key: &[u8]) -> Cipher {
    match key.len() {
        16 => Cipher::aes_128_ctr(),
        32 => Cipher::aes_256_ctr(),
        _ => unreachable!("AES-CTR key length validated by caller"),
    }
}

fn apply_sync(key: &[u8], iv: &[u8; 16], input: &[u8]) -> BackendResult<Zeroizing<Vec<u8>>> {
    if input.is_empty() {
        return Ok(Zeroizing::new(Vec::new()));
    }
    let cipher = cipher_for(key);
    let mut c = Crypter::new(cipher, Mode::Encrypt, key, Some(iv))
        .map_err(|e| BackendError::runtime(format!("failed to initialize AES-CTR: {e}")))?;
    let mut out = Zeroizing::new(vec![0u8; input.len() + cipher.block_size()]);
    let mut count = 0;
    for chunk in input.chunks(CHUNK_SIZE) {
        count += c
            .update(chunk, &mut out[count..])
            .map_err(|e| BackendError::runtime(format!("failed to process AES-CTR data: {e}")))?;
    }
    let rest = c
        .finalize(&mut out[count..])
        .map_err(|e| BackendError::runtime(format!("failed to finalize AES-CTR: {e}")))?;
    out.truncate(count + rest);
    Ok(out)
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
    if should_offload_bytes(input.len()) {
        let key = Zeroizing::new(key.to_vec());
        let iv = *iv;
        let input = Zeroizing::new(input.to_vec());
        return offload(move || apply_sync(&key, &iv, &input))
            .await
            .map_err(|e| e.into_error(strand));
    }
    apply_sync(key, iv, input).map_err(|e| e.into_error(strand))
}
