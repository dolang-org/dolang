use cryptokit::{
    CryptoKitError,
    aes_gcm::{AesGcm, AesGcmSealedBox},
    symmetric::SymmetricKey,
};
use dolang::runtime::{Error, Result, Strand};
use zeroize::Zeroizing;

use super::cryptokit_err;
use crate::crypto::{aes_gcm::NONCE_LEN, error::auth_error};

pub(crate) async fn encrypt<'v, 's>(
    strand: &mut Strand<'v, 's>,
    key: &[u8],
    nonce: &[u8; NONCE_LEN],
    aad: &[u8],
    plaintext: &[u8],
) -> Result<'v, 's, Vec<u8>> {
    let sym_key = SymmetricKey::from_bytes(key.to_vec());
    let sealed = AesGcm::seal_with_aad(plaintext, &sym_key, Some(nonce), aad)
        .map_err(|e| cryptokit_err(strand, e, "failed to encrypt AES-GCM plaintext"))?;
    Ok(sealed.into_combined())
}

pub(crate) async fn decrypt<'v, 's>(
    strand: &mut Strand<'v, 's>,
    key: &[u8],
    aad: &[u8],
    sealed: &[u8],
) -> Result<'v, 's, Zeroizing<Vec<u8>>> {
    let sym_key = SymmetricKey::from_bytes(key.to_vec());
    let sealed_box = AesGcmSealedBox::from_combined(sealed.to_vec())
        .map_err(|e| Error::data(strand, format!("invalid AES-GCM sealed data: {e}")))?;
    let plaintext = AesGcm::open_with_aad(&sealed_box, &sym_key, aad).map_err(|e| match e {
        CryptoKitError::DecryptionFailed(detail) => {
            let msg = if detail.is_empty() {
                "AES-GCM authentication failed".to_owned()
            } else {
                format!("AES-GCM authentication failed: {detail}")
            };
            auth_error(strand, msg)
        }
        other => cryptokit_err(strand, other, "failed to decrypt AES-GCM ciphertext"),
    })?;
    Ok(Zeroizing::new(plaintext))
}
