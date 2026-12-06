use crate::{client, direct, error::Result, path};

#[derive(Debug)]
enum Inner {
    Client(client::GlobStream),
    Direct(direct::GlobStream),
}

/// A glob that walks the tree as its matches are taken. Opened by
/// [`Vfs::glob_stream`](crate::Vfs::glob_stream).
#[derive(Debug)]
pub struct Stream {
    inner: Inner,
}

impl Stream {
    pub(crate) fn client(stream: client::GlobStream) -> Self {
        Self {
            inner: Inner::Client(stream),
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
            Inner::Client(stream) => stream.next().await,
            Inner::Direct(stream) => stream.next().await,
        }
    }

    /// Ends the walk and releases what a remote target keeps for it. The
    /// stream yields nothing afterward. Dropping the stream releases it too,
    /// but only at some later point.
    pub async fn close(&mut self) {
        match &mut self.inner {
            Inner::Client(stream) => stream.close().await,
            Inner::Direct(stream) => stream.close(),
        }
    }

    /// The remote walk this stream still holds.
    #[cfg(all(test, not(web)))]
    pub(crate) fn cite(&self) -> Option<dolang_rpc::session::Cite<crate::session::GlobMarker>> {
        match &self.inner {
            Inner::Client(stream) => stream.cite(),
            Inner::Direct(_) => None,
        }
    }

    /// Returns the next matches: at least one unless the walk is over, then
    /// whatever takes no further walking, up to about `budget` bytes of path.
    #[cfg(not(web))]
    pub(crate) async fn page(&mut self, mut budget: usize) -> Result<crate::protocol::GlobPage> {
        let mut paths = Vec::new();
        let mut next = self.next().await?;
        while let Some(path) = next {
            budget = budget.saturating_sub(path.as_str().len());
            paths.push(path);
            if budget == 0 {
                break;
            }
            next = match &mut self.inner {
                Inner::Client(stream) => stream.ready(),
                Inner::Direct(stream) => stream.ready(),
            };
        }
        let done = match &self.inner {
            Inner::Client(stream) => stream.finished(),
            Inner::Direct(stream) => stream.finished(),
        };
        Ok(crate::protocol::GlobPage { paths, done })
    }
}
