use std::vec;

use crate::{direct, error::Result, path};

#[derive(Debug)]
enum Inner {
    /// Matches a remote target has already collected.
    Collected(vec::IntoIter<path::PathBuf>),
    Direct(direct::GlobStream),
}

/// A glob that walks the tree as its matches are taken. Opened by
/// [`Vfs::glob_stream`](crate::Vfs::glob_stream).
#[derive(Debug)]
pub struct Stream {
    inner: Inner,
}

impl Stream {
    pub(crate) fn collected(paths: Vec<path::PathBuf>) -> Self {
        Self {
            inner: Inner::Collected(paths.into_iter()),
        }
    }

    pub(crate) fn direct(stream: direct::GlobStream) -> Self {
        Self {
            inner: Inner::Direct(stream),
        }
    }

    /// Returns the next match, or `None` once the walk is over. An error
    /// reading the tree is returned once the matches found before it have
    /// been, and ends the walk.
    pub async fn next(&mut self) -> Result<Option<path::PathBuf>> {
        match &mut self.inner {
            Inner::Collected(paths) => Ok(paths.next()),
            Inner::Direct(stream) => stream.next().await,
        }
    }
}
