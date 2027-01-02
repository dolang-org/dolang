use std::{ffi::c_void, ptr, sync::OnceLock};

use dolang::runtime::{Result, Strand};
use windows_sys::Win32::{
    Foundation::STATUS_AUTH_TAG_MISMATCH,
    Security::Cryptography::{
        BCRYPT_AES_ALGORITHM, BCRYPT_AUTH_MODE_CHAIN_CALLS_FLAG,
        BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO, BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO_VERSION,
        BCRYPT_CHAINING_MODE, BCRYPT_KEY_HANDLE, BCRYPT_OBJECT_LENGTH,
        BCryptCloseAlgorithmProvider, BCryptDecrypt, BCryptEncrypt, BCryptGenerateSymmetricKey,
        BCryptGetProperty, BCryptOpenAlgorithmProvider, BCryptSetProperty,
    },
};
use zeroize::{Zeroize, Zeroizing};

use super::{AlgInfo, KeyGuard, bcrypt_message, format_bcrypt_err};
use crate::{
    crypto::aes_gcm::{NONCE_LEN, TAG_LEN},
    crypto_backend::offload::{BackendError, BackendResult, offload, should_offload_bytes},
};

// "ChainingModeGCM\0" as UTF-16LE.
const CHAIN_MODE_GCM: &[u16] = &[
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
    b'G' as u16,
    b'C' as u16,
    b'M' as u16,
    0,
];

fn aes_gcm_provider() -> std::result::Result<&'static AlgInfo, i32> {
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
                    CHAIN_MODE_GCM.as_ptr().cast::<u8>(),
                    std::mem::size_of_val(CHAIN_MODE_GCM) as u32,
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
    let alg = aes_gcm_provider().map_err(|s| {
        BackendError::ntstatus(bcrypt_message(s, "failed to open CNG AES-GCM provider"), s)
    })?;
    let mut key_object = vec![0u8; alg.object_len];
    let mut handle: BCRYPT_KEY_HANDLE = ptr::null_mut();
    let key_len = u32::try_from(key.len())
        .map_err(|_| BackendError::value("AES-GCM key exceeds CNG maximum length"))?;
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
            bcrypt_message(status, "failed to import AES-GCM key"),
            status,
        ));
    }
    Ok(KeyGuard { handle, key_object })
}

fn make_auth_info(
    nonce: &[u8],
    aad: &[u8],
    tag: &mut [u8],
) -> BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO {
    BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO {
        cbSize: std::mem::size_of::<BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO>() as u32,
        dwInfoVersion: BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO_VERSION,
        pbNonce: nonce.as_ptr() as *mut u8,
        cbNonce: nonce.len() as u32,
        pbAuthData: if aad.is_empty() {
            ptr::null_mut()
        } else {
            aad.as_ptr() as *mut u8
        },
        cbAuthData: aad.len() as u32,
        pbTag: tag.as_mut_ptr(),
        cbTag: tag.len() as u32,
        ..Default::default()
    }
}

fn encrypt_sync(
    key: &[u8],
    nonce: &[u8; NONCE_LEN],
    aad: &[u8],
    plaintext: &[u8],
) -> BackendResult<Vec<u8>> {
    let guard = import_key_sync(key)?;
    let _ = u32::try_from(aad.len())
        .map_err(|_| BackendError::value("AES-GCM AAD exceeds CNG maximum length"))?;
    let pt_len = u32::try_from(plaintext.len())
        .map_err(|_| BackendError::value("AES-GCM plaintext exceeds CNG maximum length"))?;

    let mut out = vec![0u8; NONCE_LEN + plaintext.len() + TAG_LEN];
    out[..NONCE_LEN].copy_from_slice(nonce);
    let mut tag = [0u8; TAG_LEN];
    let mut mac_ctx = Zeroizing::new([0u8; TAG_LEN]);
    let mut info = make_auth_info(nonce, aad, &mut tag);
    let mut result_len: u32 = 0;

    if plaintext.is_empty() && dolang_winterop::is_wine() {
        // Wine's single-shot BCryptEncrypt skips writing the GCM tag when
        // cbInput == 0 (tracked in #2412). A chained AAD-only call followed by
        // the final empty call computes the tag under Wine, while native
        // Windows CNG takes the standard single-shot path below.
        info.pbMacContext = mac_ctx.as_mut_ptr();
        info.cbMacContext = mac_ctx.len() as u32;
        info.dwFlags = BCRYPT_AUTH_MODE_CHAIN_CALLS_FLAG;
        let status = unsafe {
            BCryptEncrypt(
                guard.handle,
                ptr::null(),
                0,
                (&raw mut info).cast::<c_void>(),
                ptr::null_mut(),
                0,
                ptr::null_mut(),
                0,
                &mut result_len,
                0,
            )
        };
        if status < 0 {
            return Err(BackendError::ntstatus(
                bcrypt_message(status, "failed to encrypt AES-GCM plaintext"),
                status,
            ));
        }
        info.pbAuthData = ptr::null_mut();
        info.cbAuthData = 0;
        info.dwFlags &= !BCRYPT_AUTH_MODE_CHAIN_CALLS_FLAG;
    }

    let (pt_ptr, ct_out_ptr) = if plaintext.is_empty() {
        (ptr::null(), ptr::null_mut())
    } else {
        (plaintext.as_ptr(), out[NONCE_LEN..].as_mut_ptr())
    };
    let status = unsafe {
        BCryptEncrypt(
            guard.handle,
            pt_ptr,
            pt_len,
            (&raw mut info).cast::<c_void>(),
            ptr::null_mut(),
            0,
            ct_out_ptr,
            pt_len,
            &mut result_len,
            0,
        )
    };
    if status < 0 {
        return Err(BackendError::ntstatus(
            bcrypt_message(status, "failed to encrypt AES-GCM plaintext"),
            status,
        ));
    }
    let ct_len = result_len as usize;
    if ct_len != plaintext.len() {
        return Err(BackendError::runtime(
            "CNG AES-GCM encryption returned unexpected output length",
        ));
    }
    out[NONCE_LEN + ct_len..NONCE_LEN + ct_len + TAG_LEN].copy_from_slice(&tag);
    Ok(out)
}

fn decrypt_sync(key: &[u8], aad: &[u8], sealed: &[u8]) -> BackendResult<Zeroizing<Vec<u8>>> {
    if sealed.len() < NONCE_LEN + TAG_LEN {
        return Err(BackendError::data(
            "AES-GCM sealed data must be at least 28 bytes",
        ));
    }
    let guard = import_key_sync(key)?;
    let nonce = &sealed[..NONCE_LEN];
    let ct_end = sealed.len() - TAG_LEN;
    let ciphertext = &sealed[NONCE_LEN..ct_end];
    let mut tag = [0u8; TAG_LEN];
    tag.copy_from_slice(&sealed[ct_end..]);

    let _ = u32::try_from(aad.len())
        .map_err(|_| BackendError::value("AES-GCM AAD exceeds CNG maximum length"))?;
    let ct_len = u32::try_from(ciphertext.len())
        .map_err(|_| BackendError::value("AES-GCM ciphertext exceeds CNG maximum length"))?;

    let mut info = make_auth_info(nonce, aad, &mut tag);
    let mut out = Zeroizing::new(vec![0u8; ciphertext.len()]);
    let mut result_len: u32 = 0;

    let (ct_ptr, out_ptr) = if ciphertext.is_empty() {
        (ptr::null(), ptr::null_mut())
    } else {
        (ciphertext.as_ptr(), out.as_mut_ptr())
    };
    let status = unsafe {
        BCryptDecrypt(
            guard.handle,
            ct_ptr,
            ct_len,
            (&raw mut info).cast::<c_void>(),
            ptr::null_mut(),
            0,
            out_ptr,
            ct_len,
            &mut result_len,
            0,
        )
    };
    if status == STATUS_AUTH_TAG_MISMATCH {
        return Err(BackendError::auth_ntstatus(
            format_bcrypt_err(status, "AES-GCM authentication failed"),
            status,
        ));
    }
    if status < 0 {
        return Err(BackendError::ntstatus(
            bcrypt_message(status, "failed to decrypt AES-GCM ciphertext"),
            status,
        ));
    }
    if result_len as usize != ciphertext.len() {
        return Err(BackendError::runtime(
            "CNG AES-GCM decryption returned unexpected output length",
        ));
    }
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
