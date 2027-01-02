//! Glob patterns compiled to a graph that is stepped one path component at a
//! time.
//!
//! | Form | Meaning |
//! |---|---|
//! | `*` | Any run of characters within one component, including none |
//! | `?` | Any one character within a component |
//! | `[abc]`, `[a-z]`, `[!abc]` | One character in, or not in, the set |
//! | `**` | Zero or more whole components; only valid as a whole component |
//! | `{a,b}` | Any one of the alternatives, which may nest and contain `/` |
//! | `\x` | The character `x`, literally |
//! | `/` | Separates components; a leading `/` roots the pattern |
//!
//! `/` is the only separator on every target, and no wildcard or class
//! matches across it. Unless [`Options::hidden`] is set, a name that starts
//! with `.` is matched only by a component that starts with a literal `.`.
//!
//! A [`Glob`] holds a set of patterns as one graph. [`Positions`] is a set
//! of places in that graph; [`Glob::step`] advances it over one component
//! name, so a directory walk carries one `Positions` per directory and
//! prunes where it becomes empty.

mod compile;
mod parse;
mod stream;
pub(crate) mod walk;

pub use stream::Stream;

use parse::Component;
use regex::{Regex, RegexSet};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

/// Options for compiling a [`Glob`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Options {
    hidden: bool,
}

impl Options {
    /// Creates default compile options.
    #[must_use]
    pub const fn new() -> Self {
        Self { hidden: false }
    }

    /// Lets wildcards match a name that starts with `.`.
    #[must_use]
    pub const fn with_hidden(mut self, hidden: bool) -> Self {
        self.hidden = hidden;
        self
    }

    /// Returns whether wildcards match a name that starts with `.`.
    pub const fn hidden(self) -> bool {
        self.hidden
    }
}

/// How [`Vfs::glob`](crate::Vfs::glob) walks the tree.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct WalkOptions {
    stop: Option<crate::metadata::Stop>,
    follow: bool,
    max_depth: Option<usize>,
    ignore: bool,
    hidden: bool,
    limit: Option<usize>,
    #[serde(default)]
    unordered: bool,
}

impl WalkOptions {
    /// Creates default glob walk options.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            stop: None,
            follow: false,
            max_depth: None,
            ignore: false,
            hidden: false,
            limit: None,
            unordered: false,
        }
    }

    /// Sets the crossing points the walk stops at, or `None` for none of them.
    /// An entry there can match, but nothing below it is read.
    #[must_use]
    pub const fn with_stop(mut self, stop: Option<crate::metadata::Stop>) -> Self {
        self.stop = stop;
        self
    }

    /// Follows symbolic links rather than matching them as themselves. A link
    /// that leads nowhere still matches as itself.
    #[must_use]
    pub const fn with_follow(mut self, follow: bool) -> Self {
        self.follow = follow;
        self
    }

    /// Sets the maximum number of components a match can have below the root
    /// of the walk.
    #[must_use]
    pub const fn with_max_depth(mut self, max_depth: Option<usize>) -> Self {
        self.max_depth = max_depth;
        self
    }

    /// Treats what can't be read as empty: a directory that can't be read
    /// matches but holds nothing, and a link that can't be followed, or leads
    /// back to a directory the walk is inside, matches as itself.
    #[must_use]
    pub const fn with_ignore(mut self, ignore: bool) -> Self {
        self.ignore = ignore;
        self
    }

    /// Lets wildcards match hidden entries: a name that starts with `.` and,
    /// on Windows, an entry with the hidden attribute.
    #[must_use]
    pub const fn with_hidden(mut self, hidden: bool) -> Self {
        self.hidden = hidden;
        self
    }

    /// Sets the maximum number of matches to find. The walk ends once it has
    /// them, so they are the first in order, unless [`unordered`](Self::unordered)
    /// is set.
    #[must_use]
    pub const fn with_limit(mut self, limit: Option<usize>) -> Self {
        self.limit = limit;
        self
    }

    /// Gives the matches in whatever order the walk finds them, which lets it
    /// read several directories at once and spares sorting. The walk then ends
    /// with whichever error it meets first.
    #[must_use]
    pub const fn with_unordered(mut self, unordered: bool) -> Self {
        self.unordered = unordered;
        self
    }

    /// Returns the crossing points the walk stops at, if any.
    pub const fn stop(self) -> Option<crate::metadata::Stop> {
        self.stop
    }

    /// Returns whether symbolic links are followed.
    pub const fn follow(self) -> bool {
        self.follow
    }

    /// Returns the maximum component depth below the walk root, if set.
    pub const fn max_depth(self) -> Option<usize> {
        self.max_depth
    }

    /// Returns whether unreadable entries are treated as empty.
    pub const fn ignore(self) -> bool {
        self.ignore
    }

    /// Returns whether wildcards match hidden entries.
    pub const fn hidden(self) -> bool {
        self.hidden
    }

    /// Returns the maximum number of matches to find, if set.
    pub const fn limit(self) -> Option<usize> {
        self.limit
    }

    /// Returns whether matches may be yielded in arbitrary order.
    pub const fn unordered(self) -> bool {
        self.unordered
    }
}

/// What a glob searches for: a path matches when it matches any pattern in
/// `include` and neither it nor a directory it is in matches one in
/// `exclude`.
///
/// An exclude pattern starts from the same place as the others and matches
/// hidden entries, whatever [`Options::hidden`] is.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Patterns {
    /// Patterns a path must match at least one of.
    pub include: Vec<String>,
    /// Patterns that exclude matching paths and their descendants.
    pub exclude: Vec<String>,
}

impl From<&str> for Patterns {
    fn from(pattern: &str) -> Self {
        pattern.to_owned().into()
    }
}

impl From<String> for Patterns {
    fn from(pattern: String) -> Self {
        Self {
            include: vec![pattern],
            exclude: Vec::new(),
        }
    }
}

/// Why a pattern was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, thiserror::Error)]
#[non_exhaustive]
pub enum PatternErrorKind {
    /// The pattern string is empty.
    #[error("pattern is empty")]
    Empty,
    /// The pattern contains an empty path component (e.g. `a//b`).
    #[error("empty path component")]
    EmptyComponent,
    /// `**` appeared alongside other characters in a component.
    #[error("`**` must be a whole path component")]
    Globstar,
    /// A `{` brace group has no matching `}`.
    #[error("unmatched `{{`")]
    UnmatchedOpen,
    /// A `}` has no matching `{`.
    #[error("unmatched `}}`")]
    UnmatchedClose,
    /// A `[` character class has no matching `]`.
    #[error("unclosed `[`")]
    UnclosedClass,
    /// A character class range has a start greater than its end.
    #[error("character range is out of order")]
    InvalidRange,
    /// A `/` separator appeared inside a character class.
    #[error("`/` in a character class")]
    SeparatorInClass,
    /// A `/` separator was preceded by a backslash escape.
    #[error("`/` can't be escaped")]
    EscapedSeparator,
    /// A trailing `\` has no character to escape.
    #[error("`\\` at the end of the pattern")]
    TrailingEscape,
    /// Nested or repeated brace groups exceeded the expansion limit.
    #[error("brace groups expand to too many patterns")]
    TooManyAlternatives,
    /// A pattern set mixed rooted (`/`) and relative patterns.
    #[error("patterns in a set must all be rooted or all be relative")]
    MixedRoots,
    /// The compiled pattern exceeded regex size limits.
    #[error("pattern is too large")]
    TooLarge,
}

/// An invalid glob pattern.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("invalid glob pattern `{pattern}`: {kind} (at offset {offset})")]
pub struct PatternError {
    /// The rejected pattern.
    pub pattern: String,
    /// Its index in the set given to [`Glob::new`].
    pub index: usize,
    /// Byte offset of the problem in the pattern.
    pub offset: usize,
    /// Specific reason the pattern was rejected.
    pub kind: PatternErrorKind,
}

/// A set of positions in a [`Glob`]'s graph.
///
/// Only meaningful with the `Glob` that produced it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Positions(Box<[u64]>);

impl Positions {
    fn empty(nodes: usize) -> Self {
        Self(vec![0; nodes.div_ceil(64)].into())
    }

    fn insert(&mut self, node: usize) {
        self.0[node / 64] |= 1 << (node % 64);
    }

    fn union(&mut self, other: &Self) {
        for (word, other) in self.0.iter_mut().zip(&other.0) {
            *word |= other;
        }
    }

    fn intersect(&mut self, other: &Self) {
        for (word, other) in self.0.iter_mut().zip(&other.0) {
            *word &= other;
        }
    }

    fn intersects(&self, other: &Self) -> bool {
        self.0.iter().zip(&other.0).any(|(a, b)| a & b != 0)
    }

    fn iter(&self) -> impl Iterator<Item = usize> {
        self.0.iter().enumerate().flat_map(|(index, word)| {
            (0..64)
                .filter(move |bit| word & (1 << bit) != 0)
                .map(move |bit| index * 64 + bit)
        })
    }

    /// Whether the set is empty, which means nothing further can match.
    pub fn is_empty(&self) -> bool {
        self.0.iter().all(|word| *word == 0)
    }
}

/// The result of [`Glob::step`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Step {
    /// A pattern matches the path that ends at this name.
    pub matched: bool,
    /// The positions for this entry's children. When empty, nothing beneath
    /// the entry can match.
    pub below: Positions,
}

struct PatternEdge {
    regex: Regex,
    /// Doesn't apply to a name that starts with `.`.
    dotless: bool,
    target: usize,
}

#[derive(Default)]
struct Node {
    literals: Vec<(String, usize)>,
    patterns: Vec<PatternEdge>,
    /// A `**` position: any name leads back here.
    looped: bool,
    /// This node and the `**` nodes reachable from it without a name.
    closure: Vec<usize>,
}

/// The outgoing edges of one position set, gathered for matching a name.
struct Scan {
    literals: Vec<(String, usize)>,
    /// `(node, index into its patterns)` for each pattern edge.
    patterns: Vec<(usize, usize)>,
    /// One scan for all of `patterns`, when there are several.
    set: Option<RegexSet>,
    /// Where any name leads through `**` positions.
    loops: Positions,
}

/// The edges out of one position set, found ahead of matching names against
/// them. Only meaningful with the [`Glob`] that resolved it.
#[derive(Clone)]
pub(crate) struct Resolved(Arc<Scan>);

/// Whether `pattern` starts with `/`, in each of its alternatives.
pub(crate) fn rooted(pattern: &str) -> Result<bool, (PatternErrorKind, usize)> {
    let parsed = parse::parse(pattern, false)?;
    let rooted = parsed.first().is_some_and(|parsed| parsed.rooted);
    if parsed.iter().any(|parsed| parsed.rooted != rooted) {
        return Err((PatternErrorKind::MixedRoots, 0));
    }
    Ok(rooted)
}

/// A compiled set of glob patterns.
pub struct Glob {
    nodes: Vec<Node>,
    /// Nodes at which a pattern ends.
    accept: Positions,
    /// Nodes with an outgoing edge.
    live: Positions,
    rooted: bool,
    hidden: bool,
    scans: Mutex<HashMap<Positions, Arc<Scan>>>,
}

impl std::fmt::Debug for Glob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Glob")
            .field("nodes", &self.nodes.len())
            .field("rooted", &self.rooted)
            .field("hidden", &self.hidden)
            .finish_non_exhaustive()
    }
}

impl Glob {
    /// Compiles a set of patterns. A path matches the set when it matches
    /// any of them.
    pub fn new(patterns: &[&str], options: Options) -> Result<Self, PatternError> {
        let error = |index: usize, kind, offset| PatternError {
            pattern: patterns[index].into(),
            index,
            offset,
            kind,
        };
        // A trie over components: patterns share the nodes of their common
        // leading components. Each node but the root has one incoming edge,
        // whose regexes are compiled when it is added.
        let mut children: Vec<HashMap<Component, usize>> = vec![HashMap::new()];
        let mut regexes: Vec<Vec<Regex>> = vec![Vec::new()];
        let mut ends = Vec::new();
        let mut rooted = None;
        for (index, pattern) in patterns.iter().enumerate() {
            let parsed = parse::parse(pattern, options.hidden)
                .map_err(|(kind, offset)| error(index, kind, offset))?;
            for parsed in parsed {
                if *rooted.get_or_insert(parsed.rooted) != parsed.rooted {
                    return Err(error(index, PatternErrorKind::MixedRoots, 0));
                }
                let mut at = 0;
                for component in parsed.components {
                    if let Some(next) = children[at].get(&component) {
                        at = *next;
                        continue;
                    }
                    let sources = match &component {
                        Component::Pattern { regex, dotted, .. } => [Some(regex), dotted.as_ref()],
                        _ => [None, None],
                    };
                    let compiled = sources
                        .into_iter()
                        .flatten()
                        .map(|source| Regex::new(source))
                        .collect::<Result<_, _>>()
                        .map_err(|_| error(index, PatternErrorKind::TooLarge, 0))?;
                    let next = children.len();
                    children[at].insert(component, next);
                    children.push(HashMap::new());
                    regexes.push(compiled);
                    at = next;
                }
                ends.push(at);
            }
        }

        let mut nodes: Vec<Node> = children.iter().map(|_| Node::default()).collect();
        // A node's index is greater than its parent's, so going backward
        // finds a `**` child's closure already complete.
        for (index, edges) in children.iter().enumerate().rev() {
            let mut closure = vec![index];
            if let Some(child) = edges.get(&Component::Globstar) {
                closure.extend(&nodes[*child].closure);
            }
            nodes[index].closure = closure;
        }
        for (index, edges) in children.into_iter().enumerate() {
            for (component, target) in edges {
                match component {
                    Component::Literal(name) => nodes[index].literals.push((name, target)),
                    Component::Globstar => nodes[target].looped = true,
                    Component::Pattern { dotless, .. } => {
                        // The second regex is the dotted variants.
                        let flags = [dotless, false];
                        let compiled = std::mem::take(&mut regexes[target]);
                        nodes[index]
                            .patterns
                            .extend(compiled.into_iter().zip(flags).map(|(regex, dotless)| {
                                PatternEdge {
                                    regex,
                                    dotless,
                                    target,
                                }
                            }));
                    }
                }
            }
        }

        let mut accept = Positions::empty(nodes.len());
        for target in ends {
            accept.insert(target);
        }
        let mut live = Positions::empty(nodes.len());
        for (index, node) in nodes.iter().enumerate() {
            if node.looped || !node.literals.is_empty() || !node.patterns.is_empty() {
                live.insert(index);
            }
        }
        Ok(Self {
            nodes,
            accept,
            live,
            rooted: rooted.unwrap_or(false),
            hidden: options.hidden,
            scans: Mutex::default(),
        })
    }

    /// Whether the patterns start with `/`.
    pub fn is_rooted(&self) -> bool {
        self.rooted
    }

    /// The positions at the root of a walk.
    pub fn start(&self) -> Positions {
        let mut start = Positions::empty(self.nodes.len());
        self.enter(&mut start, 0);
        start
    }

    /// Whether the root itself matches, given the positions from
    /// [`start`](Self::start): `**` matches it and `*` doesn't.
    pub fn matches_root(&self, start: &Positions) -> bool {
        start.intersects(&self.accept)
    }

    fn enter(&self, positions: &mut Positions, node: usize) {
        for node in &self.nodes[node].closure {
            positions.insert(*node);
        }
    }

    fn scan(&self, at: &Positions) -> Arc<Scan> {
        let mut scans = self.scans.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(scan) = scans.get(at) {
            return scan.clone();
        }
        let mut scan = Scan {
            literals: Vec::new(),
            patterns: Vec::new(),
            set: None,
            loops: Positions::empty(self.nodes.len()),
        };
        for index in at.iter() {
            let node = &self.nodes[index];
            scan.literals.extend(node.literals.iter().cloned());
            scan.patterns
                .extend((0..node.patterns.len()).map(|edge| (index, edge)));
            if node.looped {
                self.enter(&mut scan.loops, index);
            }
        }
        if scan.patterns.len() > 1 {
            let sources = scan
                .patterns
                .iter()
                .map(|(node, edge)| self.nodes[*node].patterns[*edge].regex.as_str());
            // Each regex compiled alone, so only the size of the set can
            // fail; the edges are then matched one at a time.
            scan.set = RegexSet::new(sources).ok();
        }
        let scan = Arc::new(scan);
        scans.insert(at.clone(), scan.clone());
        scan
    }

    /// Advances over one component name, which must not be empty.
    pub fn step(&self, at: &Positions, name: &str) -> Step {
        self.advance(&self.scan(at), name, name.starts_with('.'))
    }

    /// As [`step`](Self::step), for a name that is hidden by something other
    /// than a leading `.`, such as a file attribute: it is matched as a name
    /// that starts with `.` is.
    pub fn step_hidden(&self, at: &Positions, name: &str) -> Step {
        self.advance(&self.scan(at), name, true)
    }

    /// Finds the edges out of `at`. This is the only part of matching that
    /// takes a lock.
    pub(crate) fn resolve(&self, at: &Positions) -> Resolved {
        Resolved(self.scan(at))
    }

    /// As [`step`](Self::step), or [`step_hidden`](Self::step_hidden) if
    /// `hidden`, from positions that are resolved.
    pub(crate) fn step_from(&self, at: &Resolved, name: &str, hidden: bool) -> Step {
        self.advance(&at.0, name, hidden || name.starts_with('.'))
    }

    fn advance(&self, scan: &Scan, name: &str, dot: bool) -> Step {
        let mut below = Positions::empty(self.nodes.len());
        if self.hidden || !dot {
            below.union(&scan.loops);
        }
        for (literal, target) in &scan.literals {
            if literal == name {
                self.enter(&mut below, *target);
            }
        }
        let edges = scan
            .patterns
            .iter()
            .map(|(node, edge)| &self.nodes[*node].patterns[*edge])
            .enumerate()
            .filter(|(_, edge)| !(dot && edge.dotless));
        let matches = scan.set.as_ref().map(|set| set.matches(name));
        for (index, edge) in edges {
            let hit = match &matches {
                Some(matches) => matches.matched(index),
                None => edge.regex.is_match(name),
            };
            if hit {
                self.enter(&mut below, edge.target);
            }
        }
        let matched = below.intersects(&self.accept);
        below.intersect(&self.live);
        Step { matched, below }
    }

    /// The names the next component can have, when they are a finite set of
    /// literals. The caller can then look them up instead of listing the
    /// directory.
    pub fn literals(&self, at: &Positions) -> Option<Vec<&str>> {
        let mut names = Vec::new();
        for index in at.iter() {
            let node = &self.nodes[index];
            if node.looped || !node.patterns.is_empty() {
                return None;
            }
            names.extend(node.literals.iter().map(|(name, _)| name.as_str()));
        }
        names.sort_unstable();
        names.dedup();
        Some(names)
    }

    /// Whether a path, with `/` between its components, matches. A rooted
    /// pattern matches only a path that starts with `/`. A relative pattern
    /// matches one that doesn't, and where it starts with `**`, which spans
    /// the root as it does any component, one that does. Empty components
    /// are ignored.
    pub fn is_match(&self, path: &str) -> bool {
        let relative = path.strip_prefix('/');
        let mut at = self.start();
        if relative.is_some() && !self.rooted {
            // Only what a leading `**` reaches lies past the root
            let mut spanned = Positions::empty(self.nodes.len());
            for node in at.iter().filter(|node| self.nodes[*node].looped) {
                self.enter(&mut spanned, node);
            }
            at = spanned;
        } else if relative.is_none() && self.rooted {
            return false;
        }
        let mut matched = self.matches_root(&at);
        for name in relative.unwrap_or(path).split('/') {
            if name.is_empty() {
                continue;
            }
            let step = self.step(&at, name);
            matched = step.matched;
            at = step.below;
        }
        matched
    }
}

#[cfg(test)]
mod tests;
