use std::{ptr, sync::OnceLock};

use dolang::runtime::{Error, Result, Strand};
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_AES_ALGORITHM, BCRYPT_CHAINING_MODE, BCRYPT_KEY_HANDLE, BCRYPT_OBJECT_LENGTH,
    BCryptCloseAlgorithmProvider, BCryptEncrypt, BCryptGenerateSymmetricKey, BCryptGetProperty,
    BCryptOpenAlgorithmProvider, BCryptSetProperty,
};
use zeroize::{Zeroize, Zeroizing};

use super::{AlgInfo, KeyGuard, bcrypt_err};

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

fn import_key<'v, 's>(strand: &mut Strand<'v, 's>, key: &[u8]) -> Result<'v, 's, KeyGuard> {
    let alg = aes_ecb_provider()
        .map_err(|s| bcrypt_err(strand, s, "failed to open CNG AES-ECB provider"))?;
    let mut key_object = vec![0u8; alg.object_len];
    let mut handle: BCRYPT_KEY_HANDLE = ptr::null_mut();
    let key_len = u32::try_from(key.len())
        .map_err(|_| Error::value(strand, "AES-CTR key exceeds CNG maximum length"))?;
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
        return Err(bcrypt_err(strand, status, "failed to import AES-CTR key"));
    }
    Ok(KeyGuard { handle, key_object })
}

/// Encrypts or decrypts `input` with AES-128-CTR or AES-256-CTR using a
/// 128-bit big-endian initial counter `iv`.
///
/// Windows CNG has no native CTR chaining mode, so this encrypts the counter
/// blocks in a single hardware-accelerated ECB call and XORs the keystream.
pub(crate) async fn apply<'v, 's>(
    strand: &mut Strand<'v, 's>,
    key: &[u8],
    iv: &[u8; 16],
    input: &[u8],
) -> Result<'v, 's, Zeroizing<Vec<u8>>> {
    if input.is_empty() {
        return Ok(Zeroizing::new(Vec::new()));
    }
    let guard = import_key(strand, key)?;
    let num_blocks = input.len().div_ceil(16);
    let block_bytes = num_blocks
        .checked_mul(16)
        .ok_or_else(|| Error::value(strand, "AES-CTR input exceeds maximum length"))?;
    let block_bytes_u32 = u32::try_from(block_bytes)
        .map_err(|_| Error::value(strand, "AES-CTR input exceeds CNG maximum length"))?;

    let mut counters = vec![0u8; block_bytes];
    let mut ctr = u128::from_be_bytes(*iv);
    for chunk in counters.chunks_exact_mut(16) {
        chunk.copy_from_slice(&ctr.to_be_bytes());
        ctr = ctr.wrapping_add(1);
    }

    let mut keystream = Zeroizing::new(vec![0u8; block_bytes]);
    let mut result_len: u32 = 0;
    let status = unsafe {
        BCryptEncrypt(
            guard.handle,
            counters.as_ptr(),
            block_bytes_u32,
            ptr::null(),
            ptr::null_mut(),
            0,
            keystream.as_mut_ptr(),
            block_bytes_u32,
            &mut result_len,
            0,
        )
    };
    if status < 0 {
        return Err(bcrypt_err(strand, status, "failed to process AES-CTR data"));
    }
    if result_len as usize != block_bytes {
        return Err(Error::runtime(
            strand,
            "CNG AES-CTR encryption returned unexpected output length",
        ));
    }

    let mut out = Zeroizing::new(vec![0u8; input.len()]);
    for ((dst, &src), &ks) in out.iter_mut().zip(input.iter()).zip(keystream.iter()) {
        *dst = src ^ ks;
    }
    Ok(out)
}
