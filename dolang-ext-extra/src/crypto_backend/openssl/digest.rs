use openssl::hash::{Hasher, MessageDigest};

use crate::digest::module::{Algorithm, DigestBytes, DigestError, DigestResult, HashAlgorithm};

struct OpenSslHasher(Hasher);

impl Algorithm for OpenSslHasher {
    fn absorb(&mut self, bytes: &[u8]) -> DigestResult<()> {
        self.0
            .update(bytes)
            .map_err(|e| DigestError::runtime(format!("failed to update digest: {e}")))
    }

    fn duplicate(&self) -> DigestResult<Box<dyn Algorithm>> {
        Ok(Box::new(Self(self.0.clone())))
    }

    fn finish(&self) -> DigestResult<DigestBytes> {
        let mut cloned = self.0.clone();
        let bytes = cloned
            .finish()
            .map_err(|e| DigestError::runtime(format!("failed to finalize digest: {e}")))?;
        Ok(DigestBytes::new(&bytes))
    }

    fn finish_consuming(mut self: Box<Self>) -> DigestResult<DigestBytes> {
        let bytes = self
            .0
            .finish()
            .map_err(|e| DigestError::runtime(format!("failed to finalize digest: {e}")))?;
        Ok(DigestBytes::new(&bytes))
    }
}

pub(crate) fn make(alg: HashAlgorithm) -> DigestResult<Box<dyn Algorithm>> {
    let md = match alg {
        HashAlgorithm::Md5 => MessageDigest::md5(),
        HashAlgorithm::Sha1 => MessageDigest::sha1(),
        HashAlgorithm::Sha256 => MessageDigest::sha256(),
        HashAlgorithm::Sha512 => MessageDigest::sha512(),
    };
    let hasher = Hasher::new(md)
        .map_err(|e| DigestError::runtime(format!("failed to initialize digest: {e}")))?;
    Ok(Box::new(OpenSslHasher(hasher)))
}
