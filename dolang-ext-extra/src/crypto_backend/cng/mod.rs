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
pub(crate) mod aes_cbc;
#[cfg(feature = "crypto")]
pub(crate) mod aes_ctr;
#[cfg(feature = "crypto")]
pub(crate) mod aes_gcm;
#[cfg(feature = "digest")]
pub(crate) mod digest;
#[cfg(feature = "crypto")]
pub(crate) mod ed25519;
#[cfg(feature = "crypto")]
pub(crate) mod hash;
#[cfg(feature = "crypto")]
pub(crate) mod hkdf;
#[cfg(feature = "crypto")]
pub(crate) mod hmac;
#[cfg(feature = "crypto")]
pub(crate) mod p256;
#[cfg(feature = "crypto")]
pub(crate) mod pbkdf2;
#[cfg(feature = "crypto")]
pub(crate) mod rsa;
#[cfg(feature = "crypto")]
pub(crate) mod x25519;

#[cfg(feature = "crypto")]
pub(super) struct AsymAlg(pub(super) BCRYPT_ALG_HANDLE);

#[cfg(feature = "crypto")]
unsafe impl Send for AsymAlg {}
#[cfg(feature = "crypto")]
unsafe impl Sync for AsymAlg {}

#[cfg(feature = "crypto")]
pub(super) fn open_asym_provider(alg_id: PCWSTR) -> std::result::Result<AsymAlg, i32> {
    let mut handle: BCRYPT_ALG_HANDLE = ptr::null_mut();
    let status = unsafe { BCryptOpenAlgorithmProvider(&mut handle, alg_id, ptr::null(), 0) };
    if status < 0 {
        return Err(status);
    }
    Ok(AsymAlg(handle))
}

#[cfg(feature = "crypto")]
pub(super) struct AsymKeyGuard(
    pub(super) windows_sys::Win32::Security::Cryptography::BCRYPT_KEY_HANDLE,
);

// SAFETY: A `BCRYPT_KEY_HANDLE` has no thread affinity and may be moved across
// threads when exclusively owned. `AsymKeyGuard` is deliberately `!Sync`;
// exclusive access is enforced by `KeySlot<T>`.
#[cfg(feature = "crypto")]
unsafe impl Send for AsymKeyGuard {}

#[cfg(feature = "crypto")]
impl Drop for AsymKeyGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                windows_sys::Win32::Security::Cryptography::BCryptDestroyKey(self.0);
            }
            self.0 = ptr::null_mut();
        }
    }
}

#[cfg(feature = "crypto")]
struct HashGuard {
    handle: windows_sys::Win32::Security::Cryptography::BCRYPT_HASH_HANDLE,
    _object: Vec<u8>,
}

#[cfg(feature = "crypto")]
impl Drop for HashGuard {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                windows_sys::Win32::Security::Cryptography::BCryptDestroyHash(self.handle);
            }
            self.handle = ptr::null_mut();
        }
        zeroize::Zeroize::zeroize(&mut self._object);
    }
}

#[cfg(feature = "crypto")]
pub(super) fn hash_bytes_sync(
    alg: &AlgInfo,
    data: &[u8],
    out: &mut [u8],
) -> crate::crypto_backend::offload::BackendResult<()> {
    use crate::crypto_backend::offload::BackendError;
    use windows_sys::Win32::Security::Cryptography::{
        BCRYPT_HASH_HANDLE, BCryptCreateHash, BCryptFinishHash, BCryptHashData,
    };
    let mut object = vec![0u8; alg.object_len];
    let mut handle: BCRYPT_HASH_HANDLE = ptr::null_mut();
    let status = unsafe {
        BCryptCreateHash(
            alg.handle,
            &mut handle,
            object.as_mut_ptr(),
            object.len() as u32,
            ptr::null(),
            0,
            0,
        )
    };
    if status < 0 {
        return Err(BackendError::ntstatus(
            bcrypt_message(status, "failed to create hash"),
            status,
        ));
    }
    let guard = HashGuard {
        handle,
        _object: object,
    };
    for chunk in data.chunks(u32::MAX as usize) {
        let status = unsafe { BCryptHashData(guard.handle, chunk.as_ptr(), chunk.len() as u32, 0) };
        if status < 0 {
            return Err(BackendError::ntstatus(
                bcrypt_message(status, "failed to hash message"),
                status,
            ));
        }
    }
    let status = unsafe { BCryptFinishHash(guard.handle, out.as_mut_ptr(), out.len() as u32, 0) };
    if status < 0 {
        return Err(BackendError::ntstatus(
            bcrypt_message(status, "failed to finish hash"),
            status,
        ));
    }
    Ok(())
}

#[cfg(feature = "crypto")]
pub(super) fn hash_message<'v, 's>(
    strand: &mut dolang::runtime::Strand<'v, 's>,
    alg: &AlgInfo,
    message: &dolang::runtime::Value<'v>,
    out: &mut [u8],
) -> dolang::runtime::Result<'v, 's, ()> {
    use dolang::runtime::{Error, value::View};
    use windows_sys::Win32::Security::Cryptography::{
        BCRYPT_HASH_HANDLE, BCryptCreateHash, BCryptFinishHash, BCryptHashData,
    };
    let mut object = vec![0u8; alg.object_len];
    let mut handle: BCRYPT_HASH_HANDLE = ptr::null_mut();
    let status = unsafe {
        BCryptCreateHash(
            alg.handle,
            &mut handle,
            object.as_mut_ptr(),
            object.len() as u32,
            ptr::null(),
            0,
            0,
        )
    };
    if status < 0 {
        return Err(bcrypt_err(strand, status, "failed to create hash"));
    }
    let guard = HashGuard {
        handle,
        _object: object,
    };
    let hash_bytes = |data: &[u8]| -> std::result::Result<(), i32> {
        for chunk in data.chunks(u32::MAX as usize) {
            let status =
                unsafe { BCryptHashData(guard.handle, chunk.as_ptr(), chunk.len() as u32, 0) };
            if status < 0 {
                return Err(status);
            }
        }
        Ok(())
    };
    let res = match message.view(strand.vm()) {
        View::Str(s) => strand.access(|x| hash_bytes(s.as_str(x).as_bytes())),
        View::Bin(b) => strand.access(|x| hash_bytes(b.as_slice(x))),
        _ => return Err(Error::type_error(strand, "expected Str or Bin")),
    };
    if let Err(status) = res {
        return Err(bcrypt_err(strand, status, "failed to hash message"));
    }
    let status = unsafe { BCryptFinishHash(guard.handle, out.as_mut_ptr(), out.len() as u32, 0) };
    if status < 0 {
        return Err(bcrypt_err(strand, status, "failed to finish hash"));
    }
    Ok(())
}

#[cfg(feature = "crypto")]
pub(super) fn sha256_provider() -> std::result::Result<&'static AlgInfo, i32> {
    use std::sync::OnceLock;
    use windows_sys::Win32::Security::Cryptography::BCRYPT_SHA256_ALGORITHM;
    static PROVIDER: OnceLock<std::result::Result<AlgInfo, i32>> = OnceLock::new();
    PROVIDER
        .get_or_init(|| open_provider(BCRYPT_SHA256_ALGORITHM, 0))
        .as_ref()
        .map_err(|&s| s)
}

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

/// Formats a CNG error message for `sys.Error`.
///
/// `SysErrorAnnex::message` already appends `({name})` when the `NTSTATUS`
/// code is known, so only unnamed codes include the raw hex value here.
pub(super) fn bcrypt_message(status: i32, context: &str) -> String {
    if dolang_vfs::error::SystemCode::NtStatus(status as u32)
        .name()
        .is_some()
    {
        context.to_owned()
    } else {
        format!("{context}: NTSTATUS {status:#010x}")
    }
}

#[cfg(feature = "crypto")]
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
    use dolang_ext_shell::ErrorExt as _;
    use dolang_vfs::error::{Error as VfsError, SystemCode};
    VfsError::from_system_code_with_message(
        SystemCode::NtStatus(status as u32),
        bcrypt_message(status, context),
    )
    .into_sys(strand)
}

#[cfg(feature = "crypto")]
pub(super) fn bcrypt_data_err<'v, 's>(
    strand: &mut dolang::runtime::Strand<'v, 's>,
    status: i32,
    context: &str,
) -> dolang::runtime::Error<'v, 's> {
    use dolang_ext_shell::ErrorExt as _;
    use dolang_vfs::error::{Error as VfsError, ErrorKind, SystemCode};
    VfsError::new(ErrorKind::InvalidData, bcrypt_message(status, context))
        .with_system_code(SystemCode::NtStatus(status as u32))
        .into_sys(strand)
}
