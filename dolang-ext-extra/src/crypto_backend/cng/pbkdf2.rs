use std::ptr;

use dolang::runtime::{Result, Strand};
use windows_sys::Win32::Security::Cryptography::BCryptDeriveKeyPBKDF2;
use zeroize::Zeroize;

use super::{bcrypt_err, hmac::provider_for};
use crate::crypto::{hmac::HmacHash, pbkdf2::Pbkdf2Hash};

pub(crate) async fn derive<'v, 's>(
    strand: &mut Strand<'v, 's>,
    hash: Pbkdf2Hash,
    password: &[u8],
    salt: &[u8],
    iterations: u32,
    out_len: usize,
) -> Result<'v, 's, Vec<u8>> {
    let hmac_hash = match hash {
        Pbkdf2Hash::Sha256 => HmacHash::Sha256,
        Pbkdf2Hash::Sha384 => HmacHash::Sha384,
        Pbkdf2Hash::Sha512 => HmacHash::Sha512,
    };
    let alg = provider_for(hmac_hash)
        .map_err(|s| bcrypt_err(strand, s, "failed to open CNG PBKDF2 PRF provider"))?;
    let (pw_ptr, pw_len) = if password.is_empty() {
        (ptr::null(), 0u32)
    } else {
        (password.as_ptr(), password.len() as u32)
    };
    let (salt_ptr, salt_len) = if salt.is_empty() {
        (ptr::null(), 0u32)
    } else {
        (salt.as_ptr(), salt.len() as u32)
    };
    let mut out = vec![0u8; out_len];
    let status = unsafe {
        BCryptDeriveKeyPBKDF2(
            alg.handle,
            pw_ptr,
            pw_len,
            salt_ptr,
            salt_len,
            u64::from(iterations),
            out.as_mut_ptr(),
            out.len() as u32,
            0,
        )
    };
    if status < 0 {
        out.zeroize();
        return Err(bcrypt_err(strand, status, "failed to derive PBKDF2 key"));
    }
    Ok(out)
}
