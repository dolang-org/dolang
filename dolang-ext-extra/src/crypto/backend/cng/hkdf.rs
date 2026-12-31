use std::{ffi::c_void, ptr, sync::OnceLock};

use dolang::runtime::{Error, Result, Strand};
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_ALG_HANDLE, BCRYPT_HKDF_ALGORITHM, BCRYPT_HKDF_HASH_ALGORITHM,
    BCRYPT_HKDF_PRK_AND_FINALIZE, BCRYPT_HKDF_SALT_AND_FINALIZE, BCRYPT_KEY_HANDLE,
    BCRYPT_OBJECT_LENGTH, BCryptBuffer, BCryptBufferDesc, BCryptDestroyKey,
    BCryptGenerateSymmetricKey, BCryptGetProperty, BCryptKeyDerivation,
    BCryptOpenAlgorithmProvider, BCryptSetProperty, KDF_HKDF_INFO,
};
use zeroize::Zeroize;

use super::{bcrypt_err, hmac::InnerHmac};
use crate::crypto::{hkdf::HkdfHash, hmac::HmacHash};

const BCRYPTBUFFER_VERSION: u32 = 0;

struct AlgInfo {
    handle: BCRYPT_ALG_HANDLE,
    object_len: usize,
}

unsafe impl Send for AlgInfo {}
unsafe impl Sync for AlgInfo {}

struct KeyGuard {
    handle: BCRYPT_KEY_HANDLE,
    key_object: Vec<u8>,
}

impl Drop for KeyGuard {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                BCryptDestroyKey(self.handle);
            }
            self.handle = ptr::null_mut();
        }
        self.key_object.zeroize();
    }
}

fn hkdf_provider() -> std::result::Result<&'static AlgInfo, i32> {
    static PROVIDER: OnceLock<std::result::Result<AlgInfo, i32>> = OnceLock::new();
    PROVIDER
        .get_or_init(|| {
            let mut handle: BCRYPT_ALG_HANDLE = ptr::null_mut();
            let status = unsafe {
                BCryptOpenAlgorithmProvider(&mut handle, BCRYPT_HKDF_ALGORITHM, ptr::null(), 0)
            };
            if status < 0 {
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

fn run_hkdf<'v, 's>(
    strand: &mut Strand<'v, 's>,
    hash: HkdfHash,
    key: &[u8],
    salt: Option<&[u8]>,
    info: &[u8],
    out_len: usize,
) -> Result<'v, 's, Vec<u8>> {
    let alg =
        hkdf_provider().map_err(|s| bcrypt_err(strand, s, "failed to open CNG HKDF provider"))?;
    let mut key_object = vec![0u8; alg.object_len];
    let mut handle: BCRYPT_KEY_HANDLE = ptr::null_mut();
    // Windows CNG's `BCRYPT_HKDF_ALGORITHM` rejects a null/empty secret in
    // `BCryptGenerateSymmetricKey` with STATUS_INVALID_PARAMETER (0xc000000d).
    // Callers route empty IKM through `extract` + `expand`, and PRK is always
    // HashLen bytes.
    debug_assert!(!key.is_empty());
    let key_len = u32::try_from(key.len())
        .map_err(|_| Error::value(strand, "HKDF key exceeds CNG maximum length"))?;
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
        return Err(bcrypt_err(strand, status, "failed to import HKDF key"));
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
        return Err(bcrypt_err(
            strand,
            status,
            "failed to set HKDF hash algorithm",
        ));
    }

    match salt {
        Some(salt_bytes) => {
            // Pass explicit zero bytes instead of (NULL, 0) for an empty salt:
            // RFC 5869 defines them identically, and Wine's bcrypt skips
            // HKDF-Extract when BCRYPT_HKDF_SALT_AND_FINALIZE receives (NULL, 0).
            let zeros = [0u8; 64];
            let effective_salt = if salt_bytes.is_empty() {
                &zeros[..hash.output_len()]
            } else {
                salt_bytes
            };
            let salt_len = u32::try_from(effective_salt.len())
                .map_err(|_| Error::value(strand, "HKDF salt exceeds CNG maximum length"))?;
            let status = unsafe {
                BCryptSetProperty(
                    guard.handle,
                    BCRYPT_HKDF_SALT_AND_FINALIZE,
                    effective_salt.as_ptr(),
                    salt_len,
                    0,
                )
            };
            if status < 0 {
                return Err(bcrypt_err(strand, status, "failed to finalize HKDF salt"));
            }
        }
        None => {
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
                return Err(bcrypt_err(strand, status, "failed to finalize HKDF PRK"));
            }
        }
    }

    let info_len = u32::try_from(info.len())
        .map_err(|_| Error::value(strand, "HKDF info exceeds CNG maximum length"))?;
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
    let mut out = vec![0u8; out_len];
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
        out.zeroize();
        return Err(bcrypt_err(strand, status, "failed to derive HKDF key"));
    }
    out.truncate(derived_len as usize);
    Ok(out)
}

pub(crate) async fn derive<'v, 's>(
    strand: &mut Strand<'v, 's>,
    hash: HkdfHash,
    ikm: &[u8],
    salt: &[u8],
    info: &[u8],
    out_len: usize,
) -> Result<'v, 's, Vec<u8>> {
    if ikm.is_empty() {
        let mut prk = extract(strand, hash, ikm, salt).await?;
        let out = expand(strand, hash, &prk, info, out_len).await;
        prk.zeroize();
        return out;
    }
    run_hkdf(strand, hash, ikm, Some(salt), info, out_len)
}

pub(crate) async fn extract<'v, 's>(
    strand: &mut Strand<'v, 's>,
    hash: HkdfHash,
    ikm: &[u8],
    salt: &[u8],
) -> Result<'v, 's, Vec<u8>> {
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
    let mut mac = InnerHmac::new(strand, hmac_hash, effective_salt).await?;
    mac.update_raw(ikm)
        .map_err(|msg| Error::runtime(strand, msg))?;
    let prk = mac.finalize(strand).await?;
    Ok(prk.as_ref().to_vec())
}

pub(crate) async fn expand<'v, 's>(
    strand: &mut Strand<'v, 's>,
    hash: HkdfHash,
    prk: &[u8],
    info: &[u8],
    out_len: usize,
) -> Result<'v, 's, Vec<u8>> {
    run_hkdf(strand, hash, prk, None, info, out_len)
}
