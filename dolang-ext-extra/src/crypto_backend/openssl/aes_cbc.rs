use dolang::runtime::{Result, Strand};
use openssl::symm::{Cipher, Crypter, Mode};
use zeroize::Zeroizing;

use crate::crypto_backend::{
    offload::{BackendError, BackendResult, offload, should_offload_bytes},
    pkcs7_pad, pkcs7_unpad,
};

const CHUNK_SIZE: usize = 1 << 30;

fn cipher_for(key: &[u8]) -> Cipher {
    match key.len() {
        16 => Cipher::aes_128_cbc(),
        32 => Cipher::aes_256_cbc(),
        _ => unreachable!("AES-CBC key length validated by caller"),
    }
}

fn encrypt_sync(key: &[u8], iv: &[u8; 16], plaintext: &[u8]) -> BackendResult<Vec<u8>> {
    let cipher = cipher_for(key);
    let padded = pkcs7_pad(plaintext);
    let mut c = Crypter::new(cipher, Mode::Encrypt, key, Some(iv))
        .map_err(|e| BackendError::runtime(format!("failed to initialize AES-CBC: {e}")))?;
    c.pad(false);
    let mut out = vec![0u8; padded.len() + cipher.block_size()];
    let mut count = 0;
    for chunk in padded.chunks(CHUNK_SIZE) {
        count += c.update(chunk, &mut out[count..]).map_err(|e| {
            BackendError::runtime(format!("failed to encrypt AES-CBC plaintext: {e}"))
        })?;
    }
    let rest = c.finalize(&mut out[count..]).map_err(|e| {
        BackendError::runtime(format!("failed to finalize AES-CBC encryption: {e}"))
    })?;
    out.truncate(count + rest);
    Ok(out)
}

fn decrypt_sync(
    key: &[u8],
    iv: &[u8; 16],
    ciphertext: &[u8],
) -> BackendResult<Option<Zeroizing<Vec<u8>>>> {
    if ciphertext.is_empty() || !ciphertext.len().is_multiple_of(16) {
        return Ok(None);
    }
    let cipher = cipher_for(key);
    let mut c = Crypter::new(cipher, Mode::Decrypt, key, Some(iv))
        .map_err(|e| BackendError::runtime(format!("failed to initialize AES-CBC: {e}")))?;
    c.pad(false);
    let mut out = Zeroizing::new(vec![0u8; ciphertext.len() + cipher.block_size()]);
    let mut count = 0;
    for chunk in ciphertext.chunks(CHUNK_SIZE) {
        count += c.update(chunk, &mut out[count..]).map_err(|e| {
            BackendError::runtime(format!("failed to decrypt AES-CBC ciphertext: {e}"))
        })?;
    }
    let rest = c.finalize(&mut out[count..]).map_err(|e| {
        BackendError::runtime(format!("failed to finalize AES-CBC decryption: {e}"))
    })?;
    out.truncate(count + rest);
    if pkcs7_unpad(&mut out) {
        Ok(Some(out))
    } else {
        Ok(None)
    }
}

pub(crate) async fn encrypt<'v, 's>(
    strand: &mut Strand<'v, 's>,
    key: &[u8],
    iv: &[u8; 16],
    plaintext: &[u8],
) -> Result<'v, 's, Vec<u8>> {
    if should_offload_bytes(plaintext.len()) {
        let key = Zeroizing::new(key.to_vec());
        let iv = *iv;
        let plaintext = Zeroizing::new(plaintext.to_vec());
        return offload(move || encrypt_sync(&key, &iv, &plaintext))
            .await
            .map_err(|e| e.into_error(strand));
    }
    encrypt_sync(key, iv, plaintext).map_err(|e| e.into_error(strand))
}

pub(crate) async fn decrypt<'v, 's>(
    strand: &mut Strand<'v, 's>,
    key: &[u8],
    iv: &[u8; 16],
    ciphertext: &[u8],
) -> Result<'v, 's, Option<Zeroizing<Vec<u8>>>> {
    if should_offload_bytes(ciphertext.len()) {
        let key = Zeroizing::new(key.to_vec());
        let iv = *iv;
        let ciphertext = ciphertext.to_vec();
        return offload(move || decrypt_sync(&key, &iv, &ciphertext))
            .await
            .map_err(|e| e.into_error(strand));
    }
    decrypt_sync(key, iv, ciphertext).map_err(|e| e.into_error(strand))
}
