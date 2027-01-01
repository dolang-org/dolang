use std::{ptr, sync::OnceLock};

use dolang::runtime::{Result, Strand};
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_ALG_HANDLE_HMAC_FLAG, BCRYPT_HASH_HANDLE, BCRYPT_SHA1_ALGORITHM,
    BCRYPT_SHA256_ALGORITHM, BCRYPT_SHA384_ALGORITHM, BCRYPT_SHA512_ALGORITHM, BCryptCreateHash,
    BCryptDestroyHash, BCryptFinishHash, BCryptHashData,
};
use zeroize::Zeroize;

use super::{AlgInfo, bcrypt_message, open_provider};
use crate::{
    crypto::hmac::{HmacHash, MacBytes, ct_eq_mac},
    crypto_backend::offload::{BackendError, BackendResult},
};

pub(super) fn provider_for(hash: HmacHash) -> std::result::Result<&'static AlgInfo, i32> {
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
    cell.get_or_init(|| open_provider(alg_id, BCRYPT_ALG_HANDLE_HMAC_FLAG))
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
    pub(crate) fn new_sync(hash: HmacHash, key: &[u8]) -> BackendResult<Self> {
        let alg = provider_for(hash).map_err(|s| {
            BackendError::ntstatus(bcrypt_message(s, "failed to open CNG HMAC provider"), s)
        })?;
        let mut hash_object = vec![0u8; alg.object_len];
        let mut handle: BCRYPT_HASH_HANDLE = ptr::null_mut();
        let (key_ptr, key_len) = if key.is_empty() {
            (ptr::null(), 0u32)
        } else {
            let len = u32::try_from(key.len())
                .map_err(|_| BackendError::value("HMAC key exceeds CNG maximum length"))?;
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
            return Err(BackendError::ntstatus(
                bcrypt_message(status, "failed to initialize HMAC"),
                status,
            ));
        }
        Ok(Self {
            handle,
            hash_object,
            hash,
        })
    }

    pub(crate) async fn new<'v, 's>(
        strand: &mut Strand<'v, 's>,
        hash: HmacHash,
        key: &[u8],
    ) -> Result<'v, 's, Self> {
        Self::new_sync(hash, key).map_err(|e| e.into_error(strand))
    }

    pub(crate) fn update_raw(&mut self, data: &[u8]) -> BackendResult<()> {
        for chunk in data.chunks(u32::MAX as usize) {
            let status =
                unsafe { BCryptHashData(self.handle, chunk.as_ptr(), chunk.len() as u32, 0) };
            if status < 0 {
                return Err(BackendError::ntstatus(
                    bcrypt_message(status, "failed to update HMAC"),
                    status,
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn finalize_sync(self) -> BackendResult<MacBytes> {
        let mut buf = zeroize::Zeroizing::new([0u8; 64]);
        let out_len = self.hash.output_len();
        let status = unsafe { BCryptFinishHash(self.handle, buf.as_mut_ptr(), out_len as u32, 0) };
        if status < 0 {
            return Err(BackendError::ntstatus(
                bcrypt_message(status, "failed to finalize HMAC"),
                status,
            ));
        }
        Ok(MacBytes::new(&buf[..out_len]))
    }

    pub(crate) async fn finalize<'v, 's>(
        self,
        strand: &mut Strand<'v, 's>,
    ) -> Result<'v, 's, MacBytes> {
        self.finalize_sync().map_err(|e| e.into_error(strand))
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
