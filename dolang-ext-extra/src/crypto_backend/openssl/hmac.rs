use dolang::runtime::{Error, Result, Strand};
use openssl::{md::Md, md_ctx::MdCtx, pkey::PKey};
use zeroize::Zeroizing;

use super::openssl_err;
use crate::{
    crypto::hmac::{HmacHash, MacBytes, ct_eq_mac},
    crypto_backend::offload::{BackendError, BackendResult},
};

fn md_for(hash: HmacHash) -> &'static openssl::md::MdRef {
    match hash {
        HmacHash::Sha1 => Md::sha1(),
        HmacHash::Sha256 => Md::sha256(),
        HmacHash::Sha384 => Md::sha384(),
        HmacHash::Sha512 => Md::sha512(),
    }
}

pub(crate) struct InnerHmac {
    ctx: MdCtx,
    hash: HmacHash,
}

impl InnerHmac {
    pub(crate) async fn new<'v, 's>(
        strand: &mut Strand<'v, 's>,
        hash: HmacHash,
        key: &[u8],
    ) -> Result<'v, 's, Self> {
        if key.len() > i32::MAX as usize {
            return Err(Error::value(
                strand,
                "HMAC key exceeds OpenSSL maximum length",
            ));
        }
        let pkey =
            PKey::hmac(key).map_err(|e| openssl_err(strand, e, "failed to create HMAC key"))?;
        let mut ctx =
            MdCtx::new().map_err(|e| openssl_err(strand, e, "failed to create HMAC context"))?;
        ctx.digest_sign_init(Some(md_for(hash)), &pkey)
            .map_err(|e| openssl_err(strand, e, "failed to initialize HMAC"))?;
        Ok(Self { ctx, hash })
    }

    pub(crate) fn update_raw(&mut self, data: &[u8]) -> BackendResult<()> {
        self.ctx
            .digest_sign_update(data)
            .map_err(|e| BackendError::runtime(format!("failed to update HMAC: {e}")))
    }

    pub(crate) async fn finalize<'v, 's>(
        mut self,
        strand: &mut Strand<'v, 's>,
    ) -> Result<'v, 's, MacBytes> {
        let mut buf = Zeroizing::new([0u8; 64]);
        let expected_len = self.hash.output_len();
        let len = self
            .ctx
            .digest_sign_final(Some(&mut buf[..expected_len]))
            .map_err(|e| openssl_err(strand, e, "failed to finalize HMAC"))?;
        if len != expected_len {
            return Err(Error::runtime(
                strand,
                "OpenSSL HMAC returned unexpected output length",
            ));
        }
        Ok(MacBytes::new(&buf[..len]))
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
