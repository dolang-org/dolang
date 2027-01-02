use std::{ptr, sync::OnceLock};

use dolang::runtime::{Result, Strand};
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_AES_ALGORITHM, BCRYPT_CHAINING_MODE, BCRYPT_KEY_HANDLE, BCRYPT_OBJECT_LENGTH,
    BCryptCloseAlgorithmProvider, BCryptEncrypt, BCryptGenerateSymmetricKey, BCryptGetProperty,
    BCryptOpenAlgorithmProvider, BCryptSetProperty,
};
use zeroize::{Zeroize, Zeroizing};

use super::{AlgInfo, KeyGuard, bcrypt_message};
use crate::crypto_backend::offload::{BackendError, BackendResult, offload, should_offload_bytes};

/// Process counter blocks in 64 KiB (4096-block) chunks so scratch memory stays
/// bounded regardless of input size and inputs over 4 GiB work cleanly.
const CHUNK_BYTES: usize = 64 * 1024;

// "ChainingModeECB\0" as UTF-16LE.
const CHAIN_MODE_ECB: &[u16] = &[
    b'C' as u16,
    b'h' as u16,
    b'a' as u16,
    b'i' as u16,
    b'n' as u16,
    b'i' as u16,
    b'n' as u16,
    b'g' as u16,
    b'M' as u16,
    b'o' as u16,
    b'd' as u16,
    b'e' as u16,
    b'E' as u16,
    b'C' as u16,
    b'B' as u16,
    0,
];

fn aes_ecb_provider() -> std::result::Result<&'static AlgInfo, i32> {
    static PROVIDER: OnceLock<std::result::Result<AlgInfo, i32>> = OnceLock::new();
    PROVIDER
        .get_or_init(|| {
            let mut handle = ptr::null_mut();
            let status = unsafe {
                BCryptOpenAlgorithmProvider(&mut handle, BCRYPT_AES_ALGORITHM, ptr::null(), 0)
            };
            if status < 0 {
                return Err(status);
            }
            let status = unsafe {
                BCryptSetProperty(
                    handle,
                    BCRYPT_CHAINING_MODE,
                    CHAIN_MODE_ECB.as_ptr().cast::<u8>(),
                    std::mem::size_of_val(CHAIN_MODE_ECB) as u32,
                    0,
                )
            };
            if status < 0 {
                unsafe {
                    BCryptCloseAlgorithmProvider(handle, 0);
                }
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
        })
        .as_ref()
        .map_err(|&s| s)
}

fn import_key_sync(key: &[u8]) -> BackendResult<KeyGuard> {
    let alg = aes_ecb_provider().map_err(|s| {
        BackendError::ntstatus(bcrypt_message(s, "failed to open CNG AES-ECB provider"), s)
    })?;
    let mut key_object = vec![0u8; alg.object_len];
    let mut handle: BCRYPT_KEY_HANDLE = ptr::null_mut();
    let key_len = u32::try_from(key.len())
        .map_err(|_| BackendError::value("AES-CTR key exceeds CNG maximum length"))?;
    let status = unsafe {
        BCryptGenerateSymmetricKey(
            alg.handle,
            &mut handle,
            key_object.as_mut_ptr(),
            key_object.len() as u32,
            key.as_ptr(),
            key_len,
            0,
        )
    };
    if status < 0 {
        key_object.zeroize();
        return Err(BackendError::ntstatus(
            bcrypt_message(status, "failed to import AES-CTR key"),
            status,
        ));
    }
    Ok(KeyGuard { handle, key_object })
}

fn apply_sync(key: &[u8], iv: &[u8; 16], input: &[u8]) -> BackendResult<Zeroizing<Vec<u8>>> {
    if input.is_empty() {
        return Ok(Zeroizing::new(Vec::new()));
    }
    let guard = import_key_sync(key)?;
    let scratch_len = input.len().div_ceil(16).saturating_mul(16).min(CHUNK_BYTES);
    let mut counters = vec![0u8; scratch_len];
    let mut keystream = Zeroizing::new(vec![0u8; scratch_len]);
    let mut out = Zeroizing::new(vec![0u8; input.len()]);
    let mut ctr = u128::from_be_bytes(*iv);

    for (in_chunk, out_chunk) in input.chunks(CHUNK_BYTES).zip(out.chunks_mut(CHUNK_BYTES)) {
        let block_bytes = in_chunk.len().div_ceil(16) * 16;
        for block in counters[..block_bytes].as_chunks_mut::<16>().0 {
            *block = ctr.to_be_bytes();
            ctr = ctr.wrapping_add(1);
        }

        let mut result_len: u32 = 0;
        let status = unsafe {
            BCryptEncrypt(
                guard.handle,
                counters.as_ptr(),
                block_bytes as u32,
                ptr::null(),
                ptr::null_mut(),
                0,
                keystream.as_mut_ptr(),
                block_bytes as u32,
                &mut result_len,
                0,
            )
        };
        if status < 0 {
            return Err(BackendError::ntstatus(
                bcrypt_message(status, "failed to process AES-CTR data"),
                status,
            ));
        }
        if result_len as usize != block_bytes {
            return Err(BackendError::runtime(
                "CNG AES-CTR encryption returned unexpected output length",
            ));
        }

        for ((dst, &src), &ks) in out_chunk
            .iter_mut()
            .zip(in_chunk.iter())
            .zip(keystream[..in_chunk.len()].iter())
        {
            *dst = src ^ ks;
        }
    }
    Ok(out)
}

/// Encrypts or decrypts `input` with AES-128-CTR or AES-256-CTR using a
/// 128-bit big-endian initial counter `iv`.
///
/// Windows CNG has no native CTR chaining mode, so this encrypts counter
/// blocks in hardware-accelerated ECB chunks and XORs the keystream.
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
