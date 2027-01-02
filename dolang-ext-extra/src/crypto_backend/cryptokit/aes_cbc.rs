use std::ffi::c_void;

use dolang::runtime::{Result, Strand};
use zeroize::Zeroizing;

use crate::crypto_backend::{
    offload::{BackendError, BackendResult, offload, should_offload_bytes},
    pkcs7_pad, pkcs7_unpad,
};

const K_CC_ENCRYPT: u32 = 0;
const K_CC_DECRYPT: u32 = 1;
const K_CC_ALGORITHM_AES: u32 = 0;
const K_CC_SUCCESS: i32 = 0;

unsafe extern "C" {
    fn CCCrypt(
        op: u32,
        alg: u32,
        options: u32,
        key: *const c_void,
        key_length: usize,
        iv: *const c_void,
        data_in: *const c_void,
        data_in_length: usize,
        data_out: *mut c_void,
        data_out_available: usize,
        data_out_moved: *mut usize,
    ) -> i32;
}

fn encrypt_sync(key: &[u8], iv: &[u8; 16], plaintext: &[u8]) -> BackendResult<Vec<u8>> {
    let padded = pkcs7_pad(plaintext);
    let mut out = vec![0u8; padded.len()];
    let mut moved: usize = 0;
    let status = unsafe {
        CCCrypt(
            K_CC_ENCRYPT,
            K_CC_ALGORITHM_AES,
            0,
            key.as_ptr().cast(),
            key.len(),
            iv.as_ptr().cast(),
            padded.as_ptr().cast(),
            padded.len(),
            out.as_mut_ptr().cast(),
            out.len(),
            &mut moved,
        )
    };
    if status != K_CC_SUCCESS {
        return Err(BackendError::runtime(format!(
            "failed to encrypt AES-CBC plaintext: CommonCrypto status {status}"
        )));
    }
    if moved != padded.len() {
        return Err(BackendError::runtime(
            "CommonCrypto AES-CBC encryption returned unexpected output length",
        ));
    }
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
    let mut out = Zeroizing::new(vec![0u8; ciphertext.len()]);
    let mut moved: usize = 0;
    let status = unsafe {
        CCCrypt(
            K_CC_DECRYPT,
            K_CC_ALGORITHM_AES,
            0,
            key.as_ptr().cast(),
            key.len(),
            iv.as_ptr().cast(),
            ciphertext.as_ptr().cast(),
            ciphertext.len(),
            out.as_mut_ptr().cast(),
            out.len(),
            &mut moved,
        )
    };
    if status != K_CC_SUCCESS {
        return Err(BackendError::runtime(format!(
            "failed to decrypt AES-CBC ciphertext: CommonCrypto status {status}"
        )));
    }
    if moved != ciphertext.len() {
        return Err(BackendError::runtime(
            "CommonCrypto AES-CBC decryption returned unexpected output length",
        ));
    }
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
