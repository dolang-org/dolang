//! The glob walk: [`crate::glob::walk`] driven by directory handles.

use std::collections::VecDeque;

use web_sys::FileSystemDirectoryHandle;

use super::opfs;
use crate::{
    GlobOptions,
    error::{Error, ErrorKind, Result},
    glob::{
        Patterns,
        walk::{self as engine, Entry, Item, Next, Probe, Walk},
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

/// The walk from one of the places a glob's patterns start.
struct Part {
    walk: Walk,
    /// The directory the walk starts from.
    base: Vec<String>,
    /// What each result starts with: the root of a rooted pattern.
    prefix: &'static str,
    /// Whether the root is still to be matched.
    root: bool,
}

impl Part {
    fn result(&self, path: &str) -> path::PathBuf {
        path::PathBuf::new(format!("{}{path}", self.prefix), path::Kind::native())
    }
}

/// A glob that walks as its matches are taken, in order. There are no links
/// or mounts, so `stop` and `follow` have nothing to act on.
pub(crate) struct GlobStream {
    /// The walks still to finish, the one in progress first. Each one's
    /// matches are in order, and they aren't merged.
    parts: VecDeque<Part>,
    /// The directories the walk in progress is inside.
    dirs: Vec<FileSystemDirectoryHandle>,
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
    pub(super) fn new(
        patterns: &Patterns,
        root: path::Path<'_>,
        options: GlobOptions,
    ) -> Result<Self> {
        let parts = engine::compile(patterns, options.hidden, |_| None)
            .map_err(|err| Error::new(ErrorKind::InvalidInput, err.to_string()))?;
        let parts = parts.into_iter().map(|part| {
            let (base, prefix) = if part.rooted {
                (Vec::new(), "/")
            } else {
                (opfs::names(root), "")
            };
            Part {
                root: part.matcher.matches_root(),
                walk: Walk::new(part.matcher, options.max_depth),
                base,
                prefix,
            }
        });
        Ok(Self {
            parts: parts.collect(),
            dirs: Vec::new(),
            ignore: options.ignore,
            remaining: options.limit.unwrap_or(usize::MAX),
        })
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
        loop {
            let Some(part) = self.parts.front_mut() else {
                return Ok(None);
            };
            if std::mem::take(&mut part.root) && opfs::entry(&part.base).await.is_ok() {
                self.remaining -= 1;
                return Ok(Some(part.result("")));
            }
            let read = match part.walk.next() {
                Next::Done => {
                    self.parts.pop_front();
                    self.dirs.clear();
                    continue;
                }
                Next::Match(path) => {
                    self.remaining -= 1;
                    return Ok(Some(part.result(&path)));
                }
                Next::Read { item, probe } => match open(&part.base, &mut self.dirs, item).await {
                    Ok(dir) => read(&dir, probe, self.ignore).await,
                    Err(error) => Err(error),
                },
            };
            match read {
                Ok(entries) => {
                    // Nothing identifies a directory, and nothing leads back
                    // to one, so no cycle is reported
                    let _ = part.walk.supply(None, entries);
                }
                // Not there, or removed since it was found
                Err(error) if self.ignore || missing(&error) => part.walk.skip(),
                Err(error) => return Err(error),
            }
        }
    }
}
