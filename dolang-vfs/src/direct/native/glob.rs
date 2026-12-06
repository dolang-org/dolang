//! The glob walk: [`crate::glob::walk`] driven by blocking reads.
//!
//! The walk holds no directory open between reads. Each directory is opened
//! by its path, so a name that is looked up needs no permission to list the
//! directory it is in.

use std::path::{MAIN_SEPARATOR, Path, PathBuf};

use super::walk::{self, Bounds, Kind, WalkDir};
use crate::{
    GlobOptions,
    error::{Error, ErrorKind, Result},
    file::FileId,
    glob::{
        self, Glob,
        walk::{Entry, Item, Next, Probe, Walk},
    },
    path,
};

/// Reads directories for the walk.
struct Reader {
    /// The directory the walk starts from.
    base: PathBuf,
    bounds: Bounds,
    ignore: bool,
    hidden: bool,
}

/// What was read from a directory, and what identifies it if it was opened.
type Listing = (Option<FileId>, Vec<Entry>);

impl Reader {
    fn path(&self, item: &Item) -> PathBuf {
        let mut path = self.base.clone();
        if !item.path.is_empty() {
            path.extend(item.path.split('/'));
        }
        path
    }

    /// Reads from `dir` what `probe` asks for, or `None` if there is nothing
    /// there to read.
    fn read(&self, dir: &Path, item: &Item, probe: Probe<'_>) -> Result<Option<Listing>> {
        let names = match probe {
            Probe::Lookup(names) => names,
            Probe::List => {
                return match self.list(dir, item) {
                    Ok(listing) => Ok(Some(listing)),
                    // Not there, or removed since it was found
                    Err(err)
                        if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
                    {
                        Ok(None)
                    }
                    Err(_) if self.ignore => Ok(None),
                    Err(err) => Err(err),
                };
            }
        };
        let mut entries = Vec::new();
        for name in names {
            // What only leading literals lead to is followed, whatever the
            // walk stops at
            let follow = item.through || self.bounds.follow;
            let found = match walk::lookup(&dir.join(name), follow) {
                Ok(Some(found)) => found,
                Ok(None) => continue,
                Err(_) if self.ignore => continue,
                Err(err) => return Err(err),
            };
            entries.push(Entry {
                name: name.to_owned(),
                dir: if item.through {
                    found.kind == Kind::Dir
                } else {
                    found.descends(self.bounds)
                },
                // Naming an entry finds it
                hidden: false,
            });
        }
        Ok(Some((None, entries)))
    }

    fn list(&self, path: &Path, item: &Item) -> Result<Listing> {
        let mut dir = if item.through {
            WalkDir::open_through(path, self.bounds)
        } else {
            WalkDir::open(path, self.bounds)
        }?;
        let entries = dir
            .entries(self.ignore)?
            .into_iter()
            .filter_map(|entry| {
                let dir = entry.descends(self.bounds);
                let hidden = !self.hidden && entry.hidden();
                // A name that isn't Unicode can't be in a path
                let name = entry.name.into_string().ok()?;
                Some(Entry { name, dir, hidden })
            })
            .collect();
        Ok((Some(dir.id()), entries))
    }
}

/// A glob in progress.
pub(super) struct GlobWalk {
    walk: Walk,
    reader: Reader,
    /// What each result starts with: the root of a rooted pattern.
    prefix: String,
    /// Whether the root is still to be matched.
    root: bool,
}

/// Splits a drive from the start of `pattern`, as in `C:/Users/*`. What is
/// left is a rooted pattern.
fn split_drive(pattern: &str) -> Option<(&str, &str)> {
    let bytes = pattern.as_bytes();
    (cfg!(windows) && bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && &bytes[1..3] == b":/")
        .then(|| pattern.split_at(2))
}

/// The root of the filesystem `path` is on.
fn filesystem_root(path: &Path) -> PathBuf {
    let mut root: PathBuf = path
        .components()
        .take_while(|component| matches!(component, std::path::Component::Prefix(_)))
        .collect();
    root.push(MAIN_SEPARATOR.to_string());
    root
}

impl GlobWalk {
    pub(super) fn new(pattern: &str, root: &Path, options: GlobOptions) -> Result<Self> {
        let (drive, rest) = match split_drive(pattern) {
            Some((drive, rest)) => (drive, rest),
            None => ("", pattern),
        };
        let compiled = Glob::new(
            &[rest],
            glob::Options {
                hidden: options.hidden,
            },
        )
        .map_err(|mut err| {
            err.pattern = pattern.to_owned();
            err.offset += drive.len();
            Error::new(ErrorKind::InvalidInput, err.to_string())
        })?;
        let (base, prefix) = if !drive.is_empty() {
            let prefix = format!("{drive}{MAIN_SEPARATOR}");
            (PathBuf::from(&prefix), prefix)
        } else if compiled.is_rooted() {
            (filesystem_root(root), MAIN_SEPARATOR.to_string())
        } else {
            (root.to_path_buf(), String::new())
        };
        let matches_root = compiled.matches_root(&compiled.start());
        Ok(Self {
            walk: Walk::new(compiled, options.max_depth),
            reader: Reader {
                base,
                bounds: Bounds {
                    stop: options.stop,
                    follow: options.follow,
                },
                ignore: options.ignore,
                hidden: options.hidden,
            },
            prefix,
            root: matches_root,
        })
    }

    fn result(&self, path: &str) -> path::PathBuf {
        let mut result = self.prefix.clone();
        if MAIN_SEPARATOR == '/' {
            result.push_str(path);
        } else {
            result.extend(
                path.chars()
                    .map(|c| if c == '/' { MAIN_SEPARATOR } else { c }),
            );
        }
        path::PathBuf::new(result, path::Kind::native())
    }

    /// Returns up to `limit` more matches, in order. Fewer means the walk
    /// is over.
    pub(super) fn next_batch(&mut self, limit: usize) -> Result<Vec<path::PathBuf>> {
        let mut paths = Vec::new();
        if std::mem::take(&mut self.root) && std::fs::metadata(&self.reader.base).is_ok() {
            paths.push(self.result(""));
        }
        while paths.len() < limit {
            let (dir, read) = match self.walk.next() {
                Next::Done => break,
                Next::Match(path) => {
                    paths.push(self.result(&path));
                    continue;
                }
                Next::Read { item, probe } => {
                    let dir = self.reader.path(item);
                    let read = self.reader.read(&dir, item, probe)?;
                    (dir, read)
                }
            };
            match read {
                None => self.walk.skip(),
                // A link back to a directory the walk is inside
                Some((id, entries)) => {
                    if self.walk.supply(id, entries).is_err() && !self.reader.ignore {
                        return Err(walk::cycle_error(&dir));
                    }
                }
            }
        }
        debug_assert!(
            paths
                .windows(2)
                .all(|pair| Path::new(pair[0].as_str()) < Path::new(pair[1].as_str())),
            "glob results are out of order: {paths:?}"
        );
        Ok(paths)
    }
}
