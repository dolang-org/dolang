use std::{ptr, sync::OnceLock};

use dolang::runtime::{Result, Strand};
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_AES_ALGORITHM, BCRYPT_CHAINING_MODE, BCRYPT_KEY_HANDLE, BCRYPT_OBJECT_LENGTH,
    BCryptCloseAlgorithmProvider, BCryptDecrypt, BCryptEncrypt, BCryptGenerateSymmetricKey,
    BCryptGetProperty, BCryptOpenAlgorithmProvider, BCryptSetProperty,
};
use zeroize::{Zeroize, Zeroizing};

use super::{AlgInfo, KeyGuard, bcrypt_message};
use crate::crypto_backend::{
    offload::{BackendError, BackendResult, offload, should_offload_bytes},
    pkcs7_pad, pkcs7_unpad,
};

// "ChainingModeCBC\0" as UTF-16LE.
const CHAIN_MODE_CBC: &[u16] = &[
    b'C' as u16,
    b'h' as u16,
    b'a' as u16,
    b'i' as u16,
    b'n' as u16,
    b'i' as u16,
    b'n' as u16,
    b'g' as u16,
    b'M' as u16,
    b'o' as u16,
    b'd' as u16,
    b'e' as u16,
    b'C' as u16,
    b'B' as u16,
    b'C' as u16,
    0,
];

fn aes_cbc_provider() -> std::result::Result<&'static AlgInfo, i32> {
    static PROVIDER: OnceLock<std::result::Result<AlgInfo, i32>> = OnceLock::new();
    PROVIDER
        .get_or_init(|| {
            let mut handle = ptr::null_mut();
            let status = unsafe {
                BCryptOpenAlgorithmProvider(&mut handle, BCRYPT_AES_ALGORITHM, ptr::null(), 0)
            };
            if status < 0 {
                return Err(status);
            }
            let status = unsafe {
                BCryptSetProperty(
                    handle,
                    BCRYPT_CHAINING_MODE,
                    CHAIN_MODE_CBC.as_ptr().cast::<u8>(),
                    std::mem::size_of_val(CHAIN_MODE_CBC) as u32,
                    0,
                )
            };
            if status < 0 {
                unsafe {
                    BCryptCloseAlgorithmProvider(handle, 0);
                }
                return Err(status);
            }
            let mut obj_len: u32 = 0;
            let mut result_len: u32 = 0;
            let status = unsafe {
                BCryptGetProperty(
                    handle,
                    BCRYPT_OBJECT_LENGTH,
                    (&raw mut obj_len).cast::<u8>(),
                    std::mem::size_of::<u32>() as u32,
                    &mut result_len,
                    0,
                )
            };
            if status < 0 {
                unsafe {
                    BCryptCloseAlgorithmProvider(handle, 0);
                }
                return Err(status);
            }
            Ok(AlgInfo {
                handle,
                object_len: obj_len as usize,
            })
        })
        .as_ref()
        .map_err(|&s| s)
}

fn import_key_sync(key: &[u8]) -> BackendResult<KeyGuard> {
    let alg = aes_cbc_provider().map_err(|s| {
        BackendError::ntstatus(bcrypt_message(s, "failed to open CNG AES-CBC provider"), s)
    })?;
    let mut key_object = vec![0u8; alg.object_len];
    let mut handle: BCRYPT_KEY_HANDLE = ptr::null_mut();
    let key_len = u32::try_from(key.len())
        .map_err(|_| BackendError::value("AES-CBC key exceeds CNG maximum length"))?;
    let status = unsafe {
        BCryptGenerateSymmetricKey(
            alg.handle,
            &mut handle,
            key_object.as_mut_ptr(),
            key_object.len() as u32,
            key.as_ptr(),
            key_len,
            0,
        )
    };
    if status < 0 {
        key_object.zeroize();
        return Err(BackendError::ntstatus(
            bcrypt_message(status, "failed to import AES-CBC key"),
            status,
        ));
    }
    Ok(KeyGuard { handle, key_object })
}

fn encrypt_sync(key: &[u8], iv: &[u8; 16], plaintext: &[u8]) -> BackendResult<Vec<u8>> {
    let guard = import_key_sync(key)?;
    let padded = pkcs7_pad(plaintext);
    let in_len = u32::try_from(padded.len())
        .map_err(|_| BackendError::value("AES-CBC plaintext exceeds CNG maximum length"))?;
    let mut iv_buf = *iv;
    let mut out = vec![0u8; padded.len()];
    let mut result_len: u32 = 0;
    let status = unsafe {
        BCryptEncrypt(
            guard.handle,
            padded.as_ptr(),
            in_len,
            ptr::null(),
            iv_buf.as_mut_ptr(),
            iv_buf.len() as u32,
            out.as_mut_ptr(),
            in_len,
            &mut result_len,
            0,
        )
    };
    if status < 0 {
        return Err(BackendError::ntstatus(
            bcrypt_message(status, "failed to encrypt AES-CBC plaintext"),
            status,
        ));
    }
    if result_len as usize != padded.len() {
        return Err(BackendError::runtime(
            "CNG AES-CBC encryption returned unexpected output length",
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
    let guard = import_key_sync(key)?;
    let ct_len = u32::try_from(ciphertext.len())
        .map_err(|_| BackendError::value("AES-CBC ciphertext exceeds CNG maximum length"))?;
    let mut iv_buf = *iv;
    let mut out = Zeroizing::new(vec![0u8; ciphertext.len()]);
    let mut result_len: u32 = 0;
    let status = unsafe {
        BCryptDecrypt(
            guard.handle,
            ciphertext.as_ptr(),
            ct_len,
            ptr::null(),
            iv_buf.as_mut_ptr(),
            iv_buf.len() as u32,
            out.as_mut_ptr(),
            ct_len,
            &mut result_len,
            0,
        )
    };
    if status < 0 {
        return Err(BackendError::ntstatus(
            bcrypt_message(status, "failed to decrypt AES-CBC ciphertext"),
            status,
        ));
    }
    if result_len as usize != ciphertext.len() {
        return Err(BackendError::runtime(
            "CNG AES-CBC decryption returned unexpected output length",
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
