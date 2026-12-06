//! The glob walk: [`crate::glob::walk`] driven by blocking reads.
//!
//! The walk holds no directory open between reads. Each directory is opened
//! by its path, so a name that is looked up needs no permission to list the
//! directory it is in.

use std::{
    collections::VecDeque,
    path::{MAIN_SEPARATOR, Path, PathBuf},
    time::{Duration, Instant},
};

use super::walk::{self, Bounds, Kind, WalkDir};
use crate::{
    GlobOptions,
    error::{Error, ErrorKind, Result},
    file::FileId,
    glob::{
        Patterns,
        walk::{self as engine, Entry, Item, Next, Probe, Walk},
    },
    path,
};

/// Reads directories for the walk.
#[derive(Clone, Copy)]
struct Reader {
    bounds: Bounds,
    ignore: bool,
    hidden: bool,
}

/// What was read from a directory, and what identifies it if it was opened.
type Listing = (Option<FileId>, Vec<Entry>);

impl Reader {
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

/// The walk from one of the places a glob's patterns start.
struct Part {
    walk: Walk,
    /// The directory the walk starts from.
    base: PathBuf,
    /// What each result starts with: the root of a rooted pattern.
    prefix: String,
    /// Whether the root is still to be matched.
    root: bool,
}

/// The directory `item` names in the walk from `base`.
fn item_path(base: &Path, item: &Item) -> PathBuf {
    let mut path = base.to_path_buf();
    if !item.path.is_empty() {
        path.extend(item.path.split('/'));
    }
    path
}

impl Part {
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
}

/// A glob in progress.
pub(super) struct GlobWalk {
    /// The walks still to finish, the one in progress first. Each one's
    /// matches are in order, and they aren't merged.
    parts: VecDeque<Part>,
    reader: Reader,
    /// How many more matches the walk is to find.
    remaining: usize,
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
    pub(super) fn new(patterns: &Patterns, root: &Path, options: GlobOptions) -> Result<Self> {
        let parts = engine::compile(patterns, options.hidden, split_drive)
            .map_err(|err| Error::new(ErrorKind::InvalidInput, err.to_string()))?;
        let parts = parts.into_iter().map(|part| {
            let (base, prefix) = if !part.prefix.is_empty() {
                let prefix = format!("{}{MAIN_SEPARATOR}", part.prefix);
                (PathBuf::from(&prefix), prefix)
            } else if part.rooted {
                (filesystem_root(root), MAIN_SEPARATOR.to_string())
            } else {
                (root.to_path_buf(), String::new())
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
            reader: Reader {
                bounds: Bounds {
                    stop: options.stop,
                    follow: options.follow,
                },
                ignore: options.ignore,
                hidden: options.hidden,
            },
            remaining: options.limit.unwrap_or(usize::MAX),
        })
    }

    /// Walks on until it has `limit` more matches, or has some and `deadline`
    /// has passed, or the walk is over.
    fn next_batch(&mut self, limit: usize, deadline: Option<Instant>) -> Batch {
        let mut batch = Batch::default();
        let paths = &mut batch.paths;
        let limit = limit.min(self.remaining);
        let reader = self.reader;
        // Where the matches of the part in progress start
        let mut from = 0;
        let ordered = |paths: &[path::PathBuf]| {
            debug_assert!(
                paths
                    .windows(2)
                    .all(|pair| Path::new(pair[0].as_str()) < Path::new(pair[1].as_str())),
                "glob results are out of order: {paths:?}"
            );
        };
        while paths.len() < limit {
            let Some(part) = self.parts.front_mut() else {
                break;
            };
            if std::mem::take(&mut part.root) && std::fs::metadata(&part.base).is_ok() {
                paths.push(part.result(""));
                continue;
            }
            let (dir, read) = match part.walk.next() {
                Next::Done => {
                    ordered(&paths[from..]);
                    from = paths.len();
                    self.parts.pop_front();
                    continue;
                }
                Next::Match(path) => {
                    paths.push(part.result(&path));
                    continue;
                }
                Next::Read { item, probe } => {
                    let dir = item_path(&part.base, item);
                    let read = reader.read(&dir, item, probe);
                    (dir, read)
                }
            };
            let supplied = match read {
                Ok(None) => {
                    part.walk.skip();
                    Ok(())
                }
                Ok(Some((id, entries))) => match part.walk.supply(id, entries) {
                    // A link back to a directory the walk is inside
                    Err(_) if !reader.ignore => Err(walk::cycle_error(&dir)),
                    _ => Ok(()),
                },
                Err(error) => Err(error),
            };
            if let Err(error) = supplied {
                batch.error = Some(error);
                self.parts.clear();
                break;
            }
            if !paths.is_empty() && deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                break;
            }
        }
        ordered(&paths[from..]);
        self.remaining -= paths.len();
        batch.done = self.parts.is_empty() || self.remaining == 0;
        batch
    }

    /// Walks to the end and returns every match, in order.
    pub(super) fn collect(mut self) -> Result<Vec<path::PathBuf>> {
        let batch = self.next_batch(usize::MAX, None);
        match batch.error {
            Some(error) => Err(error),
            None => Ok(batch.paths),
        }
    }
}

/// The matches of one stretch of a walk.
#[derive(Default)]
struct Batch {
    paths: Vec<path::PathBuf>,
    /// Whether the walk is over.
    done: bool,
    /// What ended the walk early. The matches found before it still count.
    error: Option<Error>,
}

/// The most matches one batch holds.
const BATCH_LIMIT: usize = 256;

/// How long a batch that has a match keeps walking for more.
const BATCH_TIME: Duration = Duration::from_millis(10);

/// A glob that walks as its matches are taken, a batch ahead of them.
pub(crate) struct GlobStream {
    /// `None` once the walk is over. Boxed to move in and out of a batch.
    walk: Option<Box<GlobWalk>>,
    found: VecDeque<path::PathBuf>,
    /// Raised once `found` is empty.
    error: Option<Error>,
}

impl std::fmt::Debug for GlobStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GlobStream").finish_non_exhaustive()
    }
}

impl GlobStream {
    pub(super) fn new(walk: GlobWalk) -> Self {
        Self {
            walk: Some(Box::new(walk)),
            found: VecDeque::new(),
            error: None,
        }
    }

    /// Returns the next match, or `None` once the walk is over.
    pub(crate) async fn next(&mut self) -> Result<Option<path::PathBuf>> {
        loop {
            if let Some(path) = self.found.pop_front() {
                return Ok(Some(path));
            }
            if let Some(error) = self.error.take() {
                return Err(error);
            }
            // Taken for the batch, so a call that is dropped while it waits
            // leaves a walk that is over
            let Some(mut walk) = self.walk.take() else {
                return Ok(None);
            };
            let (walk, batch) = tokio::task::spawn_blocking(move || {
                let batch = walk.next_batch(BATCH_LIMIT, Some(Instant::now() + BATCH_TIME));
                (walk, batch)
            })
            .await
            .map_err(|e| Error::new(ErrorKind::Other, e.to_string()))?;
            self.found.extend(batch.paths);
            self.error = batch.error;
            if !batch.done {
                self.walk = Some(walk);
            }
        }
    }

    /// Ends the walk. Nothing is returned afterward.
    pub(crate) fn close(&mut self) {
        self.walk = None;
        self.found.clear();
        self.error = None;
    }

    /// Returns a match that takes no walking to get.
    pub(crate) fn ready(&mut self) -> Option<path::PathBuf> {
        self.found.pop_front()
    }

    /// Whether `next` has nothing left to return, an error included.
    pub(crate) fn finished(&self) -> bool {
        self.walk.is_none() && self.found.is_empty() && self.error.is_none()
    }
}
