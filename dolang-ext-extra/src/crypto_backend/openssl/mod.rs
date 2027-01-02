#[cfg(feature = "crypto")]
pub(crate) mod aes_cbc;
#[cfg(feature = "crypto")]
pub(crate) mod aes_ctr;
#[cfg(feature = "crypto")]
pub(crate) mod aes_gcm;
#[cfg(feature = "digest")]
pub(crate) mod digest;
#[cfg(feature = "crypto")]
pub(crate) mod ed25519;
#[cfg(feature = "crypto")]
pub(crate) mod hash;
#[cfg(feature = "crypto")]
pub(crate) mod hkdf;
#[cfg(feature = "crypto")]
pub(crate) mod hmac;
#[cfg(feature = "crypto")]
pub(crate) mod p256;
#[cfg(feature = "crypto")]
pub(crate) mod pbkdf2;
#[cfg(feature = "crypto")]
pub(crate) mod rsa;
#[cfg(feature = "crypto")]
pub(crate) mod x25519;

#[cfg(feature = "crypto")]
pub(crate) fn random_bytes<'v, 's>(
    strand: &mut dolang::runtime::Strand<'v, 's>,
    out: &mut [u8],
) -> dolang::runtime::Result<'v, 's, ()> {
    openssl::rand::rand_bytes(out)
        .map_err(|e| openssl_err(strand, e, "failed to generate random bytes"))
}

#[cfg(feature = "crypto")]
pub(super) fn openssl_err<'v, 's>(
    strand: &mut dolang::runtime::Strand<'v, 's>,
    err: openssl::error::ErrorStack,
    context: &str,
) -> dolang::runtime::Error<'v, 's> {
    dolang::runtime::Error::runtime(strand, format!("{context}: {err}"))
}

/// Wrapper around `openssl::bn::BigNum` that calls `BN_clear` on drop unless
/// ownership is transferred via `into_inner()`.
#[cfg(feature = "crypto")]
pub(super) struct SecretBigNum(Option<openssl::bn::BigNum>);

#[cfg(feature = "crypto")]
impl SecretBigNum {
    pub(super) fn new(bn: openssl::bn::BigNum) -> Self {
        Self(Some(bn))
    }

    pub(super) fn into_inner(mut self) -> openssl::bn::BigNum {
        self.0.take().expect("SecretBigNum already consumed")
    }
}

#[cfg(feature = "crypto")]
impl std::ops::Deref for SecretBigNum {
    type Target = openssl::bn::BigNum;

    fn deref(&self) -> &Self::Target {
        self.0.as_ref().expect("SecretBigNum already consumed")
    }
}

#[cfg(feature = "crypto")]
impl std::ops::DerefMut for SecretBigNum {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.0.as_mut().expect("SecretBigNum already consumed")
    }
}

#[cfg(feature = "crypto")]
impl Drop for SecretBigNum {
    fn drop(&mut self) {
        if let Some(mut bn) = self.0.take() {
            bn.clear();
        }
    }
}
