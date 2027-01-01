use std::ffi::c_char;

use dolang::runtime::{Error, Result, Strand};
use zeroize::Zeroize;

use crate::crypto::pbkdf2::Pbkdf2Hash;

const K_CC_PBKDF2: u32 = 2;
const K_CC_PRF_HMAC_SHA1: u32 = 1;
const K_CC_PRF_HMAC_SHA256: u32 = 3;
const K_CC_PRF_HMAC_SHA384: u32 = 4;
const K_CC_PRF_HMAC_SHA512: u32 = 5;
const K_CC_SUCCESS: i32 = 0;

unsafe extern "C" {
    fn CCKeyDerivationPBKDF(
        algorithm: u32,
        password: *const c_char,
        password_len: usize,
        salt: *const u8,
        salt_len: usize,
        prf: u32,
        rounds: u32,
        derived_key: *mut u8,
        derived_key_len: usize,
    ) -> i32;
}

pub(crate) async fn derive<'v, 's>(
    strand: &mut Strand<'v, 's>,
    hash: Pbkdf2Hash,
    password: &[u8],
    salt: &[u8],
    iterations: u32,
    out_len: usize,
) -> Result<'v, 's, Vec<u8>> {
    let prf = match hash {
        Pbkdf2Hash::Sha1 => K_CC_PRF_HMAC_SHA1,
        Pbkdf2Hash::Sha256 => K_CC_PRF_HMAC_SHA256,
        Pbkdf2Hash::Sha384 => K_CC_PRF_HMAC_SHA384,
        Pbkdf2Hash::Sha512 => K_CC_PRF_HMAC_SHA512,
    };
    let mut out = vec![0u8; out_len];
    // Rust slices always have non-null aligned pointers even when empty, which
    // avoids `kCCParamError` on CommonCrypto versions that reject NULL pointers.
    let status = unsafe {
        CCKeyDerivationPBKDF(
            K_CC_PBKDF2,
            password.as_ptr().cast(),
            password.len(),
            salt.as_ptr(),
            salt.len(),
            prf,
            iterations,
            out.as_mut_ptr(),
            out.len(),
        )
    };
    if status != K_CC_SUCCESS {
        out.zeroize();
        return Err(Error::runtime(
            strand,
            format!("failed to derive PBKDF2 key: CommonCrypto status {status}"),
        ));
    }
    Ok(out)
}
