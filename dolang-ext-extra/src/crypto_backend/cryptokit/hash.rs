use std::ffi::c_void;

use dolang::runtime::{Error, Result, Strand};

use crate::crypto::rsa::HashAlgorithm;

unsafe extern "C" {
    fn CC_SHA256(data: *const c_void, len: u32, md: *mut u8) -> *mut u8;
    fn CC_SHA384(data: *const c_void, len: u32, md: *mut u8) -> *mut u8;
    fn CC_SHA512(data: *const c_void, len: u32, md: *mut u8) -> *mut u8;
}

pub(crate) async fn hash<'v, 's>(
    strand: &mut Strand<'v, 's>,
    alg: HashAlgorithm,
    data: &[u8],
) -> Result<'v, 's, Vec<u8>> {
    let len = u32::try_from(data.len())
        .map_err(|_| Error::value(strand, "input exceeds maximum digest length"))?;
    let mut out = match alg {
        HashAlgorithm::Sha256 => vec![0u8; 32],
        HashAlgorithm::Sha384 => vec![0u8; 48],
        HashAlgorithm::Sha512 => vec![0u8; 64],
    };
    let ptr = data.as_ptr().cast::<c_void>();
    // SAFETY: `ptr` is valid for `len` bytes and `out` has the exact digest length.
    unsafe {
        match alg {
            HashAlgorithm::Sha256 => {
                CC_SHA256(ptr, len, out.as_mut_ptr());
            }
            HashAlgorithm::Sha384 => {
                CC_SHA384(ptr, len, out.as_mut_ptr());
            }
            HashAlgorithm::Sha512 => {
                CC_SHA512(ptr, len, out.as_mut_ptr());
            }
        }
    }
    Ok(out)
}
