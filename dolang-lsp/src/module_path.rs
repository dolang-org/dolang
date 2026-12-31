//! The module path a configuration declares, and the containment of what it
//! has the server read.
//!
//! A configuration comes from whatever tree the editor opens, so everything it
//! directs the server to read stays inside the configuration's directory.  Each
//! root is canonicalized and must lie under that directory when the
//! configuration loads, and again whenever a module is opened under it; each
//! module file must lie under its root's canonical path and be a regular file.

use std::{
    collections::HashSet,
    fmt::Write as _,
    fs::{self, File, OpenOptions},
    io::{self, Read},
    path::{Component, Path, PathBuf},
    time::SystemTime,
};

use serde_json::Value;
use sha2::{Digest, Sha256};

/// The largest resolved `doze` manifest read
const MAX_MANIFEST_BYTES: u64 = 256 << 10;
/// The newest resolved `doze` manifest format read
const MANIFEST_FORMAT: i64 = 1;

/// The user-private directory holding resolved `doze` project manifests,
/// matching `_doze.manifest.manifests_dir`: `doze/manifests` under the
/// platform's cache directory for `dolang`, which `fs.cache_dir` puts under
/// `Cache` on Windows.  Keep the two in step.
pub(crate) fn default_doze_manifests_dir() -> Option<PathBuf> {
    let base = dirs::cache_dir()?.join("dolang");
    #[cfg(windows)]
    let base = base.join("Cache");
    Some(base.join("doze").join("manifests"))
}

/// The resolved manifest path for a `doze` project at `root` under
/// `manifests_dir`, keyed by the SHA-256 of the project's canonical root path.
pub(crate) fn doze_manifest_path(manifests_dir: &Path, root: &Path) -> Option<PathBuf> {
    let canon = dunce::canonicalize(root).ok()?;
    let text = canon.to_str()?;
    let digest = Sha256::digest(text.as_bytes());
    let mut name = String::with_capacity(digest.len() * 2 + 5);
    for byte in digest {
        let _ = write!(name, "{byte:02x}");
    }
    name.push_str(".json");
    Some(manifests_dir.join(name))
}
/// The most roots a configuration's wildcards may expand to
const MAX_ROOTS: usize = 256;
/// The largest module source read from a root
const MAX_MODULE_BYTES: u64 = 4 << 20;
/// The deepest directory below a root that a listing looks in
const MAX_DEPTH: usize = 16;

/// When a file was last modified, and its size: what tells a change to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Stamp {
    modified: Option<SystemTime>,
    len: u64,
}

impl Stamp {
    pub(crate) fn of(meta: &fs::Metadata) -> Self {
        Self {
            modified: meta.modified().ok(),
            len: meta.len(),
        }
    }

    pub(crate) fn of_file(path: &Path) -> Option<Self> {
        let meta = fs::metadata(path).ok()?;
        meta.is_file().then(|| Self::of(&meta))
    }
}

/// The directories searched for modules, in order, contained under `base`
/// when `Some`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ModulePath {
    /// The configuration's canonical directory, when roots must stay inside
    /// it; `None` for a user-private resolved `doze` manifest, which may
    /// reference local path dependencies outside the project root
    base: Option<PathBuf>,
    /// Canonical (or expected project `lib/` / `stub/`), each once
    roots: Vec<PathBuf>,
    /// How many of `roots`, from the first, a program also searches when it
    /// runs; the rest hold checker-only stub modules
    run_roots: usize,
    /// Whether a module no root has is found among the bundled typelibs
    pub(crate) bundled: bool,
}

impl ModulePath {
    /// The module path of a configuration in `dir` listing `entries`.  An
    /// entry that names no root, or one outside `dir`, is logged and skipped.
    pub(crate) fn load(dir: &Path, entries: &[String], bundled: bool) -> Result<Self, String> {
        let base = dunce::canonicalize(dir)
            .map_err(|err| format!("cannot resolve {}: {err}", dir.display()))?;
        let mut roots = Vec::new();
        for entry in entries {
            if let Err(err) = expand(&base, entry, &mut roots) {
                log::error!(
                    "module path entry `{entry}` in {} rejected: {err}",
                    dir.display()
                );
            }
        }
        Ok(Self {
            base: Some(base),
            run_roots: roots.len(),
            roots,
            bundled,
        })
    }

    /// The module path of a workspace at `root` that configures none: its
    /// `lib/`, its checker-only `stub/`, then the bundled modules.  Neither
    /// need exist yet, since a root is resolved again whenever a module is
    /// looked for under it.
    pub(crate) fn convention(root: &Path) -> Result<Self, String> {
        let base = dunce::canonicalize(root)
            .map_err(|err| format!("cannot resolve {}: {err}", root.display()))?;
        Ok(Self {
            roots: vec![base.join("lib"), base.join("stub")],
            run_roots: 1,
            base: Some(base),
            bundled: true,
        })
    }

    /// The module path of a `doze` project at `root` from its resolved
    /// manifest at `manifest` in user-private cache storage.
    ///
    /// Includes the project's `lib/` and `stub/` even if they don't exist
    /// yet, followed by resolved runtime and dev dependency roots in order.
    /// Unknown keys are ignored for forward compatibility.
    pub(crate) fn from_manifest(root: &Path, manifest: &Path) -> Result<Self, String> {
        let base = dunce::canonicalize(root)
            .map_err(|err| format!("cannot resolve {}: {err}", root.display()))?;
        let file = open_nonblocking(manifest).map_err(|err| err.to_string())?;
        if !file.metadata().is_ok_and(|meta| meta.is_file()) {
            return Err("not a regular file".into());
        }
        let mut data = Vec::new();
        file.take(MAX_MANIFEST_BYTES + 1)
            .read_to_end(&mut data)
            .map_err(|err| err.to_string())?;
        if data.len() as u64 > MAX_MANIFEST_BYTES {
            return Err(format!("larger than {MAX_MANIFEST_BYTES} bytes"));
        }
        let value: Value =
            serde_json::from_slice(&data).map_err(|err| format!("invalid JSON: {err}"))?;
        let Value::Object(fields) = value else {
            return Err("expected a JSON object".into());
        };
        let format = fields
            .get("format")
            .and_then(Value::as_i64)
            .ok_or_else(|| "missing integer `format`".to_owned())?;
        if !(1..=MANIFEST_FORMAT).contains(&format) {
            return Err(format!(
                "manifest format {format} is unsupported (expected 1..={MANIFEST_FORMAT})"
            ));
        }
        if let Some(root_val) = fields.get("root") {
            let root_str = root_val
                .as_str()
                .ok_or_else(|| "`root` must be a string".to_owned())?;
            let manifest_root = dunce::canonicalize(root_str)
                .map_err(|err| format!("cannot resolve manifest `root` {root_str}: {err}"))?;
            if manifest_root != base {
                return Err(format!(
                    "manifest `root` {} does not match project {}",
                    manifest_root.display(),
                    base.display()
                ));
            }
        }
        let strings = |key: &str| -> Result<Vec<String>, String> {
            match fields.get(key) {
                None | Some(Value::Null) => Ok(Vec::new()),
                Some(Value::Array(items)) => items
                    .iter()
                    .map(|item| item.as_str().map(str::to_owned))
                    .collect::<Option<_>>()
                    .ok_or_else(|| format!("`{key}` must be an array of strings")),
                Some(_) => Err(format!("`{key}` must be an array")),
            }
        };
        let module_path = strings("module_path")?;
        let stub_path = strings("stub_path")?;
        let dev_module_path = strings("dev_module_path")?;
        let dev_stub_path = strings("dev_stub_path")?;
        for (key, entries) in [
            ("module_path", &module_path),
            ("stub_path", &stub_path),
            ("dev_module_path", &dev_module_path),
            ("dev_stub_path", &dev_stub_path),
        ] {
            if let Some(bad) = entries.iter().find(|dir| !Path::new(dir).is_absolute()) {
                return Err(format!("`{key}` holds a relative path: {bad}"));
            }
        }
        let mut roots = Vec::new();
        let push_convention = |roots: &mut Vec<PathBuf>, sub: &str| {
            let path = base.join(sub);
            let dir = dunce::canonicalize(&path)
                .ok()
                .filter(|dir| dir.is_dir())
                .unwrap_or(path);
            if !roots.contains(&dir) && roots.len() < MAX_ROOTS {
                roots.push(dir);
            }
        };
        let push_manifest_dirs = |roots: &mut Vec<PathBuf>, entries: &[String]| {
            for entry in entries {
                let Ok(dir) = dunce::canonicalize(entry) else {
                    continue;
                };
                if !dir.is_dir() || roots.contains(&dir) {
                    continue;
                }
                if roots.len() >= MAX_ROOTS {
                    log::error!(
                        "manifest {} has more than {MAX_ROOTS} roots",
                        manifest.display()
                    );
                    break;
                }
                roots.push(dir);
            }
        };
        push_convention(&mut roots, "lib");
        push_manifest_dirs(&mut roots, &module_path);
        push_manifest_dirs(&mut roots, &dev_module_path);
        let run_roots = roots.len();
        push_convention(&mut roots, "stub");
        push_manifest_dirs(&mut roots, &stub_path);
        push_manifest_dirs(&mut roots, &dev_stub_path);
        Ok(Self {
            base: None,
            roots,
            run_roots,
            bundled: true,
        })
    }

    /// The roots a program searches when it runs, in search order: those
    /// before any checker-only stub roots.
    pub(crate) fn run_roots(&self) -> &[PathBuf] {
        &self.roots[..self.run_roots]
    }

    /// The module a document at `path` is, if it is a source under a root.
    pub(crate) fn module_of(&self, path: &Path) -> Option<String> {
        if path.extension().is_none_or(|ext| ext != "dol") {
            return None;
        }
        self.name_of(&dunce::canonicalize(path).ok()?)
    }

    /// The module a canonical path under a root names.
    fn name_of(&self, path: &Path) -> Option<String> {
        let rest = self
            .roots
            .iter()
            .find_map(|root| path.strip_prefix(root).ok())?;
        let mut parts: Vec<&str> = rest
            .components()
            .map(|component| component.as_os_str().to_str())
            .collect::<Option<_>>()?;
        let last = parts.pop()?;
        if last != "_.dol" {
            parts.push(last.strip_suffix(".dol")?);
        }
        (!parts.is_empty() && parts.iter().all(|part| is_name(part))).then(|| parts.join("."))
    }

    /// The path, stamp and text of a module's source, from the first root
    /// that has it as `a/b.dol` or `a/b/_.dol`.  A candidate that escapes
    /// its root, isn't a regular file or is too large is logged and passed
    /// over.
    pub(crate) fn open(&self, module: &str) -> Option<(PathBuf, Stamp, String)> {
        self.find(module, read_contained)
    }

    /// The path and stamp of the source `open` would read, without reading it.
    pub(crate) fn locate(&self, module: &str) -> Option<(PathBuf, Stamp)> {
        self.find(module, stat_contained)
    }

    /// What `found` makes of the first candidate for a module's source that
    /// exists.
    fn find<T>(
        &self,
        module: &str,
        found: impl Fn(&Path, &Path) -> Result<Option<T>, String>,
    ) -> Option<T> {
        let parts: Vec<&str> = module.split('.').collect();
        if !parts.iter().all(|part| is_name(part)) {
            log::error!("module name `{module}` can't name a file");
            return None;
        }
        let relative: PathBuf = parts.iter().collect();
        for root in self.resolved() {
            let candidates = [
                root.join(&relative).with_extension("dol"),
                root.join(&relative).join("_.dol"),
            ];
            for candidate in candidates {
                match found(&root, &candidate) {
                    Ok(Some(found)) => return Some(found),
                    Ok(None) => {}
                    Err(err) => {
                        log::error!("module source {} rejected: {err}", candidate.display());
                    }
                }
            }
        }
        None
    }

    /// The roots as they resolve now, passing over those that are gone or
    /// have been replaced by a link outside the base since the configuration
    /// loaded.
    fn resolved(&self) -> impl Iterator<Item = PathBuf> + '_ {
        self.roots
            .iter()
            .filter_map(|root| match dunce::canonicalize(root) {
                Ok(canonical)
                    if self
                        .base
                        .as_ref()
                        .is_none_or(|base| canonical.starts_with(base)) =>
                {
                    Some(canonical)
                }
                Ok(canonical) => {
                    if let Some(base) = &self.base {
                        log::error!(
                            "module root {} now resolves outside {}",
                            canonical.display(),
                            base.display()
                        );
                    }
                    None
                }
                Err(_) => None,
            })
    }

    /// The modules the roots have sources of, each once, in the order the
    /// roots are searched and then by path, up to `limit` of them.
    ///
    /// Only the names are found: `open` still decides whether each source
    /// may be read.  A listing passes over linked directories and those
    /// deeper than `MAX_DEPTH`, so it never looks outside its root.
    pub(crate) fn list(&self, limit: usize) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut names = Vec::new();
        for root in self.resolved() {
            let mut parts = Vec::new();
            if !list_dir(&root, &mut parts, limit, &mut seen, &mut names) {
                log::error!("the module path has more than {limit} modules");
                break;
            }
        }
        names
    }
}

/// Adds the modules under `dir`, named `parts` below its root, to `names`,
/// returning whether there was room for them all.
fn list_dir(
    dir: &Path,
    parts: &mut Vec<String>,
    limit: usize,
    seen: &mut HashSet<String>,
    names: &mut Vec<String>,
) -> bool {
    let Ok(listing) = fs::read_dir(dir) else {
        return true;
    };
    let mut entries: Vec<_> = listing
        .flatten()
        .filter_map(|entry| Some((entry.file_name().into_string().ok()?, entry)))
        .collect();
    entries.sort_by(|(a, _), (b, _)| a.cmp(b));
    for (name, entry) in entries {
        // Doesn't follow a link, which `open` resolves and contains instead
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let module = match name.strip_suffix(".dol") {
            _ if kind.is_dir() => {
                if parts.len() < MAX_DEPTH && is_name(&name) {
                    parts.push(name);
                    let room = list_dir(&entry.path(), parts, limit, seen, names);
                    parts.pop();
                    if !room {
                        return false;
                    }
                }
                continue;
            }
            Some("_") if parts.is_empty() => continue,
            Some("_") => parts.join("."),
            Some(stem) if is_name(stem) => {
                let mut module = parts.join(".");
                if !module.is_empty() {
                    module.push('.');
                }
                module.push_str(stem);
                module
            }
            _ => continue,
        };
        if seen.contains(&module) {
            continue;
        }
        if names.len() == limit {
            return false;
        }
        seen.insert(module.clone());
        names.push(module);
    }
    true
}

/// Adds the canonical roots `entry` names under `base` to `roots`.
fn expand(base: &Path, entry: &str, roots: &mut Vec<PathBuf>) -> Result<(), String> {
    let entry = Path::new(entry);
    if entry.has_root() {
        return Err("not relative to the configuration's directory".into());
    }
    let mut found = vec![base.to_owned()];
    for component in entry.components() {
        let part = match component {
            Component::CurDir => continue,
            Component::Normal(part) => part,
            Component::ParentDir => return Err("`..` is not allowed".into()),
            Component::RootDir | Component::Prefix(_) => {
                return Err("not relative to the configuration's directory".into());
            }
        };
        let Some(pattern) = part.to_str().filter(|part| part.contains('*')) else {
            for dir in &mut found {
                dir.push(part);
            }
            continue;
        };
        let mut matched = Vec::new();
        for dir in found {
            // List only directories inside the base
            let Ok(dir) = contained(base, &dir) else {
                continue;
            };
            let Ok(listing) = fs::read_dir(&dir) else {
                continue;
            };
            let mut names: Vec<_> = listing
                .flatten()
                .filter_map(|entry| entry.file_name().into_string().ok())
                .filter(|name| wildcard(pattern, name))
                .collect();
            names.sort();
            for name in names {
                if matched.len() == MAX_ROOTS {
                    return Err(format!("expands to more than {MAX_ROOTS} directories"));
                }
                matched.push(dir.join(name));
            }
        }
        found = matched;
    }
    let mut kept = false;
    for dir in found {
        // A wildcard passes over what isn't a directory; a plain path names one
        let Ok(dir) = contained(base, &dir) else {
            continue;
        };
        if !dir.is_dir() {
            continue;
        }
        kept = true;
        if !roots.contains(&dir) {
            if roots.len() == MAX_ROOTS {
                return Err(format!("more than {MAX_ROOTS} roots"));
            }
            roots.push(dir);
        }
    }
    if kept {
        Ok(())
    } else {
        Err("names no directory inside the configuration's directory".into())
    }
}

/// The canonical path of `path`, which must lie under `base`.
pub(crate) fn contained(base: &Path, path: &Path) -> Result<PathBuf, String> {
    let canonical = dunce::canonicalize(path).map_err(|err| err.to_string())?;
    if canonical.starts_with(base) {
        Ok(canonical)
    } else {
        Err(format!("resolves outside {}", base.display()))
    }
}

/// The canonical path and stamp of `path` if it exists, as a regular file
/// under `root`.
fn stat_contained(root: &Path, path: &Path) -> Result<Option<(PathBuf, Stamp)>, String> {
    if fs::symlink_metadata(path).is_err() {
        return Ok(None);
    }
    let canonical = contained(root, path)?;
    match fs::metadata(&canonical) {
        Ok(meta) if meta.is_file() => Ok(Some((canonical, Stamp::of(&meta)))),
        _ => Err("not a regular file".into()),
    }
}

/// Reads `path` if it exists, as a regular file under `root`.
fn read_contained(root: &Path, path: &Path) -> Result<Option<(PathBuf, Stamp, String)>, String> {
    let Some((canonical, _)) = stat_contained(root, path)? else {
        return Ok(None);
    };
    // Opening a FIFO or device could block or read without end
    let file = open_nonblocking(&canonical).map_err(|err| err.to_string())?;
    // It may have been swapped since it was resolved
    let stamp = match file.metadata() {
        Ok(meta) if meta.is_file() => Stamp::of(&meta),
        _ => return Err("not a regular file".into()),
    };
    let mut text = String::new();
    file.take(MAX_MODULE_BYTES + 1)
        .read_to_string(&mut text)
        .map_err(|err| err.to_string())?;
    if text.len() as u64 > MAX_MODULE_BYTES {
        return Err(format!("larger than {MAX_MODULE_BYTES} bytes"));
    }
    Ok(Some((canonical, stamp, text)))
}

pub(crate) fn open_nonblocking(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    options.open(path)
}

/// Whether a module path segment is a plain name. `_` isn't one: `a/_.dol` is
/// module `a`.
fn is_name(part: &str) -> bool {
    !part.is_empty() && part != "_" && part.chars().all(|c| c.is_alphanumeric() || c == '_')
}

/// Whether `name` matches `pattern`, where `*` matches any run of characters
/// and a leading `.` must be matched explicitly.
fn wildcard(pattern: &str, name: &str) -> bool {
    if name.starts_with('.') && !pattern.starts_with('.') {
        return false;
    }
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or_default();
    let Some(mut rest) = name.strip_prefix(first) else {
        return false;
    };
    let parts: Vec<&str> = parts.collect();
    let Some((last, middle)) = parts.split_last() else {
        return rest.is_empty();
    };
    for part in middle {
        let Some(at) = rest.find(part) else {
            return false;
        };
        rest = &rest[at + part.len()..];
    }
    rest.len() >= last.len() && rest.ends_with(last)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    /// A scratch directory, removed when dropped.
    pub(crate) struct Directory(pub(crate) PathBuf);

    impl Directory {
        pub(crate) fn new() -> Self {
            static COUNT: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "dolang-lsp-modules-{}-{}",
                std::process::id(),
                COUNT.fetch_add(1, Ordering::Relaxed),
            ));
            fs::create_dir(&path).unwrap();
            Self(dunce::canonicalize(path).unwrap())
        }

        /// A scratch repository: a directory with a `.git`, which makes it
        /// a workspace's root.
        pub(crate) fn repo() -> Self {
            let tree = Self::new();
            tree.dir(".git");
            tree
        }

        pub(crate) fn write(&self, path: &str, text: &str) -> PathBuf {
            let path = self.0.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, text).unwrap();
            path
        }

        pub(crate) fn dir(&self, path: &str) -> PathBuf {
            let path = self.0.join(path);
            fs::create_dir_all(&path).unwrap();
            path
        }
    }

    impl Drop for Directory {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    /// The path and text of a module's source.
    fn opened(path: &ModulePath, module: &str) -> Option<(PathBuf, String)> {
        path.open(module).map(|(path, _, text)| (path, text))
    }

    fn load(dir: &Path, entries: &[&str]) -> ModulePath {
        let entries: Vec<String> = entries.iter().map(|&entry| entry.into()).collect();
        ModulePath::load(dir, &entries, true).unwrap()
    }

    #[test]
    fn wildcards_match_within_a_name() {
        assert!(wildcard("*", "stub"));
        assert!(wildcard("dolang-*", "dolang-ext-json"));
        assert!(wildcard("*-ext-*n", "dolang-ext-json"));
        assert!(wildcard("a*b*c", "abc"));
        assert!(!wildcard("a*b*c", "acb"));
        assert!(!wildcard("*", ".git"));
        assert!(wildcard(".*", ".git"));
        assert!(!wildcard("stub", "stubs"));
    }

    #[test]
    fn roots_expand_in_order_and_once() {
        let tree = Directory::new();
        let b = tree.dir("b/stub");
        let a = tree.dir("a/stub");
        tree.dir("c/other");
        tree.write("d/stub", "not a directory");
        let lib = tree.dir("lib");
        let path = load(&tree.0, &["lib", "*/stub", "./a/stub"]);
        assert_eq!(path.roots, [lib, a, b]);
    }

    #[test]
    fn modules_are_named_by_their_path_under_a_root() {
        let tree = Directory::new();
        tree.dir("lib");
        let path = load(&tree.0, &["lib"]);
        let flat = tree.write("lib/a.dol", "");
        let nested = tree.write("lib/a/b.dol", "");
        let package = tree.write("lib/c/_.dol", "");
        let ordinary = tree.write("lib/c/mod.dol", "");
        let outside = tree.write("x.dol", "");
        let odd = tree.write("lib/a-b.dol", "");
        let root = tree.write("lib/_.dol", "");
        let hidden = tree.write("lib/_/d.dol", "");
        assert_eq!(path.module_of(&flat).as_deref(), Some("a"));
        assert_eq!(path.module_of(&nested).as_deref(), Some("a.b"));
        assert_eq!(path.module_of(&package).as_deref(), Some("c"));
        assert_eq!(path.module_of(&outside), None);
        assert_eq!(path.module_of(&odd), None);
        assert_eq!(path.module_of(&ordinary).as_deref(), Some("c.mod"));
        assert_eq!(path.module_of(&root), None);
        assert_eq!(path.module_of(&hidden), None);

        assert_eq!(opened(&path, "a.b"), Some((nested, String::new())));
        assert_eq!(opened(&path, "c"), Some((package, String::new())));
        assert_eq!(opened(&path, "c.mod"), Some((ordinary, String::new())));
        assert_eq!(path.open("missing"), None);
        assert_eq!(path.open("c._"), None);
    }

    #[test]
    fn the_convention_is_lib_even_before_it_exists() {
        let tree = Directory::new();
        let path = ModulePath::convention(&tree.0).unwrap();
        assert!(path.bundled);
        assert_eq!(path.open("a"), None);
        let a = tree.write("lib/a.dol", "");
        assert_eq!(path.module_of(&a).as_deref(), Some("a"));
        assert_eq!(opened(&path, "a"), Some((a, String::new())));
        assert_eq!(path.module_of(&tree.write("a.dol", "")), None);
    }

    #[test]
    fn the_convention_checks_stubs_after_lib_but_never_runs_them() {
        let tree = Directory::new();
        let path = ModulePath::convention(&tree.0).unwrap();
        let stub = tree.write("stub/s/_.dol", "");
        let shadowed = tree.write("stub/a.dol", "stub");
        let a = tree.write("lib/a.dol", "lib");
        assert_eq!(path.module_of(&stub).as_deref(), Some("s"));
        assert_eq!(path.module_of(&shadowed).as_deref(), Some("a"));
        assert_eq!(opened(&path, "s"), Some((stub, String::new())));
        assert_eq!(opened(&path, "a"), Some((a, "lib".into())));
        assert_eq!(path.list(100), ["a", "s"]);
        let base = dunce::canonicalize(&tree.0).unwrap();
        assert_eq!(path.run_roots(), [base.join("lib")]);
    }

    #[test]
    fn earlier_roots_win() {
        let tree = Directory::new();
        let first = tree.write("one/m.dol", "1");
        tree.write("two/m.dol", "2");
        let path = load(&tree.0, &["one", "two"]);
        assert_eq!(opened(&path, "m"), Some((first, "1".into())));
    }

    #[test]
    fn listings_name_each_module_once_in_search_order() {
        let tree = Directory::new();
        tree.write("one/b.dol", "");
        tree.write("one/a/x.dol", "");
        tree.write("one/a/_.dol", "");
        tree.write("one/_.dol", "");
        tree.write("one/_/z.dol", "");
        tree.write("one/odd-name.dol", "");
        tree.write("one/odd-dir/y.dol", "");
        tree.write("one/notes.txt", "");
        tree.write("two/b.dol", "");
        tree.write("two/c/_.dol", "");
        tree.write("two/a.dol", "");
        let path = load(&tree.0, &["one", "two"]);
        assert_eq!(path.list(100), ["a", "a.x", "b", "c"]);
        assert_eq!(path.list(2), ["a", "a.x"]);
    }

    #[test]
    fn absolute_and_parent_entries_are_rejected() {
        let tree = Directory::new();
        let inner = tree.dir("inner");
        tree.dir("lib");
        let absolute = tree.0.join("lib").display().to_string();
        let path = load(&inner, &[&absolute, "../lib", "x/../../lib"]);
        assert_eq!(path.roots, Vec::<PathBuf>::new());
    }

    #[test]
    fn non_directory_root_is_rejected() {
        let tree = Directory::new();
        tree.write("file", "");
        let path = load(&tree.0, &["file", "missing"]);
        assert_eq!(path.roots, Vec::<PathBuf>::new());
    }

    #[test]
    fn oversized_module_is_rejected() {
        let tree = Directory::new();
        let big = "#".repeat(MAX_MODULE_BYTES as usize + 1);
        tree.write("lib/big.dol", &big);
        let path = load(&tree.0, &["lib"]);
        assert_eq!(path.open("big"), None);
    }

    #[test]
    fn module_names_stay_names() {
        let tree = Directory::new();
        tree.write("lib/a.dol", "");
        let path = load(&tree.0, &["lib"]);
        for name in ["", "a.", "..a", "a/b", "a\\b"] {
            assert_eq!(path.open(name), None, "{name:?}");
        }
    }

    #[cfg(unix)]
    mod unix {
        use std::os::unix::fs::symlink;

        use super::*;

        #[test]
        fn symlinked_root_outside_is_rejected() {
            let outside = Directory::new();
            outside.write("m.dol", "");
            let tree = Directory::new();
            symlink(&outside.0, tree.0.join("lib")).unwrap();
            tree.dir("pkg");
            symlink(&outside.0, tree.0.join("pkg/stub")).unwrap();
            let path = load(&tree.0, &["lib", "*/stub"]);
            assert_eq!(path.roots, Vec::<PathBuf>::new());
        }

        #[test]
        fn symlinked_root_inside_is_kept() {
            let tree = Directory::new();
            let real = tree.dir("real");
            symlink(&real, tree.0.join("lib")).unwrap();
            let path = load(&tree.0, &["lib"]);
            assert_eq!(path.roots, [real]);
        }

        #[test]
        fn wildcard_does_not_list_outside() {
            let outside = Directory::new();
            outside.dir("x/stub");
            let tree = Directory::new();
            symlink(&outside.0, tree.0.join("link")).unwrap();
            let path = load(&tree.0, &["link/*/stub"]);
            assert_eq!(path.roots, Vec::<PathBuf>::new());
        }

        #[test]
        fn listings_do_not_follow_linked_directories() {
            let outside = Directory::new();
            outside.write("m.dol", "");
            let tree = Directory::new();
            tree.write("lib/a.dol", "");
            symlink(&outside.0, tree.0.join("lib/out")).unwrap();
            let path = load(&tree.0, &["lib"]);
            assert_eq!(path.list(100), ["a"]);
        }

        #[test]
        fn symlinked_module_outside_its_root_is_rejected() {
            let outside = Directory::new();
            let target = outside.write("m.dol", "secret");
            let tree = Directory::new();
            // Even a file elsewhere in the configuration's directory
            let sibling = tree.write("other/n.dol", "sibling");
            tree.dir("lib");
            symlink(&target, tree.0.join("lib/m.dol")).unwrap();
            symlink(&sibling, tree.0.join("lib/n.dol")).unwrap();
            let path = load(&tree.0, &["lib"]);
            assert_eq!(path.open("m"), None);
            assert_eq!(path.open("n"), None);
        }

        #[test]
        fn symlink_swapped_in_after_load_is_rejected() {
            let outside = Directory::new();
            outside.write("m.dol", "secret");
            let tree = Directory::new();
            tree.write("lib/m.dol", "inside");
            let path = load(&tree.0, &["lib"]);
            assert!(path.open("m").is_some());

            fs::remove_dir_all(tree.0.join("lib")).unwrap();
            symlink(&outside.0, tree.0.join("lib")).unwrap();
            assert_eq!(path.open("m"), None);

            fs::remove_file(tree.0.join("lib")).unwrap();
            tree.dir("lib");
            symlink(outside.0.join("m.dol"), tree.0.join("lib/m.dol")).unwrap();
            assert_eq!(path.open("m"), None);
        }

        #[test]
        fn fifo_module_is_rejected() {
            let tree = Directory::new();
            tree.dir("lib");
            let fifo = tree.0.join("lib/m.dol");
            let c_path = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
            // SAFETY: the path is a valid NUL-terminated string
            assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
            let path = load(&tree.0, &["lib"]);
            assert_eq!(path.open("m"), None);
        }

        #[test]
        fn manifest_symlinked_module_outside_dep_root_is_rejected() {
            let outside = Directory::new();
            let secret = outside.write("s.dol", "secret");
            let dep = Directory::new();
            let dep_lib = dep.dir("lib");
            symlink(&secret, dep_lib.join("s.dol")).unwrap();
            let project = Directory::new();
            let manifest = project.write(
                ".doze/manifest.json",
                &serde_json::json!({
                    "format": 1,
                    "module_path": [dep_lib],
                })
                .to_string(),
            );
            let path = ModulePath::from_manifest(&project.0, &manifest).unwrap();
            assert_eq!(path.open("s"), None);
        }
    }

    #[test]
    fn from_manifest_loads_project_and_external_dep_roots() {
        let project = Directory::new();
        let dep = Directory::new();
        let dev = Directory::new();
        let dep_lib = dep.dir("lib");
        let dep_stub = dep.dir("stub");
        let dev_lib = dev.dir("lib");
        let dev_stub = dev.dir("stub");
        let dep_mod = dep.write("lib/util.dol", "dep");
        let dep_s = dep.write("stub/api.dol", "stub");
        let dev_mod = dev.write("lib/helper.dol", "dev");
        let dev_s = dev.write("stub/dev_api.dol", "dev_stub");
        // Shadowing check: runtime dep wins over dev dep, lib wins over stub
        dep.write("lib/shared.dol", "from_dep");
        dev.write("lib/shared.dol", "from_dev");
        dev.write("stub/util.dol", "stub_util");

        let manifest = project.write(
            ".doze/manifest.json",
            &serde_json::json!({
                "format": 1,
                "module_path": [dep_lib, dep_lib],
                "stub_path": [dep_stub],
                "dev_module_path": [dev_lib],
                "dev_stub_path": [dev_stub],
                "name": "app",
                "unknown_future_field": {"nested": [1, 2, 3]},
            })
            .to_string(),
        );
        let path = ModulePath::from_manifest(&project.0, &manifest).unwrap();
        assert!(path.bundled);
        assert_eq!(opened(&path, "util"), Some((dep_mod.clone(), "dep".into())));
        assert_eq!(opened(&path, "api"), Some((dep_s, "stub".into())));
        assert_eq!(opened(&path, "helper"), Some((dev_mod, "dev".into())));
        assert_eq!(opened(&path, "dev_api"), Some((dev_s, "dev_stub".into())));
        assert_eq!(
            opened(&path, "shared"),
            Some((dep_lib.join("shared.dol"), "from_dep".into()))
        );
        assert_eq!(path.module_of(&dep_mod).as_deref(), Some("util"));
        assert_eq!(
            path.run_roots(),
            [project.0.join("lib"), dep_lib.clone(), dev_lib.clone()]
        );

        // Project `lib/` and `stub/` work even if created after the manifest loaded
        let local = project.write("lib/util.dol", "local");
        assert_eq!(opened(&path, "util"), Some((local, "local".into())));
        let local_stub = project.write("stub/local_s.dol", "ls");
        assert_eq!(opened(&path, "local_s"), Some((local_stub, "ls".into())));
    }

    #[test]
    fn from_manifest_rejects_invalid_manifests() {
        let project = Directory::new();
        for (name, body, expected) in [
            ("bad_json.json", "{", "invalid JSON"),
            ("array.json", "[]", "JSON object"),
            ("no_format.json", "{}", "missing integer `format`"),
            ("newer.json", r#"{"format": 2}"#, "unsupported"),
            ("zero.json", r#"{"format": 0}"#, "unsupported"),
            (
                "relative.json",
                r#"{"format": 1, "module_path": ["lib"]}"#,
                "relative path",
            ),
            (
                "relative_dev.json",
                r#"{"format": 1, "dev_stub_path": ["stub"]}"#,
                "relative path",
            ),
            (
                "bad_type.json",
                r#"{"format": 1, "module_path": "lib"}"#,
                "must be an array",
            ),
            (
                "bad_item.json",
                r#"{"format": 1, "stub_path": [1]}"#,
                "array of strings",
            ),
        ] {
            let manifest = project.write(name, body);
            let err = ModulePath::from_manifest(&project.0, &manifest).unwrap_err();
            assert!(err.contains(expected), "{name}: {err}");
        }
    }
}
