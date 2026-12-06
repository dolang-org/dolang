//! The glob walk: [`crate::glob::walk`] driven by directory handles.

use web_sys::FileSystemDirectoryHandle;

use super::opfs;
use crate::{
    GlobOptions,
    error::{Error, ErrorKind, Result},
    glob::{
        self, Glob,
        walk::{Entry, Item, Next, Probe, Walk},
    },
    metadata::FileType,
    path,
};

/// Whether a directory that failed to open, or to be read, with `error`
/// simply isn't there.
fn missing(error: &Error) -> bool {
    matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}

/// Opens the directory `item` names. `open` holds the directories the walk
/// is inside, the one it starts from first: the walk is depth-first, so
/// `item`'s parent is the last of them at its depth.
async fn open(
    base: &[String],
    open: &mut Vec<FileSystemDirectoryHandle>,
    item: &Item,
) -> Result<FileSystemDirectoryHandle> {
    open.truncate(item.depth);
    let dir = match (open.last(), item.path.rsplit('/').next()) {
        (Some(parent), Some(name)) => opfs::child_dir(parent, name, false).await?,
        _ => opfs::dir(base, false).await?,
    };
    open.push(dir.clone());
    Ok(dir)
}

/// Reads from `dir` what `probe` asks for.
async fn read(
    dir: &FileSystemDirectoryHandle,
    probe: Probe<'_>,
    ignore: bool,
) -> Result<Vec<Entry>> {
    let found = match probe {
        Probe::List => opfs::list(dir).await?,
        Probe::Lookup(names) => {
            let mut found = Vec::new();
            for name in names {
                match opfs::lookup(dir, name).await {
                    Ok(Some(file_type)) => found.push((name.to_owned(), file_type)),
                    Ok(None) => {}
                    Err(_) if ignore => {}
                    Err(error) => return Err(error),
                }
            }
            found
        }
    };
    Ok(found
        .into_iter()
        .map(|(name, file_type)| Entry {
            name,
            dir: file_type == FileType::Dir,
            // Only a name hides an entry here
            hidden: false,
        })
        .collect())
}

/// A glob that walks as its matches are taken, in order. There are no links
/// or mounts, so `stop` and `follow` have nothing to act on.
pub(crate) struct GlobStream {
    walk: Walk,
    /// The directory the walk starts from.
    base: Vec<String>,
    /// What each result starts with: the root of a rooted pattern.
    prefix: &'static str,
    /// The directories the walk is inside.
    dirs: Vec<FileSystemDirectoryHandle>,
    /// Whether the root is still to be matched.
    root: bool,
    ignore: bool,
    /// How many more matches the walk is to find.
    remaining: usize,
}

impl std::fmt::Debug for GlobStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GlobStream").finish_non_exhaustive()
    }
}

impl GlobStream {
    pub(super) fn new(pattern: &str, root: path::Path<'_>, options: GlobOptions) -> Result<Self> {
        let compiled = Glob::new(
            &[pattern],
            glob::Options {
                hidden: options.hidden,
            },
        )
        .map_err(|err| Error::new(ErrorKind::InvalidInput, err.to_string()))?;
        let (base, prefix) = if compiled.is_rooted() {
            (Vec::new(), "/")
        } else {
            (opfs::names(root), "")
        };
        Ok(Self {
            root: compiled.matches_root(&compiled.start()),
            walk: Walk::new(compiled, options.max_depth),
            base,
            prefix,
            dirs: Vec::new(),
            ignore: options.ignore,
            remaining: options.limit.unwrap_or(usize::MAX),
        })
    }

    fn result(&self, path: &str) -> path::PathBuf {
        path::PathBuf::new(format!("{}{path}", self.prefix), path::Kind::native())
    }

    /// Ends the walk. Nothing is returned afterward.
    pub(crate) fn close(&mut self) {
        self.remaining = 0;
    }

    /// Returns the next match, or `None` once the walk is over.
    pub(crate) async fn next(&mut self) -> Result<Option<path::PathBuf>> {
        if self.remaining == 0 {
            return Ok(None);
        }
        if std::mem::take(&mut self.root) && opfs::entry(&self.base).await.is_ok() {
            self.remaining -= 1;
            return Ok(Some(self.result("")));
        }
        loop {
            let read = match self.walk.next() {
                Next::Done => return Ok(None),
                Next::Match(path) => {
                    self.remaining -= 1;
                    return Ok(Some(self.result(&path)));
                }
                Next::Read { item, probe } => match open(&self.base, &mut self.dirs, item).await {
                    Ok(dir) => read(&dir, probe, self.ignore).await,
                    Err(error) => Err(error),
                },
            };
            match read {
                Ok(entries) => {
                    // Nothing identifies a directory, and nothing leads back
                    // to one, so no cycle is reported
                    let _ = self.walk.supply(None, entries);
                }
                // Not there, or removed since it was found
                Err(error) if self.ignore || missing(&error) => self.walk.skip(),
                Err(error) => return Err(error),
            }
        }
    }
}
