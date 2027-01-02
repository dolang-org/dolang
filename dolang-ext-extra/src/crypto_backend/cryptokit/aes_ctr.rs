use std::{ffi::c_void, ptr};

use dolang::runtime::{Result, Strand};
use zeroize::Zeroizing;

use crate::crypto_backend::offload::{BackendError, BackendResult, offload, should_offload_bytes};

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

fn apply_chunk(key: &[u8], iv: &[u8; 16], input: &[u8], out: &mut [u8]) -> BackendResult<()> {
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
        return Err(BackendError::runtime(format!(
            "failed to initialize AES-CTR: CommonCrypto status {status}"
        )));
    }
    let guard = CryptorGuard(cryptor);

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
        return Err(BackendError::runtime(format!(
            "failed to process AES-CTR data: CommonCrypto status {status}"
        )));
    }
    if moved != input.len() {
        return Err(BackendError::runtime(
            "CommonCrypto AES-CTR returned unexpected output length",
        ));
    }
    Ok(())
}

fn apply_sync(key: &[u8], iv: &[u8; 16], input: &[u8]) -> BackendResult<Zeroizing<Vec<u8>>> {
    if input.is_empty() {
        return Ok(Zeroizing::new(Vec::new()));
    }
    let mut out = Zeroizing::new(vec![0u8; input.len()]);
    let mut ctr = u128::from_be_bytes(*iv);
    let mut offset = 0;

    // CommonCrypto's `kCCModeCTR` only increments the low 64 bits of the IV
    // without carrying into the upper 64 bits. Split at any 64-bit wrap
    // boundary so counter semantics match full 128-bit big-endian CTR across
    // all backends.
    while offset < input.len() {
        let cur_iv = ctr.to_be_bytes();
        let low64 = u64::from_be_bytes(cur_iv[8..16].try_into().expect("8-byte slice"));
        let blocks_before_wrap = u128::from(u64::MAX - low64) + 1;
        let remaining = input.len() - offset;
        let chunk_len = blocks_before_wrap.saturating_mul(16).min(remaining as u128) as usize;
        apply_chunk(
            key,
            &cur_iv,
            &input[offset..offset + chunk_len],
            &mut out[offset..offset + chunk_len],
        )?;
        offset += chunk_len;
        ctr = ctr.wrapping_add(chunk_len.div_ceil(16) as u128);
    }
    Ok(out)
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
    if should_offload_bytes(input.len()) {
        let key = Zeroizing::new(key.to_vec());
        let iv = *iv;
        let input = Zeroizing::new(input.to_vec());
        return offload(move || apply_sync(&key, &iv, &input))
            .await
            .map_err(|e| e.into_error(strand));
    }
    apply_sync(key, iv, input).map_err(|e| e.into_error(strand))
}
