use openssl::hash::{Hasher, MessageDigest};

use crate::digest::module::{Algorithm, DigestBytes, HashAlgorithm};

struct OpenSslHasher(Hasher);

impl Algorithm for OpenSslHasher {
    fn absorb(&mut self, bytes: &[u8]) -> std::result::Result<(), String> {
        self.0
            .update(bytes)
            .map_err(|e| format!("failed to update digest: {e}"))
    }

    fn duplicate(&self) -> std::result::Result<Box<dyn Algorithm>, String> {
        Ok(Box::new(Self(self.0.clone())))
    }

    fn finish(&self) -> std::result::Result<DigestBytes, String> {
        let mut cloned = self.0.clone();
        let bytes = cloned
            .finish()
            .map_err(|e| format!("failed to finalize digest: {e}"))?;
        Ok(DigestBytes::new(&bytes))
    }

    fn finish_consuming(mut self: Box<Self>) -> std::result::Result<DigestBytes, String> {
        let bytes = self
            .0
            .finish()
            .map_err(|e| format!("failed to finalize digest: {e}"))?;
        Ok(DigestBytes::new(&bytes))
    }
}

pub(crate) fn make(alg: HashAlgorithm) -> std::result::Result<Box<dyn Algorithm>, String> {
    let md = match alg {
        HashAlgorithm::Md5 => MessageDigest::md5(),
        HashAlgorithm::Sha1 => MessageDigest::sha1(),
        HashAlgorithm::Sha256 => MessageDigest::sha256(),
        HashAlgorithm::Sha512 => MessageDigest::sha512(),
    };
    let hasher = Hasher::new(md).map_err(|e| format!("failed to initialize digest: {e}"))?;
    Ok(Box::new(OpenSslHasher(hasher)))
}
