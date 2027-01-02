use std::{ffi::c_void, ptr};

use dolang::runtime::{Error, Result, Strand};
use zeroize::Zeroizing;

const K_CC_ENCRYPT: u32 = 0;
const K_CC_MODE_CTR: u32 = 4;
const K_CC_ALGORITHM_AES: u32 = 0;
const CC_NO_PADDING: u32 = 0;
const K_CC_MODE_OPTION_CTR_BE: u32 = 2;
const K_CC_SUCCESS: i32 = 0;

type CCCryptorRef = *mut c_void;

unsafe extern "C" {
    fn CCCryptorCreateWithMode(
        op: u32,
        mode: u32,
        alg: u32,
        padding: u32,
        iv: *const c_void,
        key: *const c_void,
        key_length: usize,
        tweak: *const c_void,
        tweak_length: usize,
        num_rounds: i32,
        options: u32,
        cryptor_ref: *mut CCCryptorRef,
    ) -> i32;

    fn CCCryptorUpdate(
        cryptor_ref: CCCryptorRef,
        data_in: *const c_void,
        data_in_length: usize,
        data_out: *mut c_void,
        data_out_available: usize,
        data_out_moved: *mut usize,
    ) -> i32;

    fn CCCryptorRelease(cryptor_ref: CCCryptorRef) -> i32;
}

struct CryptorGuard(CCCryptorRef);

impl Drop for CryptorGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                CCCryptorRelease(self.0);
            }
            self.0 = ptr::null_mut();
        }
    }
}

/// Encrypts or decrypts `input` with AES-128-CTR or AES-256-CTR using a
/// 128-bit big-endian initial counter `iv`.
pub(crate) async fn apply<'v, 's>(
    strand: &mut Strand<'v, 's>,
    key: &[u8],
    iv: &[u8; 16],
    input: &[u8],
) -> Result<'v, 's, Zeroizing<Vec<u8>>> {
    if input.is_empty() {
        return Ok(Zeroizing::new(Vec::new()));
    }
    let mut cryptor: CCCryptorRef = ptr::null_mut();
    let status = unsafe {
        CCCryptorCreateWithMode(
            K_CC_ENCRYPT,
            K_CC_MODE_CTR,
            K_CC_ALGORITHM_AES,
            CC_NO_PADDING,
            iv.as_ptr().cast(),
            key.as_ptr().cast(),
            key.len(),
            ptr::null(),
            0,
            0,
            K_CC_MODE_OPTION_CTR_BE,
            &mut cryptor,
        )
    };
    if status != K_CC_SUCCESS {
        return Err(Error::runtime(
            strand,
            format!("failed to initialize AES-CTR: CommonCrypto status {status}"),
        ));
    }
    let guard = CryptorGuard(cryptor);

    let mut out = Zeroizing::new(vec![0u8; input.len()]);
    let mut moved: usize = 0;
    let status = unsafe {
        CCCryptorUpdate(
            guard.0,
            input.as_ptr().cast(),
            input.len(),
            out.as_mut_ptr().cast(),
            out.len(),
            &mut moved,
        )
    };
    if status != K_CC_SUCCESS {
        return Err(Error::runtime(
            strand,
            format!("failed to process AES-CTR data: CommonCrypto status {status}"),
        ));
    }
    if moved != input.len() {
        return Err(Error::runtime(
            strand,
            "CommonCrypto AES-CTR returned unexpected output length",
        ));
    }
    Ok(out)
}
