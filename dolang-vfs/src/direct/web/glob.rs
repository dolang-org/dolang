//! The glob walk: [`crate::glob::walk`] driven by directory handles, one
//! directory at a time where matches are wanted in order as they are found
//! ([`engine::in_order`]), and otherwise with several reads under way.

use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    pin::Pin,
};

use futures::stream::{FuturesUnordered, StreamExt};
use web_sys::FileSystemDirectoryHandle;

use super::opfs;
use crate::{
    error::{Error, ErrorKind, Result},
    glob::WalkOptions,
    glob::{
        Patterns,
        walk::{self as engine, Entry, Expanded, Fanout, Filter, Item, Next, Probe, Walk},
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

/// How the walk from one place is driven.
enum Driver {
    Ordered(Walk),
    Spread(Fanout<Error>),
}

/// The walk from one of the places a glob's patterns start.
struct Part {
    driver: Driver,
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
            .expect("glob path is valid")
    }
}

/// What one read of a spread walk found.
struct Found {
    /// The directory, as [`Item::path`] gives it.
    path: String,
    /// The directory, for opening those in it.
    dir: Option<FileSystemDirectoryHandle>,
    expanded: Result<Expanded>,
}

/// Reads the directory `filter` is for and matches what is there. `parent`
/// is the directory it is in, unless it is the one the walk starts from.
async fn expand(
    base: Vec<String>,
    parent: Option<FileSystemDirectoryHandle>,
    filter: Filter,
    ignore: bool,
) -> Found {
    let path = filter.item().path.clone();
    let name = path.rsplit('/').next().unwrap_or_default();
    let opened = match &parent {
        Some(parent) => opfs::child_dir(parent, name, false).await,
        None => opfs::dir(&base, false).await,
    };
    let entries = match &opened {
        Ok(dir) => read(dir, filter.probe(), ignore).await,
        Err(error) => Err(error.clone()),
    };
    let expanded = match entries {
        // Nothing identifies a directory, and nothing leads back to one, so
        // there is no cycle to find
        Ok(entries) => Ok(filter.apply(None, entries).unwrap_or_default()),
        // Not there, or removed since it was found
        Err(error) if ignore || missing(&error) => Ok(Expanded::default()),
        Err(error) => Err(error),
    };
    Found {
        path,
        dir: opened.ok(),
        expanded,
    }
}

/// The most directories a spread walk reads at once. The reads share one
/// thread, so more only helps while they wait on the browser.
const READS: usize = 8;

/// A glob that walks as its matches are taken. There are no links or mounts,
/// so `stop` and `follow` have nothing to act on.
pub(crate) struct GlobStream {
    /// The walks still to finish, the one in progress first. Their matches
    /// aren't merged.
    parts: VecDeque<Part>,
    /// The directories an ordered walk in progress is inside.
    dirs: Vec<FileSystemDirectoryHandle>,
    /// The reads of a spread walk in progress.
    reads: FuturesUnordered<Pin<Box<dyn Future<Output = Found>>>>,
    /// For each directory a spread walk is still to read, the one it is in.
    parents: HashMap<String, FileSystemDirectoryHandle>,
    /// Matches of a spread walk kept until it ends, to sort them.
    held: Vec<String>,
    /// Whether a spread walk's matches are sorted.
    ordered: bool,
    /// Matches found and not yet taken.
    found: VecDeque<path::PathBuf>,
    /// Raised once `found` is empty.
    error: Option<Error>,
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
    /// `eager` says that every match is wanted before any is used.
    pub(super) fn new(
        patterns: &Patterns,
        root: path::Path<'_>,
        options: WalkOptions,
        eager: bool,
    ) -> Result<Self> {
        let parts = engine::compile(patterns, options.hidden(), |_| None)
            .map_err(|err| Error::new(ErrorKind::InvalidInput, err.to_string()))?;
        let ordered = !options.unordered();
        let in_order = engine::in_order(options, eager);
        let parts = parts.into_iter().map(|part| {
            let (base, prefix) = if part.rooted {
                (Vec::new(), "/")
            } else {
                (opfs::names(root), "")
            };
            let root = part.matcher.matches_root();
            let driver = if in_order {
                Driver::Ordered(Walk::new(part.matcher, options.max_depth()))
            } else {
                Driver::Spread(Fanout::new(part.matcher, options.max_depth(), ordered))
            };
            Part {
                driver,
                base,
                prefix,
                root,
            }
        });
        Ok(Self {
            parts: parts.collect(),
            dirs: Vec::new(),
            reads: FuturesUnordered::new(),
            parents: HashMap::new(),
            held: Vec::new(),
            ordered,
            found: VecDeque::new(),
            error: None,
            ignore: options.ignore(),
            remaining: options.limit().unwrap_or(usize::MAX),
        })
    }

    /// Ends the walk. Nothing is returned afterward.
    pub(crate) fn close(&mut self) {
        self.remaining = 0;
        self.parts.clear();
        self.reads.clear();
        self.parents.clear();
    }

    /// Returns the next match, or `None` once the walk is over.
    pub(crate) async fn next(&mut self) -> Result<Option<path::PathBuf>> {
        loop {
            if self.remaining == 0 {
                return Ok(None);
            }
            if let Some(path) = self.found.pop_front() {
                self.remaining -= 1;
                return Ok(Some(path));
            }
            if let Some(error) = self.error.take() {
                self.close();
                return Err(error);
            }
            let Some(part) = self.parts.front_mut() else {
                return Ok(None);
            };
            if std::mem::take(&mut part.root) && opfs::entry(&part.base).await.is_ok() {
                match part.driver {
                    Driver::Spread(_) if self.ordered => self.held.push(String::new()),
                    _ => self.found.push_back(part.result("")),
                }
                continue;
            }
            let fanout = match &mut part.driver {
                Driver::Spread(fanout) => fanout,
                Driver::Ordered(walk) => {
                    let read = match walk.next() {
                        Next::Done => {
                            self.parts.pop_front();
                            self.dirs.clear();
                            continue;
                        }
                        Next::Match(path) => {
                            self.found.push_back(part.result(&path));
                            continue;
                        }
                        Next::Read { item, probe } => {
                            match open(&part.base, &mut self.dirs, item).await {
                                Ok(dir) => read(&dir, probe, self.ignore).await,
                                Err(error) => Err(error),
                            }
                        }
                    };
                    match read {
                        Ok(entries) => {
                            // Nothing identifies a directory, and nothing
                            // leads back to one, so no cycle is reported
                            let _ = walk.supply(None, entries);
                        }
                        // Not there, or removed since it was found
                        Err(error) if self.ignore || missing(&error) => walk.skip(),
                        Err(error) => self.error = Some(error),
                    }
                    continue;
                }
            };
            if fanout.done() {
                self.error = fanout.finish();
                self.reads.clear();
                self.parents.clear();
                let mut held = std::mem::take(&mut self.held);
                engine::sort(&mut held);
                self.found.extend(held.iter().map(|path| part.result(path)));
                self.parts.pop_front();
                continue;
            }
            while self.reads.len() < READS {
                let Some(filter) = fanout.take() else {
                    break;
                };
                let parent = self.parents.remove(&filter.item().path);
                let read = expand(part.base.clone(), parent, filter, self.ignore);
                self.reads.push(Box::pin(read));
            }
            let Some(found) = self.reads.next().await else {
                // Unreachable: a walk that isn't over has a read under way
                self.close();
                continue;
            };
            if let (Some(dir), Ok(expanded)) = (&found.dir, &found.expanded) {
                let children = expanded.children.iter();
                self.parents
                    .extend(children.map(|child| (child.path.clone(), dir.clone())));
            }
            let matches = fanout.give(&found.path, found.expanded);
            if self.ordered {
                self.held.extend(matches);
            } else {
                self.found
                    .extend(matches.iter().map(|path| part.result(path)));
            }
        }
    }
}
