use std::{ptr, sync::OnceLock};

use dolang::runtime::{Result, Strand};
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_ALG_HANDLE, BCRYPT_ALG_HANDLE_HMAC_FLAG, BCRYPT_HASH_HANDLE, BCRYPT_OBJECT_LENGTH,
    BCRYPT_SHA1_ALGORITHM, BCRYPT_SHA256_ALGORITHM, BCRYPT_SHA384_ALGORITHM,
    BCRYPT_SHA512_ALGORITHM, BCryptCreateHash, BCryptDestroyHash, BCryptFinishHash,
    BCryptGetProperty, BCryptHashData, BCryptOpenAlgorithmProvider,
};
use zeroize::Zeroize;

use super::bcrypt_err;
use crate::crypto::hmac::{HmacHash, MacBytes, ct_eq_mac};

struct AlgInfo {
    handle: BCRYPT_ALG_HANDLE,
    object_len: usize,
}

// CNG algorithm provider handles are safe to share across threads for the process lifetime.
unsafe impl Send for AlgInfo {}
unsafe impl Sync for AlgInfo {}

fn open_hmac_provider(alg_id: windows_sys::core::PCWSTR) -> std::result::Result<AlgInfo, i32> {
    let mut handle: BCRYPT_ALG_HANDLE = ptr::null_mut();
    let status = unsafe {
        BCryptOpenAlgorithmProvider(
            &mut handle,
            alg_id,
            ptr::null(),
            BCRYPT_ALG_HANDLE_HMAC_FLAG,
        )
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
}

fn provider_for(hash: HmacHash) -> std::result::Result<&'static AlgInfo, i32> {
    static SHA1: OnceLock<std::result::Result<AlgInfo, i32>> = OnceLock::new();
    static SHA256: OnceLock<std::result::Result<AlgInfo, i32>> = OnceLock::new();
    static SHA384: OnceLock<std::result::Result<AlgInfo, i32>> = OnceLock::new();
    static SHA512: OnceLock<std::result::Result<AlgInfo, i32>> = OnceLock::new();
    let (cell, alg_id) = match hash {
        HmacHash::Sha1 => (&SHA1, BCRYPT_SHA1_ALGORITHM),
        HmacHash::Sha256 => (&SHA256, BCRYPT_SHA256_ALGORITHM),
        HmacHash::Sha384 => (&SHA384, BCRYPT_SHA384_ALGORITHM),
        HmacHash::Sha512 => (&SHA512, BCRYPT_SHA512_ALGORITHM),
    };
    cell.get_or_init(|| open_hmac_provider(alg_id))
        .as_ref()
        .map_err(|&s| s)
}

pub(crate) struct InnerHmac {
    handle: BCRYPT_HASH_HANDLE,
    hash_object: Vec<u8>,
    hash: HmacHash,
}

// `BCRYPT_HASH_HANDLE` is exclusively owned by `InnerHmac` and only accessed under `&mut self`.
unsafe impl Send for InnerHmac {}

impl Drop for InnerHmac {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                BCryptDestroyHash(self.handle);
            }
            self.handle = ptr::null_mut();
        }
        self.hash_object.zeroize();
    }
}

impl InnerHmac {
    pub(crate) async fn new<'v, 's>(
        strand: &mut Strand<'v, 's>,
        hash: HmacHash,
        key: &[u8],
    ) -> Result<'v, 's, Self> {
        let alg = provider_for(hash)
            .map_err(|s| bcrypt_err(strand, s, "failed to open CNG HMAC provider"))?;
        let mut hash_object = vec![0u8; alg.object_len];
        let mut handle: BCRYPT_HASH_HANDLE = ptr::null_mut();
        let (key_ptr, key_len) = if key.is_empty() {
            (ptr::null(), 0u32)
        } else {
            let len = u32::try_from(key.len()).map_err(|_| {
                dolang::runtime::Error::value(strand, "HMAC key exceeds CNG maximum length")
            })?;
            (key.as_ptr(), len)
        };
        let status = unsafe {
            BCryptCreateHash(
                alg.handle,
                &mut handle,
                hash_object.as_mut_ptr(),
                hash_object.len() as u32,
                key_ptr,
                key_len,
                0,
            )
        };
        if status < 0 {
            hash_object.zeroize();
            return Err(bcrypt_err(strand, status, "failed to initialize HMAC"));
        }
        Ok(Self {
            handle,
            hash_object,
            hash,
        })
    }

    pub(crate) fn update_raw(&mut self, data: &[u8]) -> std::result::Result<(), String> {
        for chunk in data.chunks(u32::MAX as usize) {
            let status =
                unsafe { BCryptHashData(self.handle, chunk.as_ptr(), chunk.len() as u32, 0) };
            if status < 0 {
                return Err(format!("failed to update HMAC: NTSTATUS {status:#010x}"));
            }
        }
        Ok(())
    }

    pub(crate) async fn finalize<'v, 's>(
        self,
        strand: &mut Strand<'v, 's>,
    ) -> Result<'v, 's, MacBytes> {
        let mut buf = [0u8; 64];
        let out_len = self.hash.output_len();
        let status = unsafe { BCryptFinishHash(self.handle, buf.as_mut_ptr(), out_len as u32, 0) };
        if status < 0 {
            return Err(bcrypt_err(strand, status, "failed to finalize HMAC"));
        }
        Ok(MacBytes::new(&buf[..out_len]))
    }

    pub(crate) async fn verify<'v, 's>(
        self,
        strand: &mut Strand<'v, 's>,
        expected: &[u8],
    ) -> Result<'v, 's, bool> {
        let actual = self.finalize(strand).await?;
        Ok(ct_eq_mac(actual.as_ref(), expected))
    }
}
