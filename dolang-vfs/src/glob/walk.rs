//! Walking a tree with a [`Glob`], without doing any I/O.
//!
//! A directory to expand is an [`Item`]. [`plan`] says what to read from it,
//! and [`advance`] takes one entry found there and says whether it matches
//! and whether to descend. Both are pure, so a driver may expand items in
//! any order, or several at once.
//!
//! [`Walk`] is the sequential driver's state: it asks for one directory at
//! a time and yields matches in order, parents before children and siblings
//! by name. The caller does the reading, blocking or async.

use std::sync::Arc;

use super::{Glob, Positions};
use crate::file::FileId;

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
    ancestors: Chain,
}

impl Item {
    /// The root of a walk.
    pub(crate) fn root(glob: &Glob) -> Self {
        Self {
            path: String::new(),
            at: glob.start(),
            depth: 0,
            through: true,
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

pub(crate) struct Outcome {
    /// The entry's path, as [`Item::path`] gives it.
    pub(crate) path: String,
    pub(crate) matched: bool,
    pub(crate) descend: Option<Item>,
}

pub(crate) fn plan<'a>(glob: &'a Glob, item: &Item) -> Probe<'a> {
    match glob.literals(&item.at) {
        Some(names) => Probe::Lookup(names),
        None => Probe::List,
    }
}

/// Matches `entry`, found in `item`. `lookup` says whether [`plan`] asked
/// for it by name. An entry `max_depth` components below the root can match,
/// but isn't descended into.
pub(crate) fn advance(
    glob: &Glob,
    item: &Item,
    entry: &Entry,
    lookup: bool,
    max_depth: Option<usize>,
) -> Outcome {
    let step = if entry.hidden {
        glob.step_hidden(&item.at, &entry.name)
    } else {
        glob.step(&item.at, &entry.name)
    };
    let path = if item.path.is_empty() {
        entry.name.clone()
    } else {
        format!("{}/{}", item.path, entry.name)
    };
    let depth = item.depth + 1;
    let descend = entry.dir && !step.below.is_empty() && max_depth.is_none_or(|max| depth < max);
    Outcome {
        matched: step.matched,
        descend: descend.then(|| Item {
            path: path.clone(),
            at: step.below,
            depth,
            through: item.through && lookup,
            ancestors: item.ancestors.clone(),
        }),
        path,
    }
}

struct Frame {
    item: Item,
    lookup: bool,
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
/// match, with [`Glob::matches_root`].
pub(crate) struct Walk {
    glob: Glob,
    max_depth: Option<usize>,
    /// The directory the caller is to read.
    reading: Option<Item>,
    stack: Vec<Frame>,
}

impl Walk {
    pub(crate) fn new(glob: Glob, max_depth: Option<usize>) -> Self {
        let root = Item::root(&glob);
        let reading = (!root.at.is_empty() && max_depth != Some(0)).then_some(root);
        Self {
            glob,
            max_depth,
            reading,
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
                probe: plan(&self.glob, item),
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
            let outcome = advance(
                &self.glob,
                &frame.item,
                &entry,
                frame.lookup,
                self.max_depth,
            );
            self.reading = outcome.descend;
            if outcome.matched {
                return Some(outcome.path);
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
        let lookup = matches!(plan(&self.glob, &item), Probe::Lookup(_));
        self.stack.push(Frame {
            item,
            lookup,
            entries: entries.into_iter(),
        });
        Ok(())
    }

    /// Leaves out the directory [`next`](Self::next) asked for.
    pub(crate) fn skip(&mut self) {
        self.reading = None;
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{Entry, Next, Probe, Walk};
    use crate::{
        file::FileId,
        glob::{Glob, Options},
    };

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

    /// Runs a walk until it is over or has found `take` matches.
    fn run_until(
        root: &Dir,
        patterns: &[&str],
        hidden: bool,
        max_depth: Option<usize>,
        take: usize,
    ) -> Run {
        let glob = Glob::new(patterns, Options { hidden }).unwrap();
        let mut walk = Walk::new(glob, max_depth);
        let mut run = Run::default();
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
}
