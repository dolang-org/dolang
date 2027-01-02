//! The glob walk: [`crate::glob::walk`] driven by blocking reads, one
//! directory at a time where matches are wanted in order as they are found
//! ([`engine::in_order`]), and otherwise several at once.
//!
//! The walk holds no directory open between reads. Each directory is opened
//! by its path, so a name that is looked up needs no permission to list the
//! directory it is in.

use std::{
    collections::VecDeque,
    path::{MAIN_SEPARATOR, Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use super::{
    pool::{self, Pool},
    walk::{self, Bounds, Kind, WalkDir},
};
use crate::{
    error::{Error, ErrorKind, Result},
    file::FileId,
    glob::WalkOptions,
    glob::{
        Patterns,
        walk::{self as engine, Entry, Expanded, Fanout, Filter, Item, Matcher, Next, Probe, Walk},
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
        let dir = if item.through {
            WalkDir::open_through(path, self.bounds)
        } else {
            WalkDir::open(path, self.bounds)
        }?;
        let id = dir.id();
        let listed = dir.into_listing(self.bounds, self.ignore)?.into_iter();
        let entries = listed.filter_map(|entry| {
            // A name that isn't Unicode can't be in a path
            let name = entry.name.into_string().ok()?;
            Some(Entry {
                name,
                dir: entry.dir,
                hidden: !self.hidden && entry.hidden,
            })
        });
        Ok((Some(id), entries.collect()))
    }
}

/// One of the places a glob's patterns start.
struct Place {
    matcher: Arc<Matcher>,
    /// The directory the walk starts from.
    base: Arc<Path>,
    /// What each result starts with: the root of a rooted pattern.
    prefix: String,
}

/// The directory `item` names in the walk from `base`.
fn item_path(base: &Path, item: &Item) -> PathBuf {
    let mut path = base.to_path_buf();
    if !item.path.is_empty() {
        path.extend(item.path.split('/'));
    }
    path
}

impl Place {
    fn result(&self, path: String) -> path::PathBuf {
        // Most often there is nothing to put before the path or change in it
        let result = if self.prefix.is_empty() && MAIN_SEPARATOR == '/' {
            path
        } else {
            let separated = path
                .chars()
                .map(|c| if c == '/' { MAIN_SEPARATOR } else { c });
            self.prefix.chars().chain(separated).collect()
        };
        path::PathBuf::new(result, path::Kind::native()).expect("glob path is valid")
    }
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

/// Compiles `patterns` for a walk from `root`, into the places they start
/// from in the order of their results.
fn places(patterns: &Patterns, root: &Path, options: WalkOptions) -> Result<Vec<Place>> {
    let parts = engine::compile(patterns, options.hidden(), split_drive)
        .map_err(|err| Error::new(ErrorKind::InvalidInput, err.to_string()))?;
    let places = parts.into_iter().map(|part| {
        let (base, prefix) = if !part.prefix.is_empty() {
            let prefix = format!("{}{MAIN_SEPARATOR}", part.prefix);
            (PathBuf::from(&prefix), prefix)
        } else if part.rooted {
            (filesystem_root(root), MAIN_SEPARATOR.to_string())
        } else {
            (root.to_path_buf(), String::new())
        };
        Place {
            matcher: part.matcher,
            base: base.into(),
            prefix,
        }
    });
    Ok(places.collect())
}

fn reader(options: WalkOptions) -> Reader {
    Reader {
        bounds: Bounds {
            stop: options.stop(),
            follow: options.follow(),
        },
        ignore: options.ignore(),
        hidden: options.hidden(),
    }
}

/// The sequential walk from one place.
struct Part {
    walk: Walk,
    place: Place,
    /// Whether the root is still to be matched.
    root: bool,
}

/// A glob in progress, walked in order.
pub(super) struct GlobWalk {
    /// The walks still to finish, the one in progress first. Each one's
    /// matches are in order, and they aren't merged.
    parts: VecDeque<Part>,
    reader: Reader,
    /// How many more matches the walk is to find.
    remaining: usize,
}

impl GlobWalk {
    pub(super) fn new(patterns: &Patterns, root: &Path, options: WalkOptions) -> Result<Self> {
        let parts = places(patterns, root, options)?
            .into_iter()
            .map(|place| Part {
                root: place.matcher.matches_root(),
                walk: Walk::new(place.matcher.clone(), options.max_depth()),
                place,
            });
        Ok(Self {
            parts: parts.collect(),
            reader: reader(options),
            remaining: options.limit().unwrap_or(usize::MAX),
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
            if std::mem::take(&mut part.root) && std::fs::metadata(&part.place.base).is_ok() {
                paths.push(part.place.result(String::new()));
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
                    paths.push(part.place.result(path));
                    continue;
                }
                Next::Read { item, probe } => {
                    let dir = item_path(&part.place.base, item);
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

/// What a worker found in one directory.
struct Found {
    /// The directory, as [`Item::path`] gives it.
    path: String,
    expanded: Result<Expanded>,
}

/// Reads the directory `filter` is for, in the walk from `base`, and matches
/// what is there.
fn expand(reader: Reader, base: &Path, filter: Filter) -> Found {
    let item = filter.item();
    let path = item.path.clone();
    let dir = item_path(base, item);
    let expanded = match reader.read(&dir, item, filter.probe()) {
        Ok(None) => Ok(Expanded::default()),
        Ok(Some((id, entries))) => match filter.apply(id, entries) {
            Ok(expanded) => Ok(expanded),
            // A link back to a directory the walk is inside
            Err(_) if reader.ignore => Ok(Expanded::default()),
            Err(_) => Err(walk::cycle_error(&dir)),
        },
        Err(error) => Err(error),
    };
    Found { path, expanded }
}

/// The most directories one piece of work reads. Reading a small directory
/// costs about what handing it to another thread does, so they are handed
/// over several at a time once there are many waiting.
const WORK_DIRS: usize = 32;

/// The parallel walk from one place.
struct Spread {
    fanout: Fanout<Error>,
    place: Place,
    /// Whether the root is still to be matched.
    root: bool,
    /// Matches kept until the walk from this place ends, to sort them.
    held: Vec<String>,
}

/// A glob in progress, with several directories read at once. This is the
/// only place its state changes: workers read a directory, match what is in
/// it and send back the matches and the directories to read next.
pub(super) struct SpreadWalk {
    /// The walks still to finish, the one in progress first.
    parts: VecDeque<Spread>,
    pool: Pool<Vec<Found>>,
    reader: Reader,
    /// Whether the matches from each place are given sorted, once its walk
    /// ends, rather than as they are found.
    ordered: bool,
    /// How many more matches the walk is to find.
    remaining: usize,
}

impl SpreadWalk {
    pub(super) fn new(patterns: &Patterns, root: &Path, options: WalkOptions) -> Result<Self> {
        let ordered = !options.unordered();
        let parts = places(patterns, root, options)?
            .into_iter()
            .map(|place| Spread {
                root: place.matcher.matches_root(),
                fanout: Fanout::new(place.matcher.clone(), options.max_depth(), ordered),
                place,
                held: Vec::new(),
            });
        Ok(Self {
            parts: parts.collect(),
            pool: Pool::new(pool::default_limit()),
            reader: reader(options),
            ordered,
            remaining: options.limit().unwrap_or(usize::MAX),
        })
    }

    /// Gives out directories to read while there are some and room to read
    /// them.
    fn spawn(&mut self) {
        let Some(part) = self.parts.front_mut() else {
            return;
        };
        let reader = self.reader;
        while self.pool.has_room() {
            let size = (part.fanout.waiting() / self.pool.limit()).clamp(1, WORK_DIRS);
            let filters: Vec<_> = std::iter::from_fn(|| part.fanout.take())
                .take(size)
                .collect();
            if filters.is_empty() {
                break;
            }
            let base = part.place.base.clone();
            self.pool.spawn(move |cancel| {
                let found = filters
                    .into_iter()
                    .map_while(|filter| (!cancel.is_set()).then(|| expand(reader, &base, filter)));
                found.collect()
            });
        }
    }

    /// Walks on until it has matches to give or the walk is over.
    async fn next_batch(&mut self) -> Batch {
        let mut batch = Batch::default();
        while batch.paths.is_empty() && batch.error.is_none() && self.remaining > 0 {
            let Some(part) = self.parts.front_mut() else {
                break;
            };
            let mut matches = Vec::new();
            if std::mem::take(&mut part.root) && tokio::fs::metadata(&part.place.base).await.is_ok()
            {
                matches.push(String::new());
            }
            let ended = part.fanout.done();
            if ended {
                batch.error = part.fanout.finish();
            } else {
                self.spawn();
                let part = self.parts.front_mut().expect("the part is in progress");
                match self.pool.recv().await {
                    Some(Ok(found)) => {
                        for found in found {
                            matches.extend(part.fanout.give(&found.path, found.expanded));
                        }
                    }
                    Some(Err(error)) => batch.error = Some(error),
                    // Unreachable: a walk that isn't over has work running
                    None => batch.error = Some(Error::new(ErrorKind::Other, "glob walk stalled")),
                }
            }
            let part = self.parts.front_mut().expect("the part is in progress");
            if self.ordered {
                part.held.append(&mut matches);
                if ended {
                    matches = std::mem::take(&mut part.held);
                    engine::sort(&mut matches);
                }
            }
            matches.truncate(self.remaining);
            self.remaining -= matches.len();
            let results = matches.into_iter().map(|path| part.place.result(path));
            batch.paths.extend(results);
            if ended {
                self.parts.pop_front();
            }
        }
        if batch.error.is_some() || self.remaining == 0 {
            self.parts.clear();
        }
        if self.parts.is_empty() {
            self.pool.cancel();
            batch.done = true;
        }
        batch
    }

    /// Walks to the end and returns every match.
    pub(super) async fn collect(mut self) -> Result<Vec<path::PathBuf>> {
        let mut paths = Vec::new();
        loop {
            let mut batch = self.next_batch().await;
            if let Some(error) = batch.error {
                return Err(error);
            }
            paths.append(&mut batch.paths);
            if batch.done {
                return Ok(paths);
            }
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

/// The walk behind a [`GlobStream`]. Boxed to move in and out of a batch.
enum Source {
    Ordered(Box<GlobWalk>),
    Spread(Box<SpreadWalk>),
}

/// A glob that walks as its matches are taken, a batch ahead of them.
pub(crate) struct GlobStream {
    /// `None` once the walk is over.
    walk: Option<Source>,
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
    pub(super) fn ordered(walk: GlobWalk) -> Self {
        Self::new(Source::Ordered(Box::new(walk)))
    }

    pub(super) fn spread(walk: SpreadWalk) -> Self {
        Self::new(Source::Spread(Box::new(walk)))
    }

    fn new(source: Source) -> Self {
        Self {
            walk: Some(source),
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
            let (walk, batch) = match self.walk.take() {
                None => return Ok(None),
                Some(Source::Ordered(mut walk)) => tokio::task::spawn_blocking(move || {
                    let batch = walk.next_batch(BATCH_LIMIT, Some(Instant::now() + BATCH_TIME));
                    (Source::Ordered(walk), batch)
                })
                .await
                .map_err(|e| Error::new(ErrorKind::Other, e.to_string()))?,
                Some(Source::Spread(mut walk)) => {
                    let batch = walk.next_batch().await;
                    (Source::Spread(walk), batch)
                }
            };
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
