use cryptokit::{
    CryptoKitError,
    aes_gcm::{AesGcm, AesGcmSealedBox},
    symmetric::SymmetricKey,
};
use dolang::runtime::{Result, Strand};
use zeroize::Zeroizing;

use crate::{
    crypto::aes_gcm::NONCE_LEN,
    crypto_backend::offload::{BackendError, BackendResult, offload, should_offload_bytes},
};

fn encrypt_sync(
    key: &[u8],
    nonce: &[u8; NONCE_LEN],
    aad: &[u8],
    plaintext: &[u8],
) -> BackendResult<Vec<u8>> {
    let sym_key = SymmetricKey::from_bytes(key.to_vec());
    let sealed = AesGcm::seal_with_aad(plaintext, &sym_key, Some(nonce), aad)
        .map_err(|e| BackendError::runtime(format!("failed to encrypt AES-GCM plaintext: {e}")))?;
    Ok(sealed.into_combined())
}

fn decrypt_sync(key: &[u8], aad: &[u8], sealed: &[u8]) -> BackendResult<Zeroizing<Vec<u8>>> {
    let sym_key = SymmetricKey::from_bytes(key.to_vec());
    let sealed_box = AesGcmSealedBox::from_combined(sealed.to_vec())
        .map_err(|e| BackendError::data(format!("invalid AES-GCM sealed data: {e}")))?;
    let plaintext = AesGcm::open_with_aad(&sealed_box, &sym_key, aad).map_err(|e| match e {
        CryptoKitError::DecryptionFailed(detail) => {
            let msg = if detail.is_empty() {
                "AES-GCM authentication failed".to_owned()
            } else {
                format!("AES-GCM authentication failed: {detail}")
            };
            BackendError::auth(msg)
        }
        other => BackendError::runtime(format!("failed to decrypt AES-GCM ciphertext: {other}")),
    })?;
    Ok(Zeroizing::new(plaintext))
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
