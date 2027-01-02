use super::{Glob, Options, PatternErrorKind as Kind, Positions};

fn glob(patterns: &[&str]) -> Glob {
    Glob::new(patterns, Options::default()).unwrap()
}

fn hidden(patterns: &[&str]) -> Glob {
    Glob::new(patterns, Options::new().with_hidden(true)).unwrap()
}

#[track_caller]
fn check(pattern: &str, yes: &[&str], no: &[&str]) {
    check_with(&glob(&[pattern]), pattern, yes, no);
}

#[track_caller]
fn check_with(glob: &Glob, pattern: &str, yes: &[&str], no: &[&str]) {
    for path in yes {
        assert!(glob.is_match(path), "`{pattern}` should match `{path}`");
    }
    for path in no {
        assert!(
            !glob.is_match(path),
            "`{pattern}` should not match `{path}`"
        );
    }
}

#[track_caller]
fn error(pattern: &str, kind: Kind, offset: usize) {
    let err = Glob::new(&[pattern], Options::default())
        .err()
        .unwrap_or_else(|| panic!("`{pattern}` should be rejected"));
    assert_eq!((err.kind, err.offset), (kind, offset), "`{pattern}`");
    assert_eq!((err.pattern.as_str(), err.index), (pattern, 0));
}

/// Steps through `names` from the start.
fn walk(glob: &Glob, names: &[&str]) -> (bool, Positions) {
    let start = glob.start();
    let matched = glob.matches_root(&start);
    names.iter().fold((matched, start), |(_, at), name| {
        let step = glob.step(&at, name);
        (step.matched, step.below)
    })
}

#[test]
fn literal() {
    check(
        "a/b.c",
        &["a/b.c", "a//b.c", "a/b.c/"],
        &["a", "a/b", "a/bxc", "a/b.c/d", "/a/b.c"],
    );
    check("a(b)+$^|c", &["a(b)+$^|c"], &["ab"]);
}

#[test]
fn star() {
    check("*", &["a", "abc"], &["", "a/b"]);
    check("a*c", &["ac", "abc", "a.c", "a\nc"], &["a", "abcd", "a/c"]);
    check("*.rs", &["a.rs", "a.b.rs"], &["a.rsx", "rs", "d/a.rs"]);
    check("*/*", &["a/b"], &["a", "a/b/c"]);
    check("a*{b,*}c", &["ac", "abc", "axyc"], &["ab"]);
}

#[test]
fn any() {
    check("a?c", &["abc", "aéc", "a.c"], &["ac", "abbc", "a/c"]);
    check("??", &["ab"], &["a", "abc"]);
}

#[test]
fn class() {
    check("[abc]", &["a", "c"], &["d", "ab", ""]);
    check("[a-cx]z", &["bz", "xz"], &["dz", "-z"]);
    check("[!a-c]", &["d", "-"], &["a", "b"]);
    check("[]a]", &["]", "a"], &["b"]);
    check("[!]]", &["a"], &["]"]);
    check("[-a]", &["-", "a"], &["b"]);
    check("[a-]", &["-", "a"], &["b"]);
    check(r"[\]\-\\^]", &["]", "-", "\\", "^"], &["a"]);
    check("[a!]", &["a", "!"], &["b"]);
    check("[[.&~]]", &[], &["["]);
    check("x[[&~]", &["x[", "x&", "x~"], &["x]"]);
    check("[α-ω]", &["λ"], &["a"]);
}

#[test]
fn globstar() {
    check("**", &["", "a", "a/b/c"], &[]);
    check("**/c", &["c", "a/c", "a/b/c"], &["a", "c/a"]);
    check("a/**", &["a", "a/b", "a/b/c"], &["b", "b/a"]);
    check("a/**/c", &["a/c", "a/b/c", "a/b/b/c"], &["a", "a/b", "c"]);
    check("a/**/**/c", &["a/c", "a/b/c"], &["a"]);
    check("**/*.rs", &["a.rs", "x/y/a.rs"], &["a.c", "x/y"]);
}

#[test]
fn escape() {
    check(r"\*", &["*"], &["a"]);
    check(r"a\?\[\{\}\,\\b", &[r"a?[{},\b"], &["axb"]);
    check(r"{a\,b,c\}}", &["a,b", "c}"], &["a", "b"]);
    check(r"\a", &["a"], &[r"\a"]);
    check("a,b", &["a,b"], &["a"]);
}

#[test]
fn rooted() {
    check("/a/*", &["/a/b"], &["a/b", "/a"]);
    check("/", &["/"], &["", "/a", "a"]);
    check("/**", &["/", "/a/b"], &["a"]);
    // A leading `**` spans the root of a path
    check("**", &["/", "/a/b", "a"], &[]);
    check("**/b", &["/b", "/a/b", "a/b"], &["/a"]);
    check("{**/a,b}", &["/a", "/x/a", "b"], &["/b"]);
    check("*/**", &["a/b"], &["/a/b", "/a"]);
    assert!(glob(&["/a"]).is_rooted());
    assert!(!glob(&["a"]).is_rooted());
    assert!(glob(&["{/a,/b/c}"]).is_rooted());
}

#[test]
fn errors() {
    error("", Kind::Empty, 0);
    error("a//b", Kind::EmptyComponent, 2);
    error("a/", Kind::EmptyComponent, 2);
    error("//a", Kind::EmptyComponent, 1);
    error("{,a}/b", Kind::EmptyComponent, 0);
    error("a/{}", Kind::EmptyComponent, 2);
    error("{a,{b,}}{,c}", Kind::EmptyComponent, 0);
    error("a/{b/,c}", Kind::EmptyComponent, 8);
    error("a**", Kind::Globstar, 2);
    error("**.rs", Kind::Globstar, 1);
    error("a/***/b", Kind::Globstar, 3);
    error("{**,a}", Kind::Globstar, 2);
    error("a{b,c", Kind::UnmatchedOpen, 1);
    error("a{b,{c}", Kind::UnmatchedOpen, 1);
    error("ab}", Kind::UnmatchedClose, 2);
    error("a[bc", Kind::UnclosedClass, 1);
    error("[]", Kind::UnclosedClass, 0);
    error("[!]", Kind::UnclosedClass, 0);
    error("[z-a]", Kind::InvalidRange, 1);
    error("[a/b]", Kind::SeparatorInClass, 2);
    error(r"a\/b", Kind::EscapedSeparator, 1);
    error(r"ab\", Kind::TrailingEscape, 2);
    error("{a,/b}", Kind::MixedRoots, 0);

    let err = Glob::new(&["a", "/b"], Options::default()).err().unwrap();
    assert_eq!((err.kind, err.index), (Kind::MixedRoots, 1));
    let err = Glob::new(&["a", "b["], Options::default()).err().unwrap();
    assert_eq!(
        (err.kind, err.index, err.offset),
        (Kind::UnclosedClass, 1, 1)
    );
}

#[test]
fn expansion_limit() {
    let group = "{a/b,c/d}";
    assert!(glob(&[&group.repeat(8)]).is_match("a/ba/ba/ba/ba/ba/ba/ba/b"));
    error(&group.repeat(9), Kind::TooManyAlternatives, 72);
}

#[test]
fn dot_files() {
    check("*", &["a"], &[".a", "."]);
    check("*.rs", &["a.rs"], &[".rs", ".hidden.rs"]);
    check(".*", &[".a", ".", ".."], &["a"]);
    check(r"\.*", &[".a"], &["a"]);
    check("?a", &["ba"], &[".a"]);
    check("*?", &["a"], &["."]);
    check("[.]x", &[], &[".x"]);
    check("[!a]x", &["bx"], &[".x"]);
    check("a*", &["a.b", "a."], &[]);
    check("a/.b/*", &["a/.b/c"], &["a/.b/.c"]);
    check("**", &["a/b"], &[".a", "a/.b", "a/.b/c"]);
    check(
        "**/*.rs",
        &["src/a.rs"],
        &[".git/a.rs", "src/.a.rs", "src/.x/a.rs"],
    );
    check("**/.git/*", &[".git/a", "x/.git/a"], &[".x/.git/a"]);
    check("./a", &["./a"], &["a"]);
    check("../*", &["../a"], &["../.a"]);
}

#[test]
fn dot_files_in_groups() {
    check("{.a,b}*", &[".ax", "bx", ".a"], &[".bx", ".x"]);
    check("{.a,*}x", &[".ax", "zx", "x"], &[".zx"]);
    check("{,.}a", &["a", ".a"], &[".b"]);
    check("{{.a,b},c}*", &[".ax", "bx", "cx"], &[".cx"]);
    check("{,x}.a", &[".a", "x.a"], &[".b"]);
    check("{*,?}.a", &["x.a"], &[".a"]);
}

#[test]
fn hidden_option() {
    let all = |pattern: &str, yes: &[&str], no: &[&str]| {
        check_with(&hidden(&[pattern]), pattern, yes, no);
    };
    all("*", &[".a", "a", "."], &[]);
    all("*.rs", &[".rs", ".hidden.rs"], &[]);
    all("?a", &[".a"], &[]);
    all("[.]x", &[".x"], &["ax"]);
    all("**/*.rs", &[".git/a.rs", "src/.a.rs"], &[]);
    all("{.a,*}x", &[".zx"], &[]);
}

#[test]
fn groups_within_a_component() {
    check("*.{c,h}", &["a.c", "a.h"], &["a.o", "a.ch"]);
    check("{a,b{c,d}}e", &["ae", "bce", "bde"], &["be", "ace"]);
    check("{a}", &["a"], &["{a}"]);
    check("x{}y", &["xy"], &["x{}y"]);
    check("a{,b}", &["a", "ab"], &["abb"]);
    check("{[a,]}", &["a", ","], &["[a"]);

    // One regex edge, nothing expanded: the name isn't a literal lookup.
    let glob = glob(&["*.{c,h}"]);
    assert_eq!(glob.nodes.len(), 2);
    assert_eq!(glob.literals(&glob.start()), None);
}

#[test]
fn groups_across_components() {
    check("a{b,c/d}e", &["abe", "ac/de"], &["ac", "ac/d", "abe/de"]);
    check(
        "/{etc,var/log}/**",
        &["/etc", "/etc/x", "/var/log/x/y"],
        &["/var", "/var/x"],
    );
    check(
        "{a,b/{c,d/e}}/f",
        &["a/f", "b/c/f", "b/d/e/f"],
        &["b/f", "b/d/f"],
    );
    check("x{/,-}y", &["x/y", "x-y"], &["xy"]);
    check("*{*/a,b}", &["x/y/a", "a", "xb"], &["x"]);
    check("{a/*,b}.{c,h}", &["a/x.c", "b.h"], &["a.c"]);

    // Both expansions go through the one `a` node.
    let glob = glob(&["a/{b/c,d}"]);
    assert_eq!(glob.literals(&glob.start()), Some(vec!["a"]));
    let (_, at) = walk(&glob, &["a"]);
    assert_eq!(glob.literals(&at), Some(vec!["b", "d"]));
}

#[test]
fn literals() {
    let glob = glob(&["a/*/c", "a/b/**/d"]);
    assert_eq!(glob.literals(&glob.start()), Some(vec!["a"]));
    let (_, at) = walk(&glob, &["a"]);
    assert_eq!(glob.literals(&at), None);
    // Past `*` only `c` remains; past `b` the `**` can take any name.
    let (_, at) = walk(&glob, &["a", "x"]);
    assert_eq!(glob.literals(&at), Some(vec!["c"]));
    let (_, at) = walk(&glob, &["a", "b"]);
    assert_eq!(glob.literals(&at), None);
    let (_, at) = walk(&glob, &["a", "x", "c"]);
    assert_eq!(glob.literals(&at), Some(vec![]));
}

#[test]
fn matches_root() {
    let root = |pattern: &str| {
        let glob = glob(&[pattern]);
        glob.matches_root(&glob.start())
    };
    assert!(root("**"));
    assert!(root("**/**"));
    assert!(root("/"));
    assert!(!root("*"));
    assert!(!root("**/a"));
    assert!(!root("a"));
    assert!(!Glob::new(&[], Options::default()).unwrap().is_match(""));
}

#[test]
fn pruning() {
    let glob = glob(&["a/*/c"]);
    let (matched, at) = walk(&glob, &["b"]);
    assert!(!matched && at.is_empty());
    let (matched, at) = walk(&glob, &["a", "x"]);
    assert!(!matched && !at.is_empty());
    // Matched, with nothing beneath it left to find.
    let (matched, at) = walk(&glob, &["a", "x", "c"]);
    assert!(matched && at.is_empty());
    let (matched, at) = walk(&glob, &["a", "x", "c", "d"]);
    assert!(!matched && at.is_empty());

    let glob = self::glob(&["a/**", "b"]);
    let (matched, at) = walk(&glob, &["a", "x", "y"]);
    assert!(matched && !at.is_empty());
    let (matched, at) = walk(&glob, &["b"]);
    assert!(matched && at.is_empty());
    // `**` doesn't descend into a dot directory.
    let (matched, at) = walk(&glob, &["a", ".git"]);
    assert!(!matched && at.is_empty());
}

#[test]
fn pattern_set() {
    let glob = glob(&["src/*.rs", "src/**/mod.rs", "src/lib.*", "doc/*"]);
    for path in [
        "src/lib.rs",
        "src/a/b/mod.rs",
        "src/mod.rs",
        "src/lib.c",
        "doc/x",
    ] {
        assert!(glob.is_match(path), "{path}");
    }
    for path in ["src", "src/a/lib.rs", "doc/x/y", "lib.rs"] {
        assert!(!glob.is_match(path), "{path}");
    }
    // The three `src` patterns share one node, so one step over `src`
    // carries all of them, and a name they all match is reported once.
    assert_eq!(glob.literals(&glob.start()), Some(vec!["doc", "src"]));
    let (_, at) = walk(&glob, &["src"]);
    let step = glob.step(&at, "mod.rs");
    assert!(step.matched);
    // Only the `**` position has anything beneath it.
    assert_eq!(step.below.iter().count(), 1);

    // The same position set is scanned through one cached entry.
    let cached = glob.scans.lock().unwrap().len();
    glob.step(&at, "lib.rs");
    assert_eq!(glob.scans.lock().unwrap().len(), cached);
}

#[test]
fn step_hidden() {
    let set = glob(&["name", "*.txt", ".x*", "**/deep"]);
    let step = |name| set.step_hidden(&set.start(), name);
    // Wildcards and `**` pass over a hidden name, as they do a dot name
    assert!(!step("a.txt").matched);
    assert!(step("a.txt").below.is_empty());
    assert!(step("name").matched);
    assert!(step(".xyz").matched);
    let open = hidden(&["*.txt"]);
    assert!(open.step_hidden(&open.start(), "a.txt").matched);
}

#[test]
fn send_sync() {
    fn assert<T: Send + Sync>() {}
    assert::<Glob>();
    assert::<Positions>();
}
