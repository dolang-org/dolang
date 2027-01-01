//! WebAssembly fallback digest backend using pure-Rust hash crates.
//!
//! `SubtleCrypto.digest` is async-only, one-shot only (no streaming API), and
//! lacks MD5, so `wasm32-unknown-unknown` retains `md-5`, `sha1`, and `sha2`
//! for O(1)-memory streaming and synchronous `copy()`/`digest()`.

use crate::digest::module::{Algorithm, DigestBytes, HashAlgorithm};

macro_rules! algorithm {
    ($ty:ty) => {
        impl Algorithm for $ty {
            fn absorb(&mut self, bytes: &[u8]) -> std::result::Result<(), String> {
                digest::Digest::update(self, bytes);
                Ok(())
            }

            fn duplicate(&self) -> std::result::Result<Box<dyn Algorithm>, String> {
                Ok(Box::new(self.clone()))
            }

            fn finish(&self) -> std::result::Result<DigestBytes, String> {
                Ok(DigestBytes::new(&digest::Digest::finalize(self.clone())))
            }

            fn finish_consuming(self: Box<Self>) -> std::result::Result<DigestBytes, String> {
                Ok(DigestBytes::new(&digest::Digest::finalize(*self)))
            }
        }
    };
}

algorithm!(md5::Md5);
algorithm!(sha1::Sha1);
algorithm!(sha2::Sha256);
algorithm!(sha2::Sha512);

pub(crate) fn make(alg: HashAlgorithm) -> std::result::Result<Box<dyn Algorithm>, String> {
    let hasher: Box<dyn Algorithm> = match alg {
        HashAlgorithm::Md5 => Box::new(md5::Md5::default()),
        HashAlgorithm::Sha1 => Box::new(sha1::Sha1::default()),
        HashAlgorithm::Sha256 => Box::new(sha2::Sha256::default()),
        HashAlgorithm::Sha512 => Box::new(sha2::Sha512::default()),
    };
    Ok(hasher)
}
