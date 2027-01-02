use std::{ffi::c_void, ptr, sync::OnceLock};

use dolang::runtime::{Result, Strand};
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_HKDF_ALGORITHM, BCRYPT_HKDF_HASH_ALGORITHM, BCRYPT_HKDF_PRK_AND_FINALIZE,
    BCRYPT_KEY_HANDLE, BCryptBuffer, BCryptBufferDesc, BCryptGenerateSymmetricKey,
    BCryptKeyDerivation, BCryptSetProperty, KDF_HKDF_INFO,
};
use zeroize::{Zeroize, Zeroizing};

use super::{AlgInfo, KeyGuard, bcrypt_message, hmac::InnerHmac, open_provider};
use crate::{
    crypto::{hkdf::HkdfHash, hmac::HmacHash},
    crypto_backend::offload::{BackendError, BackendResult, offload, should_offload_bytes},
};

const BCRYPTBUFFER_VERSION: u32 = 0;

fn hkdf_provider() -> std::result::Result<&'static AlgInfo, i32> {
    static PROVIDER: OnceLock<std::result::Result<AlgInfo, i32>> = OnceLock::new();
    PROVIDER
        .get_or_init(|| open_provider(BCRYPT_HKDF_ALGORITHM, 0))
        .as_ref()
        .map_err(|&s| s)
}

fn hash_name_utf16(hash: HkdfHash) -> &'static [u16] {
    match hash {
        HkdfHash::Sha256 => &[
            b'S' as u16,
            b'H' as u16,
            b'A' as u16,
            b'2' as u16,
            b'5' as u16,
            b'6' as u16,
            0,
        ],
        HkdfHash::Sha384 => &[
            b'S' as u16,
            b'H' as u16,
            b'A' as u16,
            b'3' as u16,
            b'8' as u16,
            b'4' as u16,
            0,
        ],
        HkdfHash::Sha512 => &[
            b'S' as u16,
            b'H' as u16,
            b'A' as u16,
            b'5' as u16,
            b'1' as u16,
            b'2' as u16,
            0,
        ],
    }
}

fn expand_sync(
    hash: HkdfHash,
    prk: &[u8],
    info: &[u8],
    out_len: usize,
) -> BackendResult<Zeroizing<Vec<u8>>> {
    let alg = hkdf_provider().map_err(|s| {
        BackendError::ntstatus(bcrypt_message(s, "failed to open CNG HKDF provider"), s)
    })?;
    let mut key_object = vec![0u8; alg.object_len];
    let mut handle: BCRYPT_KEY_HANDLE = ptr::null_mut();
    // PRK is always HashLen (32/48/64) bytes, avoiding CNG's empty-secret and
    // large-secret limits in `BCryptGenerateSymmetricKey` for `BCRYPT_HKDF_ALGORITHM`.
    debug_assert!(!prk.is_empty());
    let key_len = u32::try_from(prk.len())
        .map_err(|_| BackendError::value("HKDF key exceeds CNG maximum length"))?;
    let status = unsafe {
        BCryptGenerateSymmetricKey(
            alg.handle,
            &mut handle,
            key_object.as_mut_ptr(),
            key_object.len() as u32,
            prk.as_ptr(),
            key_len,
            0,
        )
    };
    if status < 0 {
        key_object.zeroize();
        return Err(BackendError::ntstatus(
            bcrypt_message(status, "failed to import HKDF key"),
            status,
        ));
    }
    let guard = KeyGuard { handle, key_object };

    let alg_name = hash_name_utf16(hash);
    let status = unsafe {
        BCryptSetProperty(
            guard.handle,
            BCRYPT_HKDF_HASH_ALGORITHM,
            alg_name.as_ptr().cast::<u8>(),
            std::mem::size_of_val(alg_name) as u32,
            0,
        )
    };
    if status < 0 {
        return Err(BackendError::ntstatus(
            bcrypt_message(status, "failed to set HKDF hash algorithm"),
            status,
        ));
    }

    let status = unsafe {
        BCryptSetProperty(
            guard.handle,
            BCRYPT_HKDF_PRK_AND_FINALIZE,
            ptr::null(),
            0,
            0,
        )
    };
    if status < 0 {
        return Err(BackendError::ntstatus(
            bcrypt_message(status, "failed to finalize HKDF PRK"),
            status,
        ));
    }

    let info_len = u32::try_from(info.len())
        .map_err(|_| BackendError::value("HKDF info exceeds CNG maximum length"))?;
    let mut buffer = BCryptBuffer {
        cbBuffer: info_len,
        BufferType: KDF_HKDF_INFO,
        pvBuffer: if info.is_empty() {
            ptr::null_mut()
        } else {
            info.as_ptr() as *mut c_void
        },
    };
    let desc = BCryptBufferDesc {
        ulVersion: BCRYPTBUFFER_VERSION,
        cBuffers: if info.is_empty() { 0 } else { 1 },
        pBuffers: if info.is_empty() {
            ptr::null_mut()
        } else {
            &mut buffer
        },
    };
    let mut out = Zeroizing::new(vec![0u8; out_len]);
    let mut derived_len: u32 = 0;
    let status = unsafe {
        BCryptKeyDerivation(
            guard.handle,
            &desc,
            out.as_mut_ptr(),
            out.len() as u32,
            &mut derived_len,
            0,
        )
    };
    if status < 0 {
        return Err(BackendError::ntstatus(
            bcrypt_message(status, "failed to derive HKDF key"),
            status,
        ));
    }
    if derived_len as usize != out_len {
        return Err(BackendError::runtime(
            "CNG HKDF returned unexpected output length",
        ));
    }
    Ok(out)
}

fn extract_sync(hash: HkdfHash, ikm: &[u8], salt: &[u8]) -> BackendResult<Zeroizing<Vec<u8>>> {
    let hmac_hash = match hash {
        HkdfHash::Sha256 => HmacHash::Sha256,
        HkdfHash::Sha384 => HmacHash::Sha384,
        HkdfHash::Sha512 => HmacHash::Sha512,
    };
    let zeros = [0u8; 64];
    let effective_salt = if salt.is_empty() {
        &zeros[..hash.output_len()]
    } else {
        salt
    };
    let mut mac = InnerHmac::new_sync(hmac_hash, effective_salt)?;
    mac.update_raw(ikm)?;
    let prk = mac.finalize_sync()?;
    Ok(Zeroizing::new(prk.as_ref().to_vec()))
}

pub(crate) async fn derive<'v, 's>(
    strand: &mut Strand<'v, 's>,
    hash: HkdfHash,
    ikm: &[u8],
    salt: &[u8],
    info: &[u8],
    out_len: usize,
) -> Result<'v, 's, Zeroizing<Vec<u8>>> {
    if should_offload_bytes(
        ikm.len()
            .saturating_add(salt.len())
            .saturating_add(info.len()),
    ) {
        let ikm = Zeroizing::new(ikm.to_vec());
        let salt = Zeroizing::new(salt.to_vec());
        let info = Zeroizing::new(info.to_vec());
        return offload(move || {
            let prk = extract_sync(hash, &ikm, &salt)?;
            expand_sync(hash, &prk, &info, out_len)
        })
        .await
        .map_err(|e| e.into_error(strand));
    }
    let prk = extract_sync(hash, ikm, salt).map_err(|e| e.into_error(strand))?;
    expand_sync(hash, &prk, info, out_len).map_err(|e| e.into_error(strand))
}

pub(crate) async fn extract<'v, 's>(
    strand: &mut Strand<'v, 's>,
    hash: HkdfHash,
    ikm: &[u8],
    salt: &[u8],
) -> Result<'v, 's, Zeroizing<Vec<u8>>> {
    if should_offload_bytes(ikm.len().saturating_add(salt.len())) {
        let ikm = Zeroizing::new(ikm.to_vec());
        let salt = Zeroizing::new(salt.to_vec());
        return offload(move || extract_sync(hash, &ikm, &salt))
            .await
            .map_err(|e| e.into_error(strand));
    }
    extract_sync(hash, ikm, salt).map_err(|e| e.into_error(strand))
}

pub(crate) async fn expand<'v, 's>(
    strand: &mut Strand<'v, 's>,
    hash: HkdfHash,
    prk: &[u8],
    info: &[u8],
    out_len: usize,
) -> Result<'v, 's, Zeroizing<Vec<u8>>> {
    if should_offload_bytes(info.len()) {
        let prk = Zeroizing::new(prk.to_vec());
        let info = Zeroizing::new(info.to_vec());
        return offload(move || expand_sync(hash, &prk, &info, out_len))
            .await
            .map_err(|e| e.into_error(strand));
    }
    expand_sync(hash, prk, info, out_len).map_err(|e| e.into_error(strand))
}
