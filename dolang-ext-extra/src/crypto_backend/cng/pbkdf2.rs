use std::ptr;

use dolang::runtime::{Error, Result, Strand};
use windows_sys::Win32::Security::Cryptography::BCryptDeriveKeyPBKDF2;
use zeroize::Zeroizing;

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
    let pw_len = u32::try_from(password.len())
        .map_err(|_| Error::value(strand, "PBKDF2 password exceeds CNG maximum length"))?;
    let salt_len = u32::try_from(salt.len())
        .map_err(|_| Error::value(strand, "PBKDF2 salt exceeds CNG maximum length"))?;
    let out_len_u32 = u32::try_from(out_len)
        .map_err(|_| Error::value(strand, "PBKDF2 output length exceeds CNG maximum length"))?;
    let hmac_hash = match hash {
        Pbkdf2Hash::Sha1 => HmacHash::Sha1,
        Pbkdf2Hash::Sha256 => HmacHash::Sha256,
        Pbkdf2Hash::Sha384 => HmacHash::Sha384,
        Pbkdf2Hash::Sha512 => HmacHash::Sha512,
    };
    let alg = provider_for(hmac_hash)
        .map_err(|s| bcrypt_err(strand, s, "failed to open CNG PBKDF2 PRF provider"))?;
    let pw_ptr = if password.is_empty() {
        ptr::null()
    } else {
        password.as_ptr()
    };
    let salt_ptr = if salt.is_empty() {
        ptr::null()
    } else {
        salt.as_ptr()
    };
    let mut out = Zeroizing::new(vec![0u8; out_len]);
    let status = unsafe {
        BCryptDeriveKeyPBKDF2(
            alg.handle,
            pw_ptr,
            pw_len,
            salt_ptr,
            salt_len,
            u64::from(iterations),
            out.as_mut_ptr(),
            out_len_u32,
            0,
        )
    };
    if status < 0 {
        return Err(bcrypt_err(strand, status, "failed to derive PBKDF2 key"));
    }
    Ok(std::mem::take(&mut *out))
}
