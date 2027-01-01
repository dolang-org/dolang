use dolang::runtime::{Result, Strand};
use openssl::{
    md::{Md, MdRef},
    md_ctx::MdCtx,
    pkey::{Id, PKey},
    pkey_ctx::{HkdfMode, PkeyCtx},
};
use zeroize::Zeroizing;

use crate::{
    crypto::hkdf::HkdfHash,
    crypto_backend::offload::{BackendError, BackendResult, offload, should_offload_bytes},
};

/// OpenSSL 3.0's `EVP_PKEY_HKDF` caps `info` at 1024 bytes (`HKDF_MAXBUF`),
/// whereas OpenSSL 3.2+ allocates dynamically. Above this limit we run
/// RFC 5869 §2.3 HKDF-Expand directly over OpenSSL's `MdCtx` HMAC.
const OPENSSL_HKDF_INFO_MAX: usize = 1024;

fn check_len(slice: &[u8], label: &str) -> BackendResult<()> {
    if slice.len() > i32::MAX as usize {
        return Err(BackendError::value(format!(
            "HKDF {label} exceeds OpenSSL maximum length"
        )));
    }
    Ok(())
}

fn md_for(hash: HkdfHash) -> &'static MdRef {
    match hash {
        HkdfHash::Sha256 => Md::sha256(),
        HkdfHash::Sha384 => Md::sha384(),
        HkdfHash::Sha512 => Md::sha512(),
    }
}

fn expand_hmac_sync(
    hash: HkdfHash,
    prk: &[u8],
    info: &[u8],
    out_len: usize,
) -> BackendResult<Vec<u8>> {
    let hash_len = hash.output_len();
    let n_blocks = out_len.div_ceil(hash_len);
    let md = md_for(hash);
    let pkey = PKey::hmac(prk)
        .map_err(|e| BackendError::runtime(format!("failed to create HKDF HMAC key: {e}")))?;
    let mut ctx = MdCtx::new()
        .map_err(|e| BackendError::runtime(format!("failed to create HKDF HMAC context: {e}")))?;
    let mut prev = Zeroizing::new([0u8; 64]);
    let mut prev_len = 0usize;
    let mut out = Zeroizing::new(Vec::with_capacity(out_len));
    for i in 1..=n_blocks {
        ctx.digest_sign_init(Some(md), &pkey)
            .map_err(|e| BackendError::runtime(format!("failed to init HKDF HMAC: {e}")))?;
        if prev_len > 0 {
            ctx.digest_sign_update(&prev[..prev_len])
                .map_err(|e| BackendError::runtime(format!("failed to update HKDF HMAC: {e}")))?;
        }
        ctx.digest_sign_update(info)
            .map_err(|e| BackendError::runtime(format!("failed to update HKDF HMAC: {e}")))?;
        let counter = [i as u8];
        ctx.digest_sign_update(&counter)
            .map_err(|e| BackendError::runtime(format!("failed to update HKDF HMAC: {e}")))?;
        let len = ctx
            .digest_sign_final(Some(&mut prev[..hash_len]))
            .map_err(|e| BackendError::runtime(format!("failed to finalize HKDF HMAC: {e}")))?;
        if len != hash_len {
            return Err(BackendError::runtime(
                "OpenSSL HKDF-Expand HMAC returned unexpected output length",
            ));
        }
        prev_len = len;
        let remaining = out_len - out.len();
        out.extend_from_slice(&prev[..remaining.min(hash_len)]);
    }
    Ok(std::mem::take(&mut *out))
}

fn derive_sync(
    hash: HkdfHash,
    ikm: &[u8],
    salt: &[u8],
    info: &[u8],
    out_len: usize,
) -> BackendResult<Vec<u8>> {
    check_len(ikm, "IKM")?;
    check_len(salt, "salt")?;
    check_len(info, "info")?;
    if info.len() > OPENSSL_HKDF_INFO_MAX {
        let prk = Zeroizing::new(extract_sync(hash, ikm, salt)?);
        return expand_hmac_sync(hash, &prk, info, out_len);
    }
    let mut ctx = PkeyCtx::new_id(Id::HKDF)
        .map_err(|e| BackendError::runtime(format!("failed to init HKDF: {e}")))?;
    ctx.derive_init()
        .map_err(|e| BackendError::runtime(format!("failed to init HKDF: {e}")))?;
    ctx.set_hkdf_md(md_for(hash))
        .map_err(|e| BackendError::runtime(format!("failed to set HKDF digest: {e}")))?;
    ctx.set_hkdf_mode(HkdfMode::EXTRACT_THEN_EXPAND)
        .map_err(|e| BackendError::runtime(format!("failed to set HKDF mode: {e}")))?;
    ctx.set_hkdf_salt(salt)
        .map_err(|e| BackendError::runtime(format!("failed to set HKDF salt: {e}")))?;
    ctx.set_hkdf_key(ikm)
        .map_err(|e| BackendError::runtime(format!("failed to set HKDF key: {e}")))?;
    ctx.add_hkdf_info(info)
        .map_err(|e| BackendError::runtime(format!("failed to set HKDF info: {e}")))?;
    let mut out = Zeroizing::new(vec![0u8; out_len]);
    let n = ctx
        .derive(Some(&mut out))
        .map_err(|e| BackendError::runtime(format!("failed to derive HKDF key: {e}")))?;
    if n != out_len {
        return Err(BackendError::runtime(
            "OpenSSL HKDF returned unexpected output length",
        ));
    }
    Ok(std::mem::take(&mut *out))
}

fn extract_sync(hash: HkdfHash, ikm: &[u8], salt: &[u8]) -> BackendResult<Vec<u8>> {
    check_len(ikm, "IKM")?;
    check_len(salt, "salt")?;
    let mut ctx = PkeyCtx::new_id(Id::HKDF)
        .map_err(|e| BackendError::runtime(format!("failed to init HKDF: {e}")))?;
    ctx.derive_init()
        .map_err(|e| BackendError::runtime(format!("failed to init HKDF: {e}")))?;
    ctx.set_hkdf_md(md_for(hash))
        .map_err(|e| BackendError::runtime(format!("failed to set HKDF digest: {e}")))?;
    ctx.set_hkdf_mode(HkdfMode::EXTRACT_ONLY)
        .map_err(|e| BackendError::runtime(format!("failed to set HKDF mode: {e}")))?;
    ctx.set_hkdf_salt(salt)
        .map_err(|e| BackendError::runtime(format!("failed to set HKDF salt: {e}")))?;
    ctx.set_hkdf_key(ikm)
        .map_err(|e| BackendError::runtime(format!("failed to set HKDF key: {e}")))?;
    let expected = hash.output_len();
    let mut out = Zeroizing::new(vec![0u8; expected]);
    let n = ctx
        .derive(Some(&mut out))
        .map_err(|e| BackendError::runtime(format!("failed to extract HKDF PRK: {e}")))?;
    if n != expected {
        return Err(BackendError::runtime(
            "OpenSSL HKDF-Extract returned unexpected output length",
        ));
    }
    Ok(std::mem::take(&mut *out))
}

fn expand_sync(hash: HkdfHash, prk: &[u8], info: &[u8], out_len: usize) -> BackendResult<Vec<u8>> {
    check_len(prk, "PRK")?;
    check_len(info, "info")?;
    if info.len() > OPENSSL_HKDF_INFO_MAX {
        return expand_hmac_sync(hash, prk, info, out_len);
    }
    let mut ctx = PkeyCtx::new_id(Id::HKDF)
        .map_err(|e| BackendError::runtime(format!("failed to init HKDF: {e}")))?;
    ctx.derive_init()
        .map_err(|e| BackendError::runtime(format!("failed to init HKDF: {e}")))?;
    ctx.set_hkdf_md(md_for(hash))
        .map_err(|e| BackendError::runtime(format!("failed to set HKDF digest: {e}")))?;
    ctx.set_hkdf_mode(HkdfMode::EXPAND_ONLY)
        .map_err(|e| BackendError::runtime(format!("failed to set HKDF mode: {e}")))?;
    ctx.set_hkdf_key(prk)
        .map_err(|e| BackendError::runtime(format!("failed to set HKDF PRK: {e}")))?;
    ctx.add_hkdf_info(info)
        .map_err(|e| BackendError::runtime(format!("failed to set HKDF info: {e}")))?;
    let mut out = Zeroizing::new(vec![0u8; out_len]);
    let n = ctx
        .derive(Some(&mut out))
        .map_err(|e| BackendError::runtime(format!("failed to expand HKDF PRK: {e}")))?;
    if n != out_len {
        return Err(BackendError::runtime(
            "OpenSSL HKDF-Expand returned unexpected output length",
        ));
    }
    Ok(std::mem::take(&mut *out))
}

pub(crate) async fn derive<'v, 's>(
    strand: &mut Strand<'v, 's>,
    hash: HkdfHash,
    ikm: &[u8],
    salt: &[u8],
    info: &[u8],
    out_len: usize,
) -> Result<'v, 's, Vec<u8>> {
    if should_offload_bytes(
        ikm.len()
            .saturating_add(salt.len())
            .saturating_add(info.len()),
    ) {
        let ikm = Zeroizing::new(ikm.to_vec());
        let salt = Zeroizing::new(salt.to_vec());
        let info = Zeroizing::new(info.to_vec());
        return offload(move || derive_sync(hash, &ikm, &salt, &info, out_len))
            .await
            .map_err(|e| e.into_error(strand));
    }
    derive_sync(hash, ikm, salt, info, out_len).map_err(|e| e.into_error(strand))
}

pub(crate) async fn extract<'v, 's>(
    strand: &mut Strand<'v, 's>,
    hash: HkdfHash,
    ikm: &[u8],
    salt: &[u8],
) -> Result<'v, 's, Vec<u8>> {
    if should_offload_bytes(ikm.len().saturating_add(salt.len())) {
        let ikm = Zeroizing::new(ikm.to_vec());
        let salt = Zeroizing::new(salt.to_vec());
        return offload(move || extract_sync(hash, &ikm, &salt))
            .await
            .map_err(|e| e.into_error(strand));
    }
    extract_sync(hash, ikm, salt).map_err(|e| e.into_error(strand))
}

pub(crate) async fn expand<'v, 's>(
    strand: &mut Strand<'v, 's>,
    hash: HkdfHash,
    prk: &[u8],
    info: &[u8],
    out_len: usize,
) -> Result<'v, 's, Vec<u8>> {
    if should_offload_bytes(info.len()) {
        let prk = Zeroizing::new(prk.to_vec());
        let info = Zeroizing::new(info.to_vec());
        return offload(move || expand_sync(hash, &prk, &info, out_len))
            .await
            .map_err(|e| e.into_error(strand));
    }
    expand_sync(hash, prk, info, out_len).map_err(|e| e.into_error(strand))
}
