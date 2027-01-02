use std::{ptr, sync::OnceLock};

use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_HASH_HANDLE, BCRYPT_MD5_ALGORITHM, BCRYPT_SHA1_ALGORITHM, BCRYPT_SHA256_ALGORITHM,
    BCRYPT_SHA512_ALGORITHM, BCryptCreateHash, BCryptDestroyHash, BCryptDuplicateHash,
    BCryptFinishHash, BCryptHashData,
};

use super::{AlgInfo, bcrypt_message, open_provider};
use crate::digest::module::{Algorithm, DigestBytes, DigestError, DigestResult, HashAlgorithm};

fn provider_for(alg: HashAlgorithm) -> std::result::Result<&'static AlgInfo, i32> {
    static MD5: OnceLock<std::result::Result<AlgInfo, i32>> = OnceLock::new();
    static SHA1: OnceLock<std::result::Result<AlgInfo, i32>> = OnceLock::new();
    static SHA256: OnceLock<std::result::Result<AlgInfo, i32>> = OnceLock::new();
    static SHA512: OnceLock<std::result::Result<AlgInfo, i32>> = OnceLock::new();
    let (cell, alg_id) = match alg {
        HashAlgorithm::Md5 => (&MD5, BCRYPT_MD5_ALGORITHM),
        HashAlgorithm::Sha1 => (&SHA1, BCRYPT_SHA1_ALGORITHM),
        HashAlgorithm::Sha256 => (&SHA256, BCRYPT_SHA256_ALGORITHM),
        HashAlgorithm::Sha512 => (&SHA512, BCRYPT_SHA512_ALGORITHM),
    };
    cell.get_or_init(|| open_provider(alg_id, 0))
        .as_ref()
        .map_err(|&s| s)
}

struct CngHasher {
    handle: BCRYPT_HASH_HANDLE,
    _hash_object: Vec<u8>,
    alg: &'static AlgInfo,
    out_len: usize,
}

// `BCRYPT_HASH_HANDLE` is exclusively owned by `CngHasher` and only accessed under `&mut self`
// or `BCryptDuplicateHash` (which does not mutate the source state).
unsafe impl Send for CngHasher {}

impl Drop for CngHasher {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                BCryptDestroyHash(self.handle);
            }
            self.handle = ptr::null_mut();
        }
    }
}

impl CngHasher {
    fn duplicate_raw(&self) -> DigestResult<Self> {
        let mut hash_object = vec![0u8; self.alg.object_len];
        let mut handle: BCRYPT_HASH_HANDLE = ptr::null_mut();
        let status = unsafe {
            BCryptDuplicateHash(
                self.handle,
                &mut handle,
                hash_object.as_mut_ptr(),
                hash_object.len() as u32,
                0,
            )
        };
        if status < 0 {
            return Err(DigestError::ntstatus(
                bcrypt_message(status, "failed to duplicate digest"),
                status,
            ));
        }
        Ok(Self {
            handle,
            _hash_object: hash_object,
            alg: self.alg,
            out_len: self.out_len,
        })
    }

    fn finish_raw(self) -> DigestResult<DigestBytes> {
        let mut buf = [0u8; 64];
        let status =
            unsafe { BCryptFinishHash(self.handle, buf.as_mut_ptr(), self.out_len as u32, 0) };
        if status < 0 {
            return Err(DigestError::ntstatus(
                bcrypt_message(status, "failed to finalize digest"),
                status,
            ));
        }
        Ok(DigestBytes::new(&buf[..self.out_len]))
    }
}

impl Algorithm for CngHasher {
    fn absorb(&mut self, bytes: &[u8]) -> DigestResult<()> {
        for chunk in bytes.chunks(u32::MAX as usize) {
            let status =
                unsafe { BCryptHashData(self.handle, chunk.as_ptr(), chunk.len() as u32, 0) };
            if status < 0 {
                return Err(DigestError::ntstatus(
                    bcrypt_message(status, "failed to update digest"),
                    status,
                ));
            }
        }
        Ok(())
    }

    fn duplicate(&self) -> DigestResult<Box<dyn Algorithm>> {
        self.duplicate_raw()
            .map(|h| Box::new(h) as Box<dyn Algorithm>)
    }

    fn finish(&self) -> DigestResult<DigestBytes> {
        self.duplicate_raw()?.finish_raw()
    }

    fn finish_consuming(self: Box<Self>) -> DigestResult<DigestBytes> {
        self.finish_raw()
    }
}

pub(crate) fn make(alg: HashAlgorithm) -> DigestResult<Box<dyn Algorithm>> {
    let info = provider_for(alg).map_err(|s| {
        DigestError::ntstatus(bcrypt_message(s, "failed to open CNG digest provider"), s)
    })?;
    let mut hash_object = vec![0u8; info.object_len];
    let mut handle: BCRYPT_HASH_HANDLE = ptr::null_mut();
    let status = unsafe {
        BCryptCreateHash(
            info.handle,
            &mut handle,
            hash_object.as_mut_ptr(),
            hash_object.len() as u32,
            ptr::null(),
            0,
            0,
        )
    };
    if status < 0 {
        return Err(DigestError::ntstatus(
            bcrypt_message(status, "failed to initialize digest"),
            status,
        ));
    }
    Ok(Box::new(CngHasher {
        handle,
        _hash_object: hash_object,
        alg: info,
        out_len: alg.output_len(),
    }))
}
