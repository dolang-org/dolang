// Windows CNG (`BCrypt*` / `NCrypt*`) backend.
//
// CNG exposes no Ed25519/EdDSA algorithm, so `ed25519` delegates to
// `ed25519-dalek` and `getrandom` while `digest`, `hmac`, and `hkdf` delegate
// to CNG (`BCrypt*`).

use std::ptr;

use windows_sys::{
    Win32::Security::Cryptography::{
        BCRYPT_ALG_HANDLE, BCRYPT_OBJECT_LENGTH, BCryptCloseAlgorithmProvider, BCryptGetProperty,
        BCryptOpenAlgorithmProvider,
    },
    core::PCWSTR,
};

#[cfg(feature = "crypto")]
pub(crate) mod aes_gcm;
#[cfg(feature = "digest")]
pub(crate) mod digest;
#[cfg(feature = "crypto")]
pub(crate) mod ed25519;
#[cfg(feature = "crypto")]
pub(crate) mod hkdf;
#[cfg(feature = "crypto")]
pub(crate) mod hmac;
#[cfg(feature = "crypto")]
pub(crate) mod p256;

#[cfg(feature = "crypto")]
pub(super) struct SecretGuard(
    pub(super) windows_sys::Win32::Security::Cryptography::BCRYPT_SECRET_HANDLE,
);

#[cfg(feature = "crypto")]
impl Drop for SecretGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                windows_sys::Win32::Security::Cryptography::BCryptDestroySecret(self.0);
            }
            self.0 = ptr::null_mut();
        }
    }
}

#[cfg(feature = "crypto")]
pub(super) struct KeyGuard {
    pub(super) handle: windows_sys::Win32::Security::Cryptography::BCRYPT_KEY_HANDLE,
    pub(super) key_object: Vec<u8>,
}

#[cfg(feature = "crypto")]
impl Drop for KeyGuard {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        if !self.handle.is_null() {
            unsafe {
                windows_sys::Win32::Security::Cryptography::BCryptDestroyKey(self.handle);
            }
            self.handle = ptr::null_mut();
        }
        self.key_object.zeroize();
    }
}

pub(super) struct AlgInfo {
    pub(super) handle: BCRYPT_ALG_HANDLE,
    pub(super) object_len: usize,
}

// CNG algorithm provider handles are safe to share across threads for the process lifetime.
unsafe impl Send for AlgInfo {}
unsafe impl Sync for AlgInfo {}

pub(super) fn open_provider(alg_id: PCWSTR, flags: u32) -> std::result::Result<AlgInfo, i32> {
    let mut handle: BCRYPT_ALG_HANDLE = ptr::null_mut();
    let status = unsafe { BCryptOpenAlgorithmProvider(&mut handle, alg_id, ptr::null(), flags) };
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
        unsafe {
            BCryptCloseAlgorithmProvider(handle, 0);
        }
        return Err(status);
    }
    Ok(AlgInfo {
        handle,
        object_len: obj_len as usize,
    })
}

pub(super) fn format_bcrypt_err(status: i32, context: &str) -> String {
    format!("{context}: NTSTATUS {status:#010x}")
}

#[cfg(feature = "crypto")]
pub(crate) fn random_bytes<'v, 's>(
    strand: &mut dolang::runtime::Strand<'v, 's>,
    out: &mut [u8],
) -> dolang::runtime::Result<'v, 's, ()> {
    getrandom::fill(out).map_err(|e| {
        dolang::runtime::Error::runtime(strand, format!("failed to generate random bytes: {e}"))
    })
}

#[cfg(feature = "crypto")]
pub(super) fn bcrypt_err<'v, 's>(
    strand: &mut dolang::runtime::Strand<'v, 's>,
    status: i32,
    context: &str,
) -> dolang::runtime::Error<'v, 's> {
    dolang::runtime::Error::runtime(strand, format_bcrypt_err(status, context))
}
