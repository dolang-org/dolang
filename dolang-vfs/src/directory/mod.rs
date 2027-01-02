//! Directory iteration types.

use crate::{client, direct, error::Result, metadata::FileType, target::OperatingSystemFamily};
use serde::{Deserialize, Serialize};

/// An entry returned by [`ReadDir`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DirEntry {
    file_name: String,
    file_type: FileType,
    family: DirEntryFamily,
}

/// Platform-specific fields carried by a directory entry.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) enum DirEntryFamily {
    /// Unix-specific entry information.
    Unix { ino: u64 },
    /// Windows entry information.
    Windows {
        /// The reparse tag, if the entry is a reparse point.
        reparse_tag: Option<u32>,
    },
    /// An entry in the browser's origin private file system.
    Web,
}

impl DirEntry {
    pub(crate) fn new(file_name: String, file_type: FileType, family: DirEntryFamily) -> Self {
        Self {
            file_name,
            file_type,
            family,
        }
    }

    /// Returns the entry name without its parent path.
    pub fn file_name(&self) -> &str {
        &self.file_name
    }

    /// Returns the inode number when the target is Unix-like.
    pub fn ino(&self) -> Option<u64> {
        match self.family {
            DirEntryFamily::Unix { ino } => Some(ino),
            DirEntryFamily::Windows { .. } | DirEntryFamily::Web => None,
        }
    }

    /// Returns the reparse tag when the entry is a Windows reparse point.
    pub fn reparse_tag(&self) -> Option<u32> {
        match self.family {
            DirEntryFamily::Windows { reparse_tag } => reparse_tag,
            DirEntryFamily::Unix { .. } | DirEntryFamily::Web => None,
        }
    }

    /// Returns the family of the target the entry came from.
    pub fn family(&self) -> OperatingSystemFamily {
        match self.family {
            DirEntryFamily::Unix { .. } => OperatingSystemFamily::Unix,
            DirEntryFamily::Windows { .. } => OperatingSystemFamily::Windows,
            DirEntryFamily::Web => OperatingSystemFamily::Web,
        }
    }

    /// Returns the entry's file type.
    pub fn file_type(&self) -> FileType {
        self.file_type
    }
}

#[derive(Debug)]
enum ReadDirInner {
    Client(client::ReadDir),
    Direct(direct::ReadDir),
}

/// An asynchronous directory iterator.
#[derive(Debug)]
pub struct ReadDir {
    inner: ReadDirInner,
}

impl ReadDir {
    pub(crate) fn client(read_dir: client::ReadDir) -> Self {
        Self {
            inner: ReadDirInner::Client(read_dir),
        }
    }

    pub(crate) fn direct(read_dir: direct::ReadDir) -> Self {
        Self {
            inner: ReadDirInner::Direct(read_dir),
        }
    }

    /// Returns the next directory entry, or `None` after the iterator is exhausted.
    pub async fn next_entry(&mut self) -> Result<Option<DirEntry>> {
        Ok(match &mut self.inner {
            ReadDirInner::Client(read_dir) => read_dir.next_entry().await?,
            ReadDirInner::Direct(read_dir) => read_dir.next_entry().await?,
        })
    }
}
