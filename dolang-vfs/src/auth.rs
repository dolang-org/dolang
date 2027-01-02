//! Pre-shared authentication keys for Unix-domain socket connections.

use std::{fmt, sync::Arc};

use crate::error::{Error, ErrorKind, Result};

/// A validated pre-shared authentication key for mutual peer verification
/// during VFS session negotiation.
///
/// Keys shorter than [`Self::MIN_LEN`] bytes are rejected at construction
/// time.
#[derive(Clone)]
pub struct AuthKey {
    #[cfg(unix)]
    rpc: dolang_rpc::auth::AuthKey,
    raw: Arc<[u8]>,
}

#[cfg(unix)]
const _: () = assert!(AuthKey::MIN_LEN == dolang_rpc::auth::MIN_KEY_LEN);

impl AuthKey {
    /// Minimum accepted key length in bytes.
    pub const MIN_LEN: usize = 16;

    /// Validates `key` and constructs a new [`AuthKey`].
    ///
    /// # Errors
    ///
    /// Fails with [`ErrorKind::InvalidInput`] if `key` is shorter than
    /// [`Self::MIN_LEN`] bytes.
    pub fn new(key: &[u8]) -> Result<Self> {
        if key.len() < Self::MIN_LEN {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "authentication key must be at least {} bytes",
                    Self::MIN_LEN
                ),
            ));
        }
        #[cfg(unix)]
        let rpc = dolang_rpc::auth::AuthKey::new(key)?;
        Ok(Self {
            #[cfg(unix)]
            rpc,
            raw: Arc::from(key),
        })
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        &self.raw
    }

    #[cfg(unix)]
    pub(crate) fn rpc_key(&self) -> dolang_rpc::auth::AuthKey {
        self.rpc
    }
}

impl fmt::Debug for AuthKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AuthKey(<redacted>)")
    }
}
