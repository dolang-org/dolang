use dolang::runtime::{Result, Strand};
use openssl::symm::{Cipher, Crypter, Mode};
use zeroize::Zeroizing;

use crate::{
    crypto::aes_gcm::{NONCE_LEN, TAG_LEN},
    crypto_backend::offload::{BackendError, BackendResult, offload, should_offload_bytes},
};

const CHUNK_SIZE: usize = 1 << 30;

fn cipher_for(key: &[u8]) -> Cipher {
    match key.len() {
        16 => Cipher::aes_128_gcm(),
        32 => Cipher::aes_256_gcm(),
        _ => unreachable!("AES-GCM key length validated by caller"),
    }
}

fn encrypt_sync(
    key: &[u8],
    nonce: &[u8; NONCE_LEN],
    aad: &[u8],
    plaintext: &[u8],
) -> BackendResult<Vec<u8>> {
    let cipher = cipher_for(key);
    let mut c = Crypter::new(cipher, Mode::Encrypt, key, Some(nonce))
        .map_err(|e| BackendError::runtime(format!("failed to initialize AES-GCM: {e}")))?;
    for chunk in aad.chunks(CHUNK_SIZE) {
        c.aad_update(chunk)
            .map_err(|e| BackendError::runtime(format!("failed to authenticate AAD: {e}")))?;
    }
    let extra = cipher.block_size().max(TAG_LEN);
    let mut out = Vec::with_capacity(NONCE_LEN + plaintext.len() + extra);
    out.extend_from_slice(nonce);
    out.resize(NONCE_LEN + plaintext.len() + cipher.block_size(), 0);
    let mut count = 0;
    for chunk in plaintext.chunks(CHUNK_SIZE) {
        count += c
            .update(chunk, &mut out[NONCE_LEN + count..])
            .map_err(|e| {
                BackendError::runtime(format!("failed to encrypt AES-GCM plaintext: {e}"))
            })?;
    }
    let rest = c.finalize(&mut out[NONCE_LEN + count..]).map_err(|e| {
        BackendError::runtime(format!("failed to finalize AES-GCM encryption: {e}"))
    })?;
    out.truncate(NONCE_LEN + count + rest);
    let mut tag = [0u8; TAG_LEN];
    c.get_tag(&mut tag)
        .map_err(|e| BackendError::runtime(format!("failed to get AES-GCM tag: {e}")))?;
    out.extend_from_slice(&tag);
    Ok(out)
}

fn decrypt_sync(key: &[u8], aad: &[u8], sealed: &[u8]) -> BackendResult<Zeroizing<Vec<u8>>> {
    if sealed.len() < NONCE_LEN + TAG_LEN {
        return Err(BackendError::data(
            "AES-GCM sealed data must be at least 28 bytes",
        ));
    }
    let nonce = &sealed[..NONCE_LEN];
    let ct_end = sealed.len() - TAG_LEN;
    let ciphertext = &sealed[NONCE_LEN..ct_end];
    let tag = &sealed[ct_end..];

    let cipher = cipher_for(key);
    let mut c = Crypter::new(cipher, Mode::Decrypt, key, Some(nonce))
        .map_err(|e| BackendError::runtime(format!("failed to initialize AES-GCM: {e}")))?;
    for chunk in aad.chunks(CHUNK_SIZE) {
        c.aad_update(chunk)
            .map_err(|e| BackendError::runtime(format!("failed to authenticate AAD: {e}")))?;
    }
    // Use Crypter directly (not symm::decrypt_aead) so unauthenticated output
    // bytes are always zeroized if tag verification fails.
    let mut out = Zeroizing::new(vec![0u8; ciphertext.len() + cipher.block_size()]);
    let mut count = 0;
    for chunk in ciphertext.chunks(CHUNK_SIZE) {
        count += c.update(chunk, &mut out[count..]).map_err(|e| {
            BackendError::runtime(format!("failed to decrypt AES-GCM ciphertext: {e}"))
        })?;
    }
    c.set_tag(tag)
        .map_err(|e| BackendError::runtime(format!("failed to set AES-GCM tag: {e}")))?;
    let rest = c.finalize(&mut out[count..]).map_err(|e| {
        let msg = if e.errors().is_empty() {
            "AES-GCM authentication failed".to_owned()
        } else {
            format!("AES-GCM authentication failed: {e}")
        };
        BackendError::auth(msg)
    })?;
    out.truncate(count + rest);
    Ok(out)
}

pub(crate) async fn encrypt<'v, 's>(
    strand: &mut Strand<'v, 's>,
    key: &[u8],
    nonce: &[u8; NONCE_LEN],
    aad: &[u8],
    plaintext: &[u8],
) -> Result<'v, 's, Vec<u8>> {
    if should_offload_bytes(aad.len().saturating_add(plaintext.len())) {
        let key = Zeroizing::new(key.to_vec());
        let nonce = *nonce;
        let aad = aad.to_vec();
        let plaintext = Zeroizing::new(plaintext.to_vec());
        return offload(move || encrypt_sync(&key, &nonce, &aad, &plaintext))
            .await
            .map_err(|e| e.into_error(strand));
    }
    encrypt_sync(key, nonce, aad, plaintext).map_err(|e| e.into_error(strand))
}

pub(crate) async fn decrypt<'v, 's>(
    strand: &mut Strand<'v, 's>,
    key: &[u8],
    aad: &[u8],
    sealed: &[u8],
) -> Result<'v, 's, Zeroizing<Vec<u8>>> {
    if should_offload_bytes(aad.len().saturating_add(sealed.len())) {
        let key = Zeroizing::new(key.to_vec());
        let aad = aad.to_vec();
        let sealed = sealed.to_vec();
        return offload(move || decrypt_sync(&key, &aad, &sealed))
            .await
            .map_err(|e| e.into_error(strand));
    }
    decrypt_sync(key, aad, sealed).map_err(|e| e.into_error(strand))
}
