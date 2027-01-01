use dolang::runtime::{Result, Strand};
use openssl::{
    md::{Md, MdRef},
    pkey::Id,
    pkey_ctx::{HkdfMode, PkeyCtx},
};

use super::openssl_err;
use crate::crypto::hkdf::HkdfHash;

fn md_for(hash: HkdfHash) -> &'static MdRef {
    match hash {
        HkdfHash::Sha256 => Md::sha256(),
        HkdfHash::Sha384 => Md::sha384(),
        HkdfHash::Sha512 => Md::sha512(),
    }
}

pub(crate) async fn derive<'v, 's>(
    strand: &mut Strand<'v, 's>,
    hash: HkdfHash,
    ikm: &[u8],
    salt: &[u8],
    info: &[u8],
    out_len: usize,
) -> Result<'v, 's, Vec<u8>> {
    let mut ctx =
        PkeyCtx::new_id(Id::HKDF).map_err(|e| openssl_err(strand, e, "failed to init HKDF"))?;
    ctx.derive_init()
        .map_err(|e| openssl_err(strand, e, "failed to init HKDF"))?;
    ctx.set_hkdf_md(md_for(hash))
        .map_err(|e| openssl_err(strand, e, "failed to set HKDF digest"))?;
    ctx.set_hkdf_mode(HkdfMode::EXTRACT_THEN_EXPAND)
        .map_err(|e| openssl_err(strand, e, "failed to set HKDF mode"))?;
    ctx.set_hkdf_salt(salt)
        .map_err(|e| openssl_err(strand, e, "failed to set HKDF salt"))?;
    ctx.set_hkdf_key(ikm)
        .map_err(|e| openssl_err(strand, e, "failed to set HKDF key"))?;
    ctx.add_hkdf_info(info)
        .map_err(|e| openssl_err(strand, e, "failed to set HKDF info"))?;
    let mut out = vec![0u8; out_len];
    let n = ctx
        .derive(Some(&mut out))
        .map_err(|e| openssl_err(strand, e, "failed to derive HKDF key"))?;
    out.truncate(n);
    Ok(out)
}

pub(crate) async fn extract<'v, 's>(
    strand: &mut Strand<'v, 's>,
    hash: HkdfHash,
    ikm: &[u8],
    salt: &[u8],
) -> Result<'v, 's, Vec<u8>> {
    let mut ctx =
        PkeyCtx::new_id(Id::HKDF).map_err(|e| openssl_err(strand, e, "failed to init HKDF"))?;
    ctx.derive_init()
        .map_err(|e| openssl_err(strand, e, "failed to init HKDF"))?;
    ctx.set_hkdf_md(md_for(hash))
        .map_err(|e| openssl_err(strand, e, "failed to set HKDF digest"))?;
    ctx.set_hkdf_mode(HkdfMode::EXTRACT_ONLY)
        .map_err(|e| openssl_err(strand, e, "failed to set HKDF mode"))?;
    ctx.set_hkdf_salt(salt)
        .map_err(|e| openssl_err(strand, e, "failed to set HKDF salt"))?;
    ctx.set_hkdf_key(ikm)
        .map_err(|e| openssl_err(strand, e, "failed to set HKDF key"))?;
    let mut out = vec![0u8; hash.output_len()];
    let n = ctx
        .derive(Some(&mut out))
        .map_err(|e| openssl_err(strand, e, "failed to extract HKDF PRK"))?;
    out.truncate(n);
    Ok(out)
}

pub(crate) async fn expand<'v, 's>(
    strand: &mut Strand<'v, 's>,
    hash: HkdfHash,
    prk: &[u8],
    info: &[u8],
    out_len: usize,
) -> Result<'v, 's, Vec<u8>> {
    let mut ctx =
        PkeyCtx::new_id(Id::HKDF).map_err(|e| openssl_err(strand, e, "failed to init HKDF"))?;
    ctx.derive_init()
        .map_err(|e| openssl_err(strand, e, "failed to init HKDF"))?;
    ctx.set_hkdf_md(md_for(hash))
        .map_err(|e| openssl_err(strand, e, "failed to set HKDF digest"))?;
    ctx.set_hkdf_mode(HkdfMode::EXPAND_ONLY)
        .map_err(|e| openssl_err(strand, e, "failed to set HKDF mode"))?;
    ctx.set_hkdf_key(prk)
        .map_err(|e| openssl_err(strand, e, "failed to set HKDF PRK"))?;
    ctx.add_hkdf_info(info)
        .map_err(|e| openssl_err(strand, e, "failed to set HKDF info"))?;
    let mut out = vec![0u8; out_len];
    let n = ctx
        .derive(Some(&mut out))
        .map_err(|e| openssl_err(strand, e, "failed to expand HKDF PRK"))?;
    out.truncate(n);
    Ok(out)
}
