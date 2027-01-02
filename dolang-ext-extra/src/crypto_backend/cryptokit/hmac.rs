use std::{ffi::c_void, ptr};

use dolang::runtime::{Result, Strand};
use zeroize::{Zeroize, Zeroizing};

use crate::{
    crypto::hmac::{HmacHash, MacBytes, ct_eq_mac},
    crypto_backend::offload::BackendResult,
};

/// `<CommonCrypto/CommonHMAC.h>` algorithm constants.
const K_CC_HMAC_ALG_SHA1: u32 = 0;
const K_CC_HMAC_ALG_SHA256: u32 = 2;
const K_CC_HMAC_ALG_SHA384: u32 = 3;
const K_CC_HMAC_ALG_SHA512: u32 = 4;

/// `CC_HMAC_CONTEXT_SIZE` from `<CommonCrypto/CommonHMAC.h>`.
const CC_HMAC_CONTEXT_SIZE: usize = 96;

#[repr(C)]
struct CcHmacContext {
    ctx: [u32; CC_HMAC_CONTEXT_SIZE],
}

unsafe extern "C" {
    fn CCHmacInit(ctx: *mut CcHmacContext, algorithm: u32, key: *const c_void, key_length: usize);
    fn CCHmacUpdate(ctx: *mut CcHmacContext, data: *const c_void, data_length: usize);
    fn CCHmacFinal(ctx: *mut CcHmacContext, mac_out: *mut c_void);
}

fn cc_alg(hash: HmacHash) -> u32 {
    match hash {
        HmacHash::Sha1 => K_CC_HMAC_ALG_SHA1,
        HmacHash::Sha256 => K_CC_HMAC_ALG_SHA256,
        HmacHash::Sha384 => K_CC_HMAC_ALG_SHA384,
        HmacHash::Sha512 => K_CC_HMAC_ALG_SHA512,
    }
}

pub(crate) struct InnerHmac {
    ctx: Box<CcHmacContext>,
    hash: HmacHash,
}

impl Drop for InnerHmac {
    fn drop(&mut self) {
        self.ctx.ctx.zeroize();
    }
}

impl InnerHmac {
    pub(crate) async fn new<'v, 's>(
        _strand: &mut Strand<'v, 's>,
        hash: HmacHash,
        key: &[u8],
    ) -> Result<'v, 's, Self> {
        let mut ctx = Box::new(CcHmacContext {
            ctx: [0u32; CC_HMAC_CONTEXT_SIZE],
        });
        let key_ptr = if key.is_empty() {
            ptr::null()
        } else {
            key.as_ptr().cast::<c_void>()
        };
        unsafe {
            CCHmacInit(ctx.as_mut(), cc_alg(hash), key_ptr, key.len());
        }
        Ok(Self { ctx, hash })
    }

    pub(crate) fn update_raw(&mut self, data: &[u8]) -> BackendResult<()> {
        if !data.is_empty() {
            unsafe {
                CCHmacUpdate(
                    self.ctx.as_mut(),
                    data.as_ptr().cast::<c_void>(),
                    data.len(),
                );
            }
        }
        Ok(())
    }

    pub(crate) async fn finalize<'v, 's>(
        mut self,
        _strand: &mut Strand<'v, 's>,
    ) -> Result<'v, 's, MacBytes> {
        let mut buf = Zeroizing::new([0u8; 64]);
        let out_len = self.hash.output_len();
        unsafe {
            CCHmacFinal(self.ctx.as_mut(), buf.as_mut_ptr().cast::<c_void>());
        }
        Ok(MacBytes::new(&buf[..out_len]))
    }

    pub(crate) async fn verify<'v, 's>(
        self,
        strand: &mut Strand<'v, 's>,
        expected: &[u8],
    ) -> Result<'v, 's, bool> {
        let actual = self.finalize(strand).await?;
        Ok(ct_eq_mac(actual.as_ref(), expected))
    }
}
