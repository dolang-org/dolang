//! macOS `CommonCrypto` digest backend (`<CommonCrypto/CommonDigest.h>` in `libSystem`).
//!
//! `cryptokit-rs` only exposes consuming `finalize(self)` without a clone API,
//! so `digest` uses `CommonCrypto` directly for O(1) state copies and zero
//! Swift-bridge or extra dependency overhead.

use std::{ffi::c_void, mem::MaybeUninit};

use crate::digest::module::{Algorithm, DigestBytes, HashAlgorithm};

#[repr(C)]
#[derive(Clone, Copy)]
struct CcMd5Ctx {
    a: u32,
    b: u32,
    c: u32,
    d: u32,
    nl: u32,
    nh: u32,
    data: [u32; 16],
    num: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CcSha1Ctx {
    h0: u32,
    h1: u32,
    h2: u32,
    h3: u32,
    h4: u32,
    nl: u32,
    nh: u32,
    data: [u32; 16],
    num: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CcSha256Ctx {
    count: [u32; 2],
    hash: [u32; 8],
    wbuf: [u32; 16],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CcSha512Ctx {
    count: [u64; 2],
    hash: [u64; 8],
    wbuf: [u64; 16],
}

unsafe extern "C" {
    fn CC_MD5_Init(c: *mut CcMd5Ctx) -> i32;
    fn CC_MD5_Update(c: *mut CcMd5Ctx, data: *const c_void, len: u32) -> i32;
    fn CC_MD5_Final(md: *mut u8, c: *mut CcMd5Ctx) -> i32;

    fn CC_SHA1_Init(c: *mut CcSha1Ctx) -> i32;
    fn CC_SHA1_Update(c: *mut CcSha1Ctx, data: *const c_void, len: u32) -> i32;
    fn CC_SHA1_Final(md: *mut u8, c: *mut CcSha1Ctx) -> i32;

    fn CC_SHA256_Init(c: *mut CcSha256Ctx) -> i32;
    fn CC_SHA256_Update(c: *mut CcSha256Ctx, data: *const c_void, len: u32) -> i32;
    fn CC_SHA256_Final(md: *mut u8, c: *mut CcSha256Ctx) -> i32;

    fn CC_SHA512_Init(c: *mut CcSha512Ctx) -> i32;
    fn CC_SHA512_Update(c: *mut CcSha512Ctx, data: *const c_void, len: u32) -> i32;
    fn CC_SHA512_Final(md: *mut u8, c: *mut CcSha512Ctx) -> i32;
}

fn check(rc: i32, context: &str) -> std::result::Result<(), String> {
    if rc == 1 {
        Ok(())
    } else {
        Err(format!("{context}: CommonCrypto returned {rc}"))
    }
}

#[derive(Clone, Copy)]
enum CommonCryptoHasher {
    Md5(CcMd5Ctx),
    Sha1(CcSha1Ctx),
    Sha256(CcSha256Ctx),
    Sha512(CcSha512Ctx),
}

impl CommonCryptoHasher {
    fn finish_in_place(&mut self) -> std::result::Result<DigestBytes, String> {
        let mut buf = [0u8; 64];
        let len = match self {
            Self::Md5(ctx) => {
                check(
                    unsafe { CC_MD5_Final(buf.as_mut_ptr(), ctx) },
                    "failed to finalize MD5 digest",
                )?;
                16
            }
            Self::Sha1(ctx) => {
                check(
                    unsafe { CC_SHA1_Final(buf.as_mut_ptr(), ctx) },
                    "failed to finalize SHA-1 digest",
                )?;
                20
            }
            Self::Sha256(ctx) => {
                check(
                    unsafe { CC_SHA256_Final(buf.as_mut_ptr(), ctx) },
                    "failed to finalize SHA-256 digest",
                )?;
                32
            }
            Self::Sha512(ctx) => {
                check(
                    unsafe { CC_SHA512_Final(buf.as_mut_ptr(), ctx) },
                    "failed to finalize SHA-512 digest",
                )?;
                64
            }
        };
        Ok(DigestBytes::new(&buf[..len]))
    }
}

impl Algorithm for CommonCryptoHasher {
    fn absorb(&mut self, bytes: &[u8]) -> std::result::Result<(), String> {
        for chunk in bytes.chunks(u32::MAX as usize) {
            let ptr = chunk.as_ptr().cast::<c_void>();
            let len = chunk.len() as u32;
            let rc = match self {
                Self::Md5(ctx) => unsafe { CC_MD5_Update(ctx, ptr, len) },
                Self::Sha1(ctx) => unsafe { CC_SHA1_Update(ctx, ptr, len) },
                Self::Sha256(ctx) => unsafe { CC_SHA256_Update(ctx, ptr, len) },
                Self::Sha512(ctx) => unsafe { CC_SHA512_Update(ctx, ptr, len) },
            };
            check(rc, "failed to update digest")?;
        }
        Ok(())
    }

    fn duplicate(&self) -> std::result::Result<Box<dyn Algorithm>, String> {
        Ok(Box::new(*self))
    }

    fn finish(&self) -> std::result::Result<DigestBytes, String> {
        let mut copy = *self;
        copy.finish_in_place()
    }

    fn finish_consuming(mut self: Box<Self>) -> std::result::Result<DigestBytes, String> {
        self.finish_in_place()
    }
}

pub(crate) fn make(alg: HashAlgorithm) -> std::result::Result<Box<dyn Algorithm>, String> {
    let hasher = match alg {
        HashAlgorithm::Md5 => {
            let mut ctx = MaybeUninit::<CcMd5Ctx>::uninit();
            check(
                unsafe { CC_MD5_Init(ctx.as_mut_ptr()) },
                "failed to initialize MD5 digest",
            )?;
            CommonCryptoHasher::Md5(unsafe { ctx.assume_init() })
        }
        HashAlgorithm::Sha1 => {
            let mut ctx = MaybeUninit::<CcSha1Ctx>::uninit();
            check(
                unsafe { CC_SHA1_Init(ctx.as_mut_ptr()) },
                "failed to initialize SHA-1 digest",
            )?;
            CommonCryptoHasher::Sha1(unsafe { ctx.assume_init() })
        }
        HashAlgorithm::Sha256 => {
            let mut ctx = MaybeUninit::<CcSha256Ctx>::uninit();
            check(
                unsafe { CC_SHA256_Init(ctx.as_mut_ptr()) },
                "failed to initialize SHA-256 digest",
            )?;
            CommonCryptoHasher::Sha256(unsafe { ctx.assume_init() })
        }
        HashAlgorithm::Sha512 => {
            let mut ctx = MaybeUninit::<CcSha512Ctx>::uninit();
            check(
                unsafe { CC_SHA512_Init(ctx.as_mut_ptr()) },
                "failed to initialize SHA-512 digest",
            )?;
            CommonCryptoHasher::Sha512(unsafe { ctx.assume_init() })
        }
    };
    Ok(Box::new(hasher))
}
