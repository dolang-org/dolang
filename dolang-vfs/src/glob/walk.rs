//! Walking a tree with a [`Glob`], without doing any I/O.
//!
//! A directory to expand is an [`Item`]. A [`Filter`] says what to read
//! from it, and takes the entries found there to say which match and which
//! to expand in turn. It owns what that needs, so items can be expanded in
//! any order, or several at once on other threads.
//!
//! [`Walk`] is the sequential driver's state: it asks for one directory at
//! a time and yields matches in order, parents before children and siblings
//! by name. [`Fanout`] is the state of a walk that expands several
//! directories at once and yields matches as they are found. Either way the
//! caller does the reading, blocking or async.

use std::{cmp::Ordering, sync::Arc};

use super::{Glob, Options, PatternError, Patterns, Positions, Resolved};
use crate::{file::FileId, glob::WalkOptions};

/// What a walk matches: the paths `include` matches, but for those `exclude`
/// matches and what is beneath them.
pub(crate) struct Matcher {
    include: Glob,
    exclude: Option<Glob>,
}

impl Matcher {
    fn excludes_root(&self) -> bool {
        let exclude = self.exclude.as_ref();
        exclude.is_some_and(|exclude| exclude.matches_root(&exclude.start()))
    }

    /// Whether the root of the walk itself matches.
    pub(crate) fn matches_root(&self) -> bool {
        self.include.matches_root(&self.include.start()) && !self.excludes_root()
    }
}

/// The patterns of a glob that start from one place.
pub(crate) struct Part {
    /// What comes before the patterns' root: a drive, or nothing.
    pub(crate) prefix: String,
    /// Whether the patterns start with `/`.
    pub(crate) rooted: bool,
    pub(crate) matcher: Arc<Matcher>,
}

/// One pattern, placed by where it starts.
struct Placed<'a> {
    /// Its index in the list it is from.
    index: usize,
    whole: &'a str,
    prefix: &'a str,
    rest: &'a str,
    rooted: bool,
}

impl Placed<'_> {
    /// Orders the places as their results are ordered.
    fn key(&self) -> (bool, bool, String) {
        let relative = self.prefix.is_empty() && !self.rooted;
        let bare = self.prefix.is_empty();
        (relative, bare, self.prefix.to_ascii_uppercase())
    }

    fn error(&self, mut error: PatternError) -> PatternError {
        error.pattern = self.whole.to_owned();
        error.index = self.index;
        error.offset += self.prefix.len();
        error
    }
}

fn place<'a>(
    patterns: &'a [String],
    split: fn(&str) -> Option<(&str, &str)>,
) -> Result<Vec<Placed<'a>>, PatternError> {
    let placed = patterns.iter().enumerate().map(|(index, whole)| {
        let (prefix, rest) = split(whole).unwrap_or(("", whole));
        let mut placed = Placed {
            index,
            whole,
            prefix,
            rest,
            rooted: false,
        };
        match super::rooted(rest) {
            Ok(rooted) => placed.rooted = rooted,
            Err((kind, offset)) => {
                return Err(placed.error(PatternError {
                    pattern: String::new(),
                    index,
                    offset,
                    kind,
                }));
            }
        }
        Ok(placed)
    });
    placed.collect()
}

fn compile_group(group: &[&Placed<'_>], options: Options) -> Result<Glob, PatternError> {
    let patterns: Vec<_> = group.iter().map(|placed| placed.rest).collect();
    Glob::new(&patterns, options).map_err(|error| group[error.index].error(error))
}

/// Compiles `patterns` into one [`Part`] for each place its patterns start
/// from, in the order of their results: drives, the root, then relative
/// patterns. `split` takes a drive from the start of a pattern.
pub(crate) fn compile(
    patterns: &Patterns,
    hidden: bool,
    split: fn(&str) -> Option<(&str, &str)>,
) -> Result<Vec<Part>, PatternError> {
    let include = place(&patterns.include, split)?;
    let exclude = place(&patterns.exclude, split)?;
    // An exclude pattern matches hidden entries
    let excluding = Options { hidden: true };
    // One that starts where nothing is searched still has to be valid
    let all: Vec<_> = exclude.iter().collect();
    for placed in &all {
        compile_group(std::slice::from_ref(placed), excluding)?;
    }
    let mut keys: Vec<_> = include.iter().map(Placed::key).collect();
    keys.sort_unstable();
    keys.dedup();
    let parts = keys.into_iter().map(|key| {
        let within = |placed: &&Placed<'_>| placed.key() == key;
        let included: Vec<_> = include.iter().filter(within).collect();
        let excluded: Vec<_> = exclude.iter().filter(within).collect();
        Ok(Part {
            prefix: included[0].prefix.to_owned(),
            rooted: included[0].rooted,
            matcher: Arc::new(Matcher {
                include: compile_group(&included, Options { hidden })?,
                exclude: match excluded.is_empty() {
                    true => None,
                    false => Some(compile_group(&excluded, excluding)?),
                },
            }),
        })
    });
    parts.collect()
}

/// The directories an [`Item`] is inside, for finding a link that leads
/// back to one of them. Children share their parent's list.
#[derive(Clone, Default)]
pub(crate) struct Chain(Option<Arc<Link>>);

struct Link {
    id: FileId,
    parent: Chain,
}

impl Chain {
    fn contains(&self, id: FileId) -> bool {
        let mut at = self;
        while let Some(link) = &at.0 {
            if link.id == id {
                return true;
            }
            at = &link.parent;
        }
        false
    }

    fn push(&self, id: FileId) -> Self {
        Self(Some(Arc::new(Link {
            id,
            parent: self.clone(),
        })))
    }
}

/// A directory to expand. It owns all that expanding it needs.
pub(crate) struct Item {
    /// Relative to the root of the walk, with `/` between components; empty
    /// at the root.
    pub(crate) path: String,
    pub(crate) at: Positions,
    /// The number of components in `path`.
    pub(crate) depth: usize,
    /// Whether only leading literal components lead here. Such a directory
    /// is reached through links, whatever the walk stops at.
    pub(crate) through: bool,
    /// Where the directory is among the patterns that exclude, while any
    /// of them can still match beneath it.
    not: Option<Positions>,
    ancestors: Chain,
}

impl Item {
    /// The root of a walk.
    pub(crate) fn root(matcher: &Matcher) -> Self {
        let exclude = matcher.exclude.as_ref();
        Self {
            path: String::new(),
            at: matcher.include.start(),
            depth: 0,
            through: true,
            not: exclude.map(Glob::start).filter(|start| !start.is_empty()),
            ancestors: Chain::default(),
        }
    }

    /// Records that the directory is `id`, once it is open.
    pub(crate) fn enter(&mut self, id: FileId) -> Result<(), Cycle> {
        if self.ancestors.contains(id) {
            return Err(Cycle);
        }
        self.ancestors = self.ancestors.push(id);
        Ok(())
    }
}

/// A directory that is one of its own ancestors.
#[derive(Debug)]
pub(crate) struct Cycle;

/// What to read from a directory.
pub(crate) enum Probe<'a> {
    /// All its entries.
    List,
    /// The entries with these names, which are sorted.
    Lookup(Vec<&'a str>),
}

/// An entry found in a directory.
pub(crate) struct Entry {
    pub(crate) name: String,
    /// Whether the walk may descend into it.
    pub(crate) dir: bool,
    /// Whether it is hidden by something other than its name.
    pub(crate) hidden: bool,
}

#[derive(Default)]
struct Outcome {
    /// The entry's path, as [`Item::path`] gives it, if it matches.
    matched: Option<String>,
    descend: Option<Item>,
}

pub(crate) fn plan<'a>(matcher: &'a Matcher, item: &Item) -> Probe<'a> {
    match matcher.include.literals(&item.at) {
        Some(names) => Probe::Lookup(names),
        None => Probe::List,
    }
}

/// Whether a glob is walked one directory at a time, with a [`Walk`], so
/// that its matches come in order as they are found. Otherwise a [`Fanout`]
/// finds them. `eager` says that all of them are wanted before any is used,
/// which leaves sorting them to the end.
pub(crate) fn in_order(options: WalkOptions, eager: bool) -> bool {
    !options.unordered() && (!eager || options.limit().is_some())
}

/// The directory a walk reads first, if it reads any.
fn first(matcher: &Matcher, max_depth: Option<usize>) -> Option<Item> {
    let root = Item::root(matcher);
    let read = !root.at.is_empty() && max_depth != Some(0) && !matcher.excludes_root();
    read.then_some(root)
}

/// Orders two paths, as [`Item::path`] gives them, as a sequential walk
/// reaches them: parents before children and siblings by name.
pub(crate) fn order(a: &str, b: &str) -> Ordering {
    // As comparing component by component, in one pass: where the paths
    // part, the one whose component ends there comes first
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let same = a.iter().zip(b).take_while(|(a, b)| a == b).count();
    let rank = |byte: Option<&u8>| byte.map(|byte| if *byte == b'/' { 0 } else { *byte });
    rank(a.get(same)).cmp(&rank(b.get(same)))
}

/// Sorts paths, as [`Item::path`] gives them, into the order [`order`]
/// gives.
pub(crate) fn sort(paths: &mut Vec<String>) {
    // With the separator as the lowest byte, which no name holds, the order
    // is that of the bytes, and comparing those is much the fastest
    let swap = |paths: &mut Vec<String>, from: u8, to: u8| {
        let swapped = std::mem::take(paths).into_iter().map(|path| {
            let mut bytes = path.into_bytes();
            for byte in &mut bytes {
                if *byte == from {
                    *byte = to;
                }
            }
            String::from_utf8(bytes).expect("an ASCII byte replaced another")
        });
        *paths = swapped.collect();
    };
    swap(paths, b'/', 0);
    paths.sort_unstable();
    swap(paths, 0, b'/');
}

/// An [`Item`] with what matching its entries needs, resolved ahead so that
/// matching shares nothing that is locked. It can be sent to where the
/// directory is read.
pub(crate) struct Filter {
    matcher: Arc<Matcher>,
    item: Item,
    include: Resolved,
    exclude: Option<Resolved>,
    /// Whether the entries are looked up by name.
    lookup: bool,
    max_depth: Option<usize>,
}

/// What is found in a directory.
#[derive(Default)]
pub(crate) struct Expanded {
    /// The paths that match, as [`Item::path`] gives them, in no order.
    pub(crate) matches: Vec<String>,
    /// The directories to expand in turn.
    pub(crate) children: Vec<Item>,
}

impl Filter {
    fn new(matcher: &Arc<Matcher>, item: Item, max_depth: Option<usize>) -> Self {
        let exclude = match (&matcher.exclude, &item.not) {
            (Some(exclude), Some(at)) => Some(exclude.resolve(at)),
            _ => None,
        };
        Self {
            include: matcher.include.resolve(&item.at),
            exclude,
            lookup: matcher.include.literals(&item.at).is_some(),
            matcher: matcher.clone(),
            item,
            max_depth,
        }
    }

    pub(crate) fn item(&self) -> &Item {
        &self.item
    }

    /// What to read from the directory.
    pub(crate) fn probe(&self) -> Probe<'_> {
        plan(&self.matcher, &self.item)
    }

    /// Matches `entry`, found in the directory. An entry `max_depth`
    /// components below the root can match, but isn't descended into. An
    /// entry that is excluded doesn't match, and neither does anything
    /// beneath it.
    fn test(&self, entry: &Entry) -> Outcome {
        let item = &self.item;
        let not = match (&self.matcher.exclude, &self.exclude) {
            (Some(exclude), Some(at)) => {
                let step = exclude.step_from(at, &entry.name, false);
                if step.matched {
                    return Outcome::default();
                }
                (!step.below.is_empty()).then_some(step.below)
            }
            _ => None,
        };
        let include = &self.matcher.include;
        let step = include.step_from(&self.include, &entry.name, entry.hidden);
        let depth = item.depth + 1;
        let descend =
            entry.dir && !step.below.is_empty() && self.max_depth.is_none_or(|max| depth < max);
        if !step.matched && !descend {
            // Most entries: nothing to build a path for
            return Outcome::default();
        }
        let path = if item.path.is_empty() {
            entry.name.clone()
        } else {
            format!("{}/{}", item.path, entry.name)
        };
        Outcome {
            matched: step.matched.then(|| path.clone()),
            descend: descend.then(|| Item {
                path,
                at: step.below,
                depth,
                through: item.through && self.lookup,
                not,
                ancestors: item.ancestors.clone(),
            }),
        }
    }

    /// Takes the entries read from the directory, and what identifies it if
    /// it was opened. A directory that is one of its own ancestors holds
    /// nothing.
    pub(crate) fn apply(
        mut self,
        id: Option<FileId>,
        entries: Vec<Entry>,
    ) -> Result<Expanded, Cycle> {
        if let Some(id) = id {
            self.item.enter(id)?;
        }
        let mut expanded = Expanded::default();
        for entry in &entries {
            let outcome = self.test(entry);
            expanded.children.extend(outcome.descend);
            expanded.matches.extend(outcome.matched);
        }
        Ok(expanded)
    }
}

struct Frame {
    filter: Filter,
    entries: std::vec::IntoIter<Entry>,
}

/// What a [`Walk`] does next.
pub(crate) enum Next<'a> {
    /// Read `item` as `probe` says, then call [`Walk::supply`] or
    /// [`Walk::skip`].
    Read {
        item: &'a Item,
        probe: Probe<'a>,
    },
    /// A path that matches, as [`Item::path`] gives it.
    Match(String),
    Done,
}

/// A sequential, depth-first walk. The root itself is the caller's to
/// match, with [`Matcher::matches_root`].
pub(crate) struct Walk {
    matcher: Arc<Matcher>,
    max_depth: Option<usize>,
    /// The directory the caller is to read.
    reading: Option<Item>,
    stack: Vec<Frame>,
}

impl Walk {
    pub(crate) fn new(matcher: Arc<Matcher>, max_depth: Option<usize>) -> Self {
        Self {
            reading: first(&matcher, max_depth),
            matcher,
            max_depth,
            stack: Vec::new(),
        }
    }

    pub(crate) fn next(&mut self) -> Next<'_> {
        if self.reading.is_none()
            && let Some(path) = self.forward()
        {
            return Next::Match(path);
        }
        match &self.reading {
            Some(item) => Next::Read {
                item,
                probe: plan(&self.matcher, item),
            },
            None => Next::Done,
        }
    }

    /// Takes entries until one matches or is to be read.
    fn forward(&mut self) -> Option<String> {
        while let Some(frame) = self.stack.last_mut() {
            let Some(entry) = frame.entries.next() else {
                self.stack.pop();
                continue;
            };
            let outcome = frame.filter.test(&entry);
            self.reading = outcome.descend;
            if outcome.matched.is_some() {
                return outcome.matched;
            }
            if self.reading.is_some() {
                break;
            }
        }
        None
    }

    /// Gives the entries read from the directory [`next`](Self::next) asked
    /// for, and what identifies the directory, if it was opened. A cycle
    /// leaves the directory out, as [`skip`](Self::skip) does.
    pub(crate) fn supply(
        &mut self,
        id: Option<FileId>,
        mut entries: Vec<Entry>,
    ) -> Result<(), Cycle> {
        let Some(mut item) = self.reading.take() else {
            return Ok(());
        };
        if let Some(id) = id {
            item.enter(id)?;
        }
        entries.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        self.stack.push(Frame {
            filter: Filter::new(&self.matcher, item, self.max_depth),
            entries: entries.into_iter(),
        });
        Ok(())
    }

    /// Leaves out the directory [`next`](Self::next) asked for.
    pub(crate) fn skip(&mut self) {
        self.reading = None;
    }
}

/// A walk that expands several directories at once, in no order. It holds
/// the directories still to expand and hands them out as [`Filter`]s; the
/// caller reads each one, wherever it likes, and gives back what
/// [`Filter::apply`] found. The root itself is the caller's to match, with
/// [`Matcher::matches_root`].
pub(crate) struct Fanout<E> {
    matcher: Arc<Matcher>,
    max_depth: Option<usize>,
    frontier: Vec<Item>,
    /// How many directories are handed out and not given back.
    out: usize,
    /// Whether the error to end with is the one a sequential walk would
    /// meet first, not the first one given.
    ordered: bool,
    /// The error to end with, and the directory it is from.
    failed: Option<(String, E)>,
}

impl<E> Fanout<E> {
    pub(crate) fn new(matcher: Arc<Matcher>, max_depth: Option<usize>, ordered: bool) -> Self {
        Self {
            frontier: first(&matcher, max_depth).into_iter().collect(),
            matcher,
            max_depth,
            out: 0,
            ordered,
            failed: None,
        }
    }

    /// Whether a directory at `path` still counts, given the error so far.
    /// A sequential walk never reaches what comes after its first error.
    fn counts(&self, path: &str) -> bool {
        match &self.failed {
            None => true,
            Some((failed, _)) => self.ordered && order(path, failed) == Ordering::Less,
        }
    }

    /// How many directories are waiting to be handed out.
    pub(crate) fn waiting(&self) -> usize {
        self.frontier.len()
    }

    /// Hands out a directory to expand. Each one is to be given back.
    pub(crate) fn take(&mut self) -> Option<Filter> {
        let item = self.frontier.pop()?;
        self.out += 1;
        Some(Filter::new(&self.matcher, item, self.max_depth))
    }

    /// Gives back what was found in the directory at `path`, and returns
    /// the paths that match.
    pub(crate) fn give(&mut self, path: &str, found: Result<Expanded, E>) -> Vec<String> {
        self.out -= 1;
        match found {
            Ok(expanded) => {
                let children = expanded.children.into_iter();
                let children: Vec<_> = children.filter(|item| self.counts(&item.path)).collect();
                self.frontier.extend(children);
                expanded.matches
            }
            Err(error) => {
                if self.counts(path) {
                    self.failed = Some((path.to_owned(), error));
                    let frontier = std::mem::take(&mut self.frontier);
                    let kept = frontier.into_iter().filter(|item| self.counts(&item.path));
                    self.frontier = kept.collect();
                }
                Vec::new()
            }
        }
    }

    /// Whether the walk is over: nothing is left to expand, or what is
    /// still handed out can no longer change how the walk ends.
    pub(crate) fn done(&self) -> bool {
        match self.failed {
            Some(_) if !self.ordered => true,
            _ => self.frontier.is_empty() && self.out == 0,
        }
    }

    /// The error the walk ends with, once it is [`done`](Self::done).
    pub(crate) fn finish(&mut self) -> Option<E> {
        self.failed.take().map(|(_, error)| error)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use std::sync::Arc;

    use super::{
        Entry, Expanded, Fanout, Filter, Matcher, Next, Probe, Walk, compile, order, sort,
    };
    use crate::{file::FileId, glob::Patterns};

    #[derive(Default)]
    struct Dir {
        children: BTreeMap<&'static str, Dir>,
        file: bool,
        hidden: bool,
        /// Stands in for another directory, as a link to it would.
        alias: Option<u64>,
    }

    /// Builds a tree from paths. A path ending in `/` is a directory, and
    /// one starting with `~` has its last component hidden.
    fn tree(paths: &[&'static str]) -> Dir {
        let mut root = Dir::default();
        for path in paths {
            let (hidden, path) = match path.strip_prefix('~') {
                Some(path) => (true, path),
                None => (false, *path),
            };
            let (file, path) = match path.strip_suffix('/') {
                Some(path) => (false, path),
                None => (true, path),
            };
            let mut at = &mut root;
            for name in path.split('/') {
                at = at.children.entry(name).or_default();
            }
            at.file = file;
            at.hidden = hidden;
        }
        root
    }

    #[derive(Default, Debug, PartialEq)]
    struct Run {
        matches: Vec<String>,
        listed: Vec<String>,
        looked: Vec<String>,
        cycles: Vec<String>,
    }

    fn find<'a>(root: &'a Dir, path: &str) -> &'a Dir {
        path.split('/')
            .filter(|name| !name.is_empty())
            .fold(root, |dir, name| &dir.children[name])
    }

    fn run_with(root: &Dir, patterns: &[&str], hidden: bool, max_depth: Option<usize>) -> Run {
        run_until(root, patterns, hidden, max_depth, usize::MAX)
    }

    fn run_until(
        root: &Dir,
        patterns: &[&str],
        hidden: bool,
        max_depth: Option<usize>,
        take: usize,
    ) -> Run {
        run_all(root, patterns, &[], hidden, max_depth, take)
    }

    fn run_without(root: &Dir, patterns: &[&str], exclude: &[&str]) -> Run {
        run_all(root, patterns, exclude, false, None, usize::MAX)
    }

    /// Runs a walk until it is over or has found `take` matches.
    fn run_all(
        root: &Dir,
        patterns: &[&str],
        exclude: &[&str],
        hidden: bool,
        max_depth: Option<usize>,
        take: usize,
    ) -> Run {
        let owned = |patterns: &[&str]| patterns.iter().map(|s| (*s).to_owned()).collect();
        let patterns = Patterns {
            include: owned(patterns),
            exclude: owned(exclude),
        };
        let mut parts = compile(&patterns, hidden, |_| None).unwrap();
        let part = parts.pop().unwrap();
        assert!(parts.is_empty());
        let mut run = Run::default();
        let mut walk = Walk::new(part.matcher, max_depth);
        let entry = |name: &str, dir: &Dir| Entry {
            name: name.to_owned(),
            dir: !dir.file,
            hidden: dir.hidden && !hidden,
        };
        loop {
            let (path, entries) = match walk.next() {
                Next::Done => break,
                Next::Match(path) => {
                    run.matches.push(path);
                    if run.matches.len() == take {
                        break;
                    }
                    continue;
                }
                Next::Read { item, probe } => {
                    let dir = find(root, &item.path);
                    let entries = match probe {
                        Probe::List => {
                            run.listed.push(item.path.clone());
                            dir.children
                                .iter()
                                .map(|(name, dir)| entry(name, dir))
                                .collect::<Vec<_>>()
                        }
                        Probe::Lookup(names) => names
                            .into_iter()
                            .filter_map(|name| {
                                run.looked.push(format!("{}/{name}", item.path));
                                dir.children.get(name).map(|dir| entry(name, dir))
                            })
                            .collect(),
                    };
                    (item.path.clone(), entries)
                }
            };
            let dir = find(root, &path);
            // A directory is identified by its address, unless it stands in
            // for another
            let index = dir.alias.unwrap_or(std::ptr::from_ref(dir) as u64);
            if walk
                .supply(Some(FileId { volume: 0, index }), entries)
                .is_err()
            {
                run.cycles.push(path);
            }
        }
        run
    }

    fn run(root: &Dir, patterns: &[&str]) -> Run {
        run_with(root, patterns, false, None)
    }

    #[test]
    fn literals_are_looked_up() {
        let root = tree(&["a/x/b/c", "a/y/b/d", "a/z", "other/x/b/c"]);
        let run = run(&root, &["a/*/b/c"]);
        assert_eq!(run.matches, ["a/x/b/c"]);
        assert_eq!(run.listed, ["a"]);
        assert_eq!(run.looked, ["/a", "a/x/b", "a/x/b/c", "a/y/b", "a/y/b/c"]);
    }

    #[test]
    fn literal_patterns_only_look_up() {
        let root = tree(&["a/b/c", "a/d"]);
        let found = run(&root, &["a/b/c"]);
        assert_eq!(found.matches, ["a/b/c"]);
        assert!(found.listed.is_empty());
        assert_eq!(found.looked, ["/a", "a/b", "a/b/c"]);
        // Through a file, or past a missing name, there is nothing
        assert!(run(&root, &["a/d/e"]).matches.is_empty());
        assert!(run(&root, &["a/x/c"]).matches.is_empty());
    }

    #[test]
    fn globstar_lists_each_directory_once() {
        let root = tree(&["a/a/f", "a/b/", "c/a/g", "c/d"]);
        let run = run(&root, &["**/a/**"]);
        assert_eq!(run.matches, ["a", "a/a", "a/a/f", "a/b", "c/a", "c/a/g"]);
        assert_eq!(run.listed, ["", "a", "a/a", "a/b", "c", "c/a"]);
        assert!(run.looked.is_empty());
    }

    #[test]
    fn a_walk_that_stops_reads_no_further() {
        let root = tree(&["a/f", "a/sub/f", "b/f", "c/f"]);
        let all = run(&root, &["**/f"]);
        assert_eq!(all.matches, ["a/f", "a/sub/f", "b/f", "c/f"]);
        assert_eq!(all.listed, ["", "a", "a/sub", "b", "c"]);

        let first = run_until(&root, &["**/f"], false, None, 1);
        assert_eq!(first.matches, ["a/f"]);
        assert_eq!(first.listed, ["", "a"]);
        let second = run_until(&root, &["**/f"], false, None, 2);
        assert_eq!(second.matches, ["a/f", "a/sub/f"]);
        assert_eq!(second.listed, ["", "a", "a/sub"]);
    }

    #[test]
    fn pattern_sets_read_only_what_they_name() {
        let root = tree(&["a/one.txt", "a/two.rs", "b/three.rs", "c/four.txt"]);
        let run = run(&root, &["a/*.txt", "b/*.rs"]);
        assert_eq!(run.matches, ["a/one.txt", "b/three.rs"]);
        assert_eq!(run.listed, ["a", "b"]);
        assert_eq!(run.looked, ["/a", "/b"]);
    }

    #[test]
    fn patterns_share_a_directory() {
        let root = tree(&["src/a.c", "src/a.h", "src/b.c", "doc/x"]);
        let found = run(&root, &["src/*.c", "src/a.*"]);
        assert_eq!(found.matches, ["src/a.c", "src/a.h", "src/b.c"]);
        assert_eq!(found.listed, ["src"]);
        assert_eq!(found.looked, ["/src"]);

        let found = run(&root, &["**/*.c", "src/*", "*/a.h"]);
        assert_eq!(found.matches, ["src/a.c", "src/a.h", "src/b.c"]);
        assert_eq!(found.listed, ["", "doc", "src"]);
    }

    #[test]
    fn excluded_directories_are_not_read() {
        let root = tree(&[
            "src/main.rs",
            "target/debug/x.rs",
            "sub/target/y.rs",
            "sub/lib.rs",
        ]);
        let found = run_without(&root, &["**/*.rs"], &["**/target"]);
        assert_eq!(found.matches, ["src/main.rs", "sub/lib.rs"]);
        assert_eq!(found.listed, ["", "src", "sub"]);
        // Only where the pattern says
        let found = run_without(&root, &["**/*.rs"], &["target"]);
        assert_eq!(
            found.matches,
            ["src/main.rs", "sub/lib.rs", "sub/target/y.rs"]
        );
        assert_eq!(found.listed, ["", "src", "sub", "sub/target"]);
        // A file is left out as itself
        let found = run_without(&root, &["**/*.rs"], &["s*/lib.rs", "nothing/**"]);
        assert_eq!(
            found.matches,
            ["src/main.rs", "sub/target/y.rs", "target/debug/x.rs"]
        );
    }

    #[test]
    fn excluded_names_are_not_looked_beneath() {
        let root = tree(&["a/b/c", "a/d/c"]);
        let found = run_without(&root, &["a/b/c", "a/d/c"], &["a/b"]);
        assert_eq!(found.matches, ["a/d/c"]);
        assert!(found.listed.is_empty());
        assert_eq!(found.looked, ["/a", "a/b", "a/d", "a/d/c"]);
    }

    #[test]
    fn exclusions_match_hidden_entries() {
        let root = tree(&[".git/x.bak", ".git/config", "src/y.bak", "src/z"]);
        let found = run_without(&root, &[".git/*", "src/*"], &["**/*.bak"]);
        assert_eq!(found.matches, [".git/config", "src/z"]);
        assert!(
            run_without(&root, &[".git/config"], &["*"])
                .matches
                .is_empty()
        );
    }

    #[test]
    fn an_excluded_root_holds_nothing() {
        let root = tree(&["a/b"]);
        let found = run_without(&root, &["**"], &["**"]);
        assert_eq!(found, Run::default());
        let patterns = |exclude: &[&str]| Patterns {
            include: vec!["**".to_owned()],
            exclude: exclude.iter().map(|s| (*s).to_owned()).collect(),
        };
        let root_matches = |exclude: &[&str]| {
            let parts = compile(&patterns(exclude), false, |_| None).unwrap();
            parts[0].matcher.matches_root()
        };
        assert!(root_matches(&[]));
        assert!(root_matches(&["a"]));
        assert!(!root_matches(&["**"]));
    }

    #[test]
    fn patterns_are_compiled_by_where_they_start() {
        let patterns = |include: &[&str], exclude: &[&str]| {
            let owned = |patterns: &[&str]| patterns.iter().map(|s| (*s).to_owned()).collect();
            Patterns {
                include: owned(include),
                exclude: owned(exclude),
            }
        };
        fn drive(pattern: &str) -> Option<(&str, &str)> {
            pattern.starts_with("C:/").then(|| pattern.split_at(2))
        }
        let places = |include: &[&str], exclude: &[&str]| {
            compile(&patterns(include, exclude), false, drive).map(|parts| {
                parts
                    .into_iter()
                    .map(|part| (part.prefix, part.rooted, part.matcher.exclude.is_some()))
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(places(&[], &["x"]).unwrap(), []);
        assert_eq!(
            places(&["y", "/x", "C:/w", "/z", "{a,b}/c"], &["/q"]).unwrap(),
            [
                ("C:".to_owned(), true, false),
                (String::new(), true, true),
                (String::new(), false, false)
            ]
        );
        // An exclusion is checked wherever it starts
        let error = places(&["y"], &["C:/a/**b"]).unwrap_err();
        assert_eq!((error.pattern.as_str(), error.index), ("C:/a/**b", 0));
        assert_eq!(error.offset, 6);
        let error = places(&["y", "a/[", "/z"], &[]).unwrap_err();
        assert_eq!((error.pattern.as_str(), error.index), ("a/[", 1));
        assert!(places(&["{/a,b}"], &[]).is_err());
    }

    #[test]
    fn matches_are_ordered_as_paths() {
        let root = tree(&["a/b", "a.b", "a0", "B"]);
        assert_eq!(run(&root, &["**"]).matches, ["B", "a", "a/b", "a.b", "a0"]);
    }

    #[test]
    fn max_depth_counts_from_the_root() {
        let root = tree(&["one.txt", "a/two.txt", "a/b/three.txt"]);
        let at = |depth| run_with(&root, &["**/*.txt"], false, Some(depth));
        assert!(at(0).matches.is_empty());
        assert!(at(0).listed.is_empty());
        assert_eq!(at(1).matches, ["one.txt"]);
        assert_eq!(at(1).listed, [""]);
        assert_eq!(at(2).matches, ["a/two.txt", "one.txt"]);
        // The literal `a` counts like any other component
        let run = run_with(&root, &["a/**"], false, Some(2));
        assert_eq!(run.matches, ["a", "a/b", "a/two.txt"]);
    }

    #[test]
    fn hidden_entries_need_naming() {
        let root = tree(&[
            "~secret/",
            "secret/in",
            ".dot/in",
            "plain/in",
            "~plain/gone",
        ]);
        assert_eq!(run(&root, &["**"]).matches, ["plain", "plain/in"]);
        assert_eq!(run(&root, &["secret/*"]).matches, ["secret/in"]);
        assert_eq!(run(&root, &[".dot/*"]).matches, [".dot/in"]);
        // A literal elsewhere in the set makes the directory listed, and
        // still finds the hidden entry
        assert_eq!(
            run(&root, &["secret/in", "*/in"]).matches,
            ["plain/in", "secret/in"]
        );
        assert_eq!(
            run_with(&root, &["*/*"], true, None).matches,
            [".dot/in", "plain/gone", "plain/in", "secret/in"]
        );
    }

    #[test]
    fn cycles_are_reported_once() {
        let mut root = tree(&["a/b/", "a/f"]);
        let a = std::ptr::from_ref(&root.children["a"]) as u64;
        let back = root.children.get_mut("a").unwrap().children.get_mut("b");
        back.unwrap().alias = Some(a);
        let run = run(&root, &["**"]);
        assert_eq!(run.matches, ["a", "a/b", "a/f"]);
        assert_eq!(run.cycles, ["a/b"]);
    }

    /// Repeatable choices.
    struct Choices(u64);

    impl Choices {
        fn below(&mut self, bound: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % bound as u64) as usize
        }
    }

    /// Names that sort differently as strings than as path components, and
    /// that the patterns below tell apart.
    const NAMES: [&str; 8] = ["a", "b", "c", "a-b", "a.rs", "b.rs", ".h", "a!"];

    fn random_tree(choices: &mut Choices, depth: usize, paths: &mut Vec<String>, at: &str) -> Dir {
        let mut dir = Dir::default();
        for name in NAMES {
            if choices.below(3) != 0 {
                continue;
            }
            let path = format!("{at}{name}");
            let child = if depth > 0 && choices.below(2) == 0 {
                paths.push(path.clone());
                random_tree(choices, depth - 1, paths, &format!("{path}/"))
            } else {
                Dir {
                    file: true,
                    ..Dir::default()
                }
            };
            dir.children.insert(name, child);
        }
        dir.hidden = choices.below(8) == 0;
        dir
    }

    fn read(root: &Dir, path: &str, probe: Probe<'_>, hidden: bool) -> (FileId, Vec<Entry>) {
        let dir = find(root, path);
        let entry = |name: &str, dir: &Dir| Entry {
            name: name.to_owned(),
            dir: !dir.file,
            hidden: dir.hidden && !hidden,
        };
        let entries = match probe {
            Probe::List => dir.children.iter().map(|(n, d)| entry(n, d)).collect(),
            Probe::Lookup(names) => names
                .into_iter()
                .filter_map(|name| dir.children.get(name).map(|dir| entry(name, dir)))
                .collect(),
        };
        let index = std::ptr::from_ref(dir) as u64;
        (FileId { volume: 0, index }, entries)
    }

    /// One randomly chosen walk, and how to run it.
    struct Case {
        root: Dir,
        matcher: Arc<Matcher>,
        hidden: bool,
        max_depth: Option<usize>,
        /// Directories that can't be read.
        broken: Vec<String>,
        ignore: bool,
    }

    impl Case {
        /// The matches in the order a sequential walk gives them, or the
        /// directory whose read ended it.
        fn sequential(&self) -> Result<Vec<String>, String> {
            let mut walk = Walk::new(self.matcher.clone(), self.max_depth);
            let mut matches = Vec::new();
            loop {
                let path = match walk.next() {
                    Next::Done => return Ok(matches),
                    Next::Match(path) => {
                        matches.push(path);
                        continue;
                    }
                    Next::Read { item, .. } => item.path.clone(),
                };
                if self.broken.contains(&path) {
                    if !self.ignore {
                        return Err(path);
                    }
                    walk.skip();
                    continue;
                }
                let Next::Read { probe, .. } = walk.next() else {
                    unreachable!()
                };
                let (id, entries) = read(&self.root, &path, probe, self.hidden);
                walk.supply(Some(id), entries).unwrap();
            }
        }

        /// The matches of a walk that expands directories in an order
        /// `choices` makes, sorted, or the directory whose read ended it.
        fn spread(&self, ordered: bool, choices: &mut Choices) -> Result<Vec<String>, String> {
            let mut fanout = Fanout::new(self.matcher.clone(), self.max_depth, ordered);
            let mut out: Vec<Filter> = Vec::new();
            let mut matches = Vec::new();
            while !fanout.done() {
                while out.is_empty() || choices.below(3) != 0 {
                    match fanout.take() {
                        Some(filter) => out.push(filter),
                        None => break,
                    }
                }
                let filter = out.swap_remove(choices.below(out.len()));
                let path = filter.item().path.clone();
                let found = if !self.broken.contains(&path) {
                    let (id, entries) = read(&self.root, &path, filter.probe(), self.hidden);
                    Ok(filter.apply(Some(id), entries).unwrap())
                } else if self.ignore {
                    Ok(Expanded::default())
                } else {
                    Err(path.clone())
                };
                matches.extend(fanout.give(&path, found));
            }
            match fanout.finish() {
                Some(path) => Err(path),
                None => {
                    let mut by_order = matches.clone();
                    by_order.sort_unstable_by(|a, b| order(a, b));
                    sort(&mut matches);
                    assert_eq!(matches, by_order);
                    Ok(matches)
                }
            }
        }
    }

    #[test]
    fn a_spread_walk_ends_as_a_sequential_one_does() {
        let sets: [(&[&str], &[&str]); 8] = [
            (&["**"], &[]),
            (&["**/*.rs"], &["**/b"]),
            (&["a/**", "*/b"], &[]),
            (&["a/b/c", "a/a.rs", "b/*"], &[]),
            (&["*/*", "**/a.rs"], &["a"]),
            (&["**/{a,b}/*"], &["**/c/**"]),
            (&["**/a*"], &["*/a-b"]),
            (&["{a,c}/**/.h", "**/?"], &[]),
        ];
        let owned = |patterns: &[&str]| patterns.iter().map(|s| (*s).to_owned()).collect();
        let mut failures = 0;
        for seed in 1..=400 {
            let mut choices = Choices(0x9E37_79B9_7F4A_7C15_u64.wrapping_mul(seed));
            let (include, exclude) = sets[choices.below(sets.len())];
            let patterns = Patterns {
                include: owned(include),
                exclude: owned(exclude),
            };
            let hidden = choices.below(2) == 0;
            let mut dirs = vec![String::new()];
            let root = random_tree(&mut choices, 4, &mut dirs, "");
            let broken = match choices.below(3) {
                0 => Vec::new(),
                count => (0..count)
                    .map(|_| dirs[choices.below(dirs.len())].clone())
                    .collect(),
            };
            let case = Case {
                root,
                matcher: compile(&patterns, hidden, |_| None)
                    .unwrap()
                    .remove(0)
                    .matcher,
                hidden,
                max_depth: [None, Some(1), Some(3)][choices.below(3)],
                broken,
                ignore: choices.below(2) == 0,
            };
            let expected = case.sequential();
            failures += usize::from(expected.is_err());
            for _ in 0..3 {
                assert_eq!(case.spread(true, &mut choices), expected, "seed {seed}");
                // Unordered, any of the errors may end the walk
                match (case.spread(false, &mut choices), &expected) {
                    (Err(path), Err(_)) => assert!(case.broken.contains(&path), "seed {seed}"),
                    (found, expected) => assert_eq!(&found, expected, "seed {seed}"),
                }
            }
        }
        // Enough of the walks met an error for the rule to be exercised
        assert!(failures > 40, "{failures}");
    }

    #[test]
    fn a_spread_walk_reads_what_a_sequential_one_does() {
        let root = tree(&["a/b/f", "a/gen/f", "gen/x/f", "c/f"]);
        let patterns = Patterns {
            include: vec!["**/f".to_owned()],
            exclude: vec!["**/gen".to_owned()],
        };
        let matcher = compile(&patterns, false, |_| None)
            .unwrap()
            .remove(0)
            .matcher;
        let mut fanout = Fanout::<()>::new(matcher, None, true);
        let mut read_from = Vec::new();
        let mut matches = Vec::new();
        while let Some(filter) = fanout.take() {
            let path = filter.item().path.clone();
            let (id, entries) = read(&root, &path, filter.probe(), false);
            let expanded = filter.apply(Some(id), entries).unwrap();
            matches.extend(fanout.give(&path, Ok(expanded)));
            read_from.push(path);
        }
        assert!(fanout.done());
        read_from.sort_unstable();
        matches.sort_unstable();
        assert_eq!(read_from, ["", "a", "a/b", "c"]);
        assert_eq!(matches, ["a/b/f", "c/f"]);
    }

    #[test]
    fn a_spread_walk_reports_a_cycle_where_it_is() {
        let mut root = tree(&["a/b/", "a/f"]);
        let a = std::ptr::from_ref(&root.children["a"]) as u64;
        let patterns = Patterns::from("**");
        let matcher = compile(&patterns, false, |_| None)
            .unwrap()
            .remove(0)
            .matcher;
        let mut fanout = Fanout::<()>::new(matcher, None, true);
        let mut cycles = Vec::new();
        while let Some(filter) = fanout.take() {
            let path = filter.item().path.clone();
            let (id, entries) = read(&root, &path, filter.probe(), false);
            // `a/b` leads back to `a`
            let index = if path == "a/b" { a } else { id.index };
            match filter.apply(Some(FileId { volume: 0, index }), entries) {
                Ok(expanded) => drop(fanout.give(&path, Ok(expanded))),
                Err(_) => {
                    fanout.give(&path, Ok(Expanded::default()));
                    cycles.push(path);
                }
            }
        }
        assert_eq!(cycles, ["a/b"]);
        root.children.clear();
    }
}
