//! VFS extension mechanism.
//!
//! An extension adds a new VFS operation from outside `dolang-vfs`,
//! dispatched identically whether the call is served in-process ("direct")
//! or over a real RPC session ("remote"). Extensions ride as a single
//! request/response variant in the crate-private VFS protocol, routed to the
//! right handler by `(name, version)`.
//!
//! Extension authors implement [`Extension`] and register it with
//! `extension!`. The macro links a `&'static dyn ErasedExtension` into a
//! `linkme` distributed slice, so registration only requires linking the
//! extension crate into the binary — no explicit call site is needed, and the
//! same registration is picked up whether the binary serves direct or remote
//! requests (or both).
//!
//! This module is self-contained: nothing in its public API names a
//! `dolang_rpc` type, so extension crates do not need to depend on
//! `dolang-rpc` directly.
//!
//! A web build has no registry or RPC session: only [`ExtensionSet`] remains,
//! and it is always empty there.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::error::{Error, ErrorKind, Result};

#[cfg(not(web))]
mod registry;

#[cfg(not(web))]
#[cfg_attr(docsrs, doc(cfg(not(web))))]
pub use registry::{
    __private, ErasedExtension, ExtCite, ExtContext, ExtGift, ExtGuard, ExtOsHandle, ExtResource,
    Extension, InvalidHandle, RequestCancelled, VFS_EXTENSIONS, extension,
};
#[cfg(not(web))]
pub(crate) use registry::{DirectContext, lookup, registered};

/// VFS extension protocol versions supported by a backend.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionSet {
    versions: HashMap<String, Vec<u16>>,
}

impl ExtensionSet {
    pub(crate) fn from_pairs(pairs: impl IntoIterator<Item = (String, u16)>) -> Result<Self> {
        let mut versions: HashMap<String, Vec<u16>> = HashMap::new();
        for (name, version) in pairs {
            versions.entry(name).or_default().push(version);
        }
        for (name, versions) in &mut versions {
            versions.sort_unstable();
            if let Some(version) = versions
                .windows(2)
                .find_map(|pair| (pair[0] == pair[1]).then_some(pair[0]))
            {
                return Err(Error::new(
                    ErrorKind::AlreadyExists,
                    format!("duplicate VFS extension registration: {name} version {version}"),
                ));
            }
        }
        Ok(Self { versions })
    }

    /// Returns all supported versions for `name`, in ascending order.
    pub fn versions(&self, name: &str) -> Option<&[u16]> {
        self.versions.get(name).map(Vec::as_slice)
    }

    /// Returns whether the exact extension version is supported.
    pub fn supports(&self, name: &str, version: u16) -> bool {
        self.versions(name)
            .is_some_and(|versions| versions.binary_search(&version).is_ok())
    }

    /// Returns the highest version supported by both the backend and caller.
    pub fn maximum_common_version(&self, name: &str, supported: &[u16]) -> Option<u16> {
        let versions = self.versions(name)?;
        supported
            .iter()
            .copied()
            .filter(|version| versions.binary_search(version).is_ok())
            .max()
    }
}
