use dolang::runtime::{AllocExt, Error, Result, Slot, Strand, value::View};
use zeroize::Zeroize;

use crate::{
    crypto::module::{as_bytes_vec, as_secret_bytes},
    crypto_backend::pbkdf2 as backend,
};

/// Maximum output length in bytes.
///
/// Matches `u32::MAX / 8` so `len * 8` fits in WebCrypto's `u32` bit count and
/// `len` fits in OpenSSL's `c_int`.
const MAX_OUTPUT_LEN: usize = u32::MAX as usize / 8;

/// Maximum input (`password`, `salt`) length in bytes.
///
/// Matches `i32::MAX` so OpenSSL's `PKCS5_PBKDF2_HMAC` `c_int` casts never panic.
const MAX_INPUT_LEN: usize = i32::MAX as usize;

/// Maximum iteration count.
///
/// Matches `i32::MAX` so OpenSSL's `PKCS5_PBKDF2_HMAC` `c_int` cast never panics.
const MAX_ITERATIONS: i128 = i32::MAX as i128;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Pbkdf2Hash {
    Sha1,
    Sha256,
    Sha384,
    Sha512,
}

impl Pbkdf2Hash {
    pub(crate) const fn output_len(self) -> usize {
        match self {
            Self::Sha1 => 20,
            Self::Sha256 => 32,
            Self::Sha384 => 48,
            Self::Sha512 => 64,
        }
    }
}

fn validate_input_len<'v, 's>(
    strand: &mut Strand<'v, 's>,
    name: &str,
    bytes: &[u8],
) -> Result<'v, 's, ()> {
    if bytes.len() > MAX_INPUT_LEN {
        return Err(Error::value(
            strand,
            format!("{name} exceeds maximum length ({MAX_INPUT_LEN} bytes)"),
        ));
    }
    Ok(())
}

fn validate_iterations<'v, 's>(
    strand: &mut Strand<'v, 's>,
    slot: &Slot<'v, '_>,
) -> Result<'v, 's, u32> {
    let n = match slot.view(strand.vm()) {
        View::Int(n) => n,
        _ => return Err(Error::type_error(strand, "iterations: expected Int")),
    };
    if !(1..=MAX_ITERATIONS).contains(&n) {
        return Err(Error::value(
            strand,
            format!("iterations must be between 1 and {MAX_ITERATIONS}"),
        ));
    }
    Ok(n as u32)
}

fn validate_len<'v, 's>(
    strand: &mut Strand<'v, 's>,
    hash: Pbkdf2Hash,
    len: Option<&Slot<'v, '_>>,
) -> Result<'v, 's, usize> {
    let Some(len) = len else {
        return Ok(hash.output_len());
    };
    let n = match len.view(strand.vm()) {
        View::Int(n) => n,
        _ => return Err(Error::type_error(strand, "len: expected Int")),
    };
    let Ok(n) = usize::try_from(n) else {
        return Err(Error::value(
            strand,
            format!("len must be between 1 and {MAX_OUTPUT_LEN}"),
        ));
    };
    if n == 0 || n > MAX_OUTPUT_LEN {
        return Err(Error::value(
            strand,
            format!("len must be between 1 and {MAX_OUTPUT_LEN}"),
        ));
    }
    Ok(n)
}

pub(crate) async fn one_shot_pbkdf2<'v, 's>(
    strand: &mut Strand<'v, 's>,
    hash: Pbkdf2Hash,
    password: Slot<'v, '_>,
    salt: Slot<'v, '_>,
    iterations: Slot<'v, '_>,
    len: Option<Slot<'v, '_>>,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let password_bytes = as_secret_bytes(strand, &password)?;
    let salt_bytes = as_bytes_vec(strand, &salt)?;
    validate_input_len(strand, "password", &password_bytes)?;
    validate_input_len(strand, "salt", &salt_bytes)?;
    let iters = validate_iterations(strand, &iterations)?;
    let out_len = validate_len(strand, hash, len.as_ref())?;
    let mut okm =
        backend::derive(strand, hash, &password_bytes, &salt_bytes, iters, out_len).await?;
    strand.store(out, okm.as_slice());
    okm.zeroize();
    Ok(())
}
