//! The programs installed into the default install root, whose exports files
//! outside a project may import.
//!
//! `doze install` writes each program's bundle as `pkg/<name>.dolz` in the
//! site directory.  A bundle's manifest lists the modules it exports, each
//! with its source and, if it was checked when bundled, its typelib beside
//! it.  The typelib is a cache: one this checker can't read is replaced by a
//! check of the package's exports from source, against the bundled typelibs
//! and the package's other exports.
//!
//! Each export's source is kept too, and parsed when first asked for, so that
//! hover can find its declarations and their docs.  The unit serves lookups
//! alone: checks read the export's typelib.
//!
//! The site directory belongs to the user, unlike configuration, which comes
//! from whatever tree the editor opens, so the server reads it although it
//! lies outside every root.  Reading a bundle runs nothing in it.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ffi::OsString,
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, OnceLock},
};

use async_zip::base::read::mem::ZipFileReader;
use dolang_compile::{Unit, typeck};
use futures::executor::block_on;
use serde_json::Value;

use crate::{
    backend::compile_document,
    module_path::Stamp,
    settings,
    workspace::{Bundled, Library, PIPES, SCRIPTS, Written},
};

/// The most bundles a listing of the site directory reads
const MAX_PACKAGES: usize = 1024;
/// The largest bundle read
const MAX_BUNDLE_BYTES: u64 = 64 << 20;
/// The largest manifest read
const MAX_MANIFEST_BYTES: u64 = 64 << 10;
/// The largest source or typelib read from a bundle
const MAX_MEMBER_BYTES: u64 = 16 << 20;
/// The member describing a bundle, at the archive root
const MANIFEST: &str = "manifest.json";
/// The newest manifest format read
const FORMAT: i64 = 1;

/// The site directory of the default install root, as `_script.site_dir`
/// finds it: `site` in the platform's data directory for `dolang`, which
/// `fs.data_dir` puts under `data` on Windows.  Keep the two in step.
pub(crate) fn default_dir() -> Option<PathBuf> {
    let base = dirs::data_dir()?.join("dolang");
    #[cfg(windows)]
    let base = base.join("data");
    Some(base.join("site"))
}

/// The exports of the programs installed in a site directory, as last read.
pub(crate) struct Site {
    /// `None` reads nothing
    dir: Option<PathBuf>,
    bundled: Arc<Bundled>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// Each bundle read, by its file name
    packages: BTreeMap<OsString, Package>,
    /// Each export, from the first package by file name that exports it
    exports: HashMap<String, Arc<Export>>,
}

struct Package {
    stamp: Stamp,
    exports: Vec<(String, Arc<Export>)>,
}

/// An installed export: its typelib, which checks read, and its source, which
/// lookups read.
pub(crate) struct Export {
    pub(crate) written: Arc<Written>,
    /// `None` when the bundle holds no source the server can read
    source: Option<Source>,
}

/// An export's source, and its unit once parsed
struct Source {
    name: String,
    /// The source's path in the bundle, under the bundle's own path
    path: PathBuf,
    text: String,
    unit: OnceLock<Arc<Unit<'static>>>,
}

impl Export {
    /// The export's unit, parsed from its source, for finding its
    /// declarations.  A check never reads it.
    pub(crate) fn unit(&self) -> Option<Arc<Unit<'static>>> {
        let source = self.source.as_ref()?;
        let unit = source.unit.get_or_init(|| {
            let prelude = settings::default_prelude();
            let text = source.text.clone();
            Arc::new(compile_document(
                &source.path,
                text,
                &prelude,
                Some(&source.name),
            ))
        });
        Some(unit.clone())
    }
}

impl Site {
    pub(crate) fn new(dir: Option<PathBuf>, bundled: Arc<Bundled>) -> Self {
        Self {
            dir,
            bundled,
            state: Mutex::default(),
        }
    }

    /// An installed export.
    pub(crate) fn get(&self, name: &str) -> Option<Arc<Export>> {
        self.state().exports.get(name).cloned()
    }

    /// Brings the exports up to the bundles in the site directory, reading
    /// those added or changed since the last refresh and dropping those
    /// removed.  Returns whether any export changed.
    ///
    /// A reinstalled program's exports are new, so checks against the old
    /// ones are no longer valid.
    pub(crate) fn refresh(&self) -> bool {
        let Some(dir) = &self.dir else {
            return false;
        };
        let listed = list(&dir.join("pkg"));
        let stale: Vec<_> = {
            let state = self.state();
            (listed.iter())
                .filter(|(name, (_, stamp))| {
                    state
                        .packages
                        .get(*name)
                        .is_none_or(|old| old.stamp != *stamp)
                })
                .map(|(name, (path, stamp))| (name.clone(), path.clone(), *stamp))
                .collect()
        };
        // Read outside the lock
        let read: Vec<_> = (stale.into_iter())
            .map(|(name, path, stamp)| {
                let exports = self.load(&path).unwrap_or_else(|err| {
                    log::error!("installed bundle {} is unreadable: {err}", path.display());
                    Vec::new()
                });
                (name, Package { stamp, exports })
            })
            .collect();
        let mut state = self.state();
        let before = state.packages.len();
        state.packages.retain(|name, _| listed.contains_key(name));
        let changed = before != state.packages.len() || !read.is_empty();
        if !changed {
            return false;
        }
        state.packages.extend(read);
        let mut exports = HashMap::new();
        for (file, package) in &state.packages {
            for (name, export) in &package.exports {
                match exports.contains_key(name) {
                    true => log::error!(
                        "installed bundle {} exports {name}, which another exports",
                        file.display()
                    ),
                    false => {
                        exports.insert(name.clone(), export.clone());
                    }
                }
            }
        }
        state.exports = exports;
        true
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("site lock poisoned")
    }

    /// The exports of the bundle at `path`, each from its typelib, else
    /// checked from source.  An export neither yields is logged and left out.
    fn load(&self, path: &Path) -> Result<Vec<(String, Arc<Export>)>, String> {
        let data = read_capped(path, MAX_BUNDLE_BYTES)?;
        let archive = block_on(ZipFileReader::new(data)).map_err(|err| err.to_string())?;
        let manifest = read(&archive, MANIFEST, MAX_MANIFEST_BYTES)?
            .ok_or_else(|| "it has no manifest".to_owned())?;
        let manifest = Manifest::parse(&manifest)?;
        let mut typed = Vec::new();
        let mut sources = Vec::new();
        for name in &manifest.exports {
            let relative = name.replace('.', "/");
            let in_lib =
                |ext: &str| member(&archive, &format!("{}/{relative}.{ext}", manifest.lib));
            let dir = match in_lib("dol").or_else(|| in_lib("dolt")) {
                Some(_) => &manifest.lib,
                None => &manifest.stub,
            };
            let stem = format!("{dir}/{relative}");
            let source = |text| Source {
                name: name.clone(),
                path: path.join(format!("{stem}.dol")),
                text,
                unit: OnceLock::new(),
            };
            let typelib = read(&archive, &format!("{stem}.dolt"), MAX_MEMBER_BYTES)?;
            if let Some(written) = typelib.and_then(|bytes| from_typelib(&bytes, name)) {
                // The source only serves lookups, so the export stands without it
                let text = read(&archive, &format!("{stem}.dol"), MAX_MEMBER_BYTES)
                    .ok()
                    .flatten()
                    .and_then(|bytes| String::from_utf8(bytes).ok());
                let export = Export {
                    written: Arc::new(written),
                    source: text.map(source),
                };
                typed.push((name.clone(), Arc::new(export)));
                continue;
            }
            match read(&archive, &format!("{stem}.dol"), MAX_MEMBER_BYTES)? {
                Some(bytes) => match String::from_utf8(bytes) {
                    Ok(text) => sources.push(source(text)),
                    Err(_) => log::error!("{}: export {name} isn't UTF-8", path.display()),
                },
                None => log::error!("{}: export {name} has no source", path.display()),
            }
        }
        let checked = match sources.is_empty() {
            true => Vec::new(),
            false => self.check_sources(path, sources, &typed),
        };
        typed.extend(checked);
        Ok(typed)
    }

    /// The exports `sources`, with the typelibs of a check of them together
    /// against the package's exports `typed` and the bundled modules.  Each
    /// keeps the unit checked as its own.  An export whose typelib can't be
    /// written is logged and left out.
    fn check_sources(
        &self,
        bundle: &Path,
        sources: Vec<Source>,
        typed: &[(String, Arc<Export>)],
    ) -> Vec<(String, Arc<Export>)> {
        let prelude = settings::default_prelude();
        let units: Vec<_> = (sources.iter())
            .map(|source| {
                let text = source.text.clone();
                let unit = compile_document(&source.path, text, &prelude, Some(&source.name));
                let unit = Arc::new(unit);
                let _ = source.unit.set(unit.clone());
                unit
            })
            .collect();
        let own: Vec<_> = (typed.iter())
            .map(|(_, export)| &export.written.typelib)
            .collect();
        // What the sources need, and the bundled modules that provides
        let mut depends = Vec::new();
        let mut libraries: Vec<Arc<Library>> = Vec::new();
        {
            let mut probe = new_check();
            for unit in &units {
                depends.push(probe.unit(unit).ok().map(|id| owned(probe.depends(id))));
            }
            for &typelib in &own {
                let _ = probe.typelib(typelib);
            }
            let mut queue = owned(probe.missing());
            let mut seen: HashSet<String> = queue.iter().cloned().collect();
            while let Some(name) = queue.pop() {
                let Some(library) = self.bundled.get(&name) else {
                    continue;
                };
                for next in &library.depends {
                    if seen.insert(next.clone()) {
                        queue.push(next.clone());
                    }
                }
                libraries.push(library);
            }
        }
        let mut check = new_check();
        check.typelibs(true);
        let ids: Vec<_> = (sources.iter().zip(&units))
            .map(|(source, unit)| {
                check
                    .unit(unit)
                    .inspect_err(|err| {
                        log::error!("{}: export {}: {err}", bundle.display(), source.name)
                    })
                    .ok()
            })
            .collect();
        for typelib in (own.iter().copied()).chain(libraries.iter().map(|library| &library.typelib))
        {
            if let Err(err) = check.typelib(typelib) {
                log::error!(
                    "{}: cannot check against {}: {err}",
                    bundle.display(),
                    typelib.module()
                );
            }
        }
        let checked = check.run();
        let written: Vec<_> = (sources.iter().zip(ids).zip(depends))
            .map(|((source, id), depends)| {
                let typelib = checked
                    .typelib_owned(id?)
                    .inspect_err(|err| {
                        log::error!("{}: export {}: {err}", bundle.display(), source.name)
                    })
                    .ok()?;
                Some(Written {
                    typelib,
                    depends: depends?,
                })
            })
            .collect();
        (sources.into_iter().zip(written))
            .filter_map(|(source, written)| {
                let name = source.name.clone();
                let export = Export {
                    written: Arc::new(written?),
                    source: Some(source),
                };
                Some((name, Arc::new(export)))
            })
            .collect()
    }
}

/// A check nominating the types the server's checks do.
fn new_check<'u>() -> typeck::Check<'u> {
    let mut check = typeck::Check::new();
    check
        .pipes(PIPES[0], PIPES[1])
        .scripts(SCRIPTS[0], SCRIPTS[1]);
    check
}

fn owned(names: Vec<&str>) -> Vec<String> {
    names.into_iter().map(str::to_owned).collect()
}

/// A typelib of the export `name`, if this checker reads `bytes` as one.
fn from_typelib(bytes: &[u8], name: &str) -> Option<Written> {
    let typelib = typeck::Typelib::read_owned(bytes).ok()?;
    if typelib.module() != name {
        return None;
    }
    let depends = {
        let mut check = new_check();
        let id = check.typelib(&typelib).ok()?;
        owned(check.depends(id))
    };
    Some(Written { typelib, depends })
}

/// The bundles in `dir`, by file name, with their paths and stamps.
fn list(dir: &Path) -> BTreeMap<OsString, (PathBuf, Stamp)> {
    let mut found = BTreeMap::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return found;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "dolz") {
            continue;
        }
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        if found.len() == MAX_PACKAGES {
            log::error!(
                "more than {MAX_PACKAGES} installed bundles in {}",
                dir.display()
            );
            break;
        }
        found.insert(entry.file_name(), (path, Stamp::of(&meta)));
    }
    found
}

/// The contents of the file at `path`, up to `limit` bytes.
fn read_capped(path: &Path, limit: u64) -> Result<Vec<u8>, String> {
    let mut data = Vec::new();
    File::open(path)
        .and_then(|file| file.take(limit + 1).read_to_end(&mut data))
        .map_err(|err| err.to_string())?;
    match data.len() as u64 > limit {
        true => Err(format!("it is larger than {limit} bytes")),
        false => Ok(data),
    }
}

/// The index of the archive's member `name`.
fn member(archive: &ZipFileReader, name: &str) -> Option<usize> {
    (archive.file().entries().iter())
        .position(|entry| entry.filename().as_str().is_ok_and(|entry| entry == name))
}

/// The contents of the archive's member `name`, if it has one, up to
/// `limit` bytes.
fn read(archive: &ZipFileReader, name: &str, limit: u64) -> Result<Option<Vec<u8>>, String> {
    let Some(index) = member(archive, name) else {
        return Ok(None);
    };
    let size = archive.file().entries()[index].uncompressed_size();
    if size > limit {
        return Err(format!("{name} is larger than {limit} bytes"));
    }
    let mut data = Vec::new();
    block_on(async {
        let mut reader = archive.reader_with_entry(index).await?;
        reader.read_to_end_checked(&mut data).await
    })
    .map_err(|err| format!("{name}: {err}"))?;
    Ok(Some(data))
}

/// What the server reads of a bundle's manifest.
struct Manifest {
    /// The directory modules are in
    lib: String,
    /// The directory checker-only stub modules are in
    stub: String,
    exports: Vec<String>,
}

impl Manifest {
    /// Reads a manifest as `_bundle.read_manifest` does, ignoring the keys
    /// the server doesn't need.
    fn parse(data: &[u8]) -> Result<Self, String> {
        let value: Value =
            serde_json::from_slice(data).map_err(|err| format!("manifest: {err}"))?;
        let Value::Object(fields) = value else {
            return Err("the manifest isn't an object".to_owned());
        };
        let format = (fields.get("format").and_then(Value::as_i64))
            .ok_or_else(|| "the manifest has no integer format".to_owned())?;
        if format > FORMAT {
            return Err(format!("bundle format {format} is newer than {FORMAT}"));
        }
        let strings = |key: &str, default: &[&str]| -> Result<Vec<String>, String> {
            match fields.get(key) {
                None | Some(Value::Null) => Ok(default.iter().map(|&s| s.to_owned()).collect()),
                Some(Value::Array(items)) => (items.iter())
                    .map(|item| item.as_str().map(str::to_owned))
                    .collect::<Option<_>>()
                    .ok_or_else(|| format!("the manifest's {key} isn't an array of strings")),
                Some(_) => Err(format!("the manifest's {key} isn't an array")),
            }
        };
        let first = |key: &str, default: &str| -> Result<String, String> {
            strings(key, &[default])?
                .into_iter()
                .next()
                .ok_or_else(|| format!("the manifest's {key} is empty"))
        };
        let lib = first("module_path", "lib")?;
        let stub = first("stub_path", "stub")?;
        let exports = strings("exports", &[])?;
        if let Some(bad) = exports.iter().find(|name| !module_name(name)) {
            return Err(format!(
                "the manifest exports an invalid module name: {bad}"
            ));
        }
        Ok(Self { lib, stub, exports })
    }
}

/// Whether `name` is a module name: identifiers joined by `.`.
fn module_name(name: &str) -> bool {
    name.split('.').all(|part| {
        let mut chars = part.chars();
        chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use async_zip::{Compression, ZipEntryBuilder, base::write::ZipFileWriter};

    use super::*;
    use crate::{module_path::tests::Directory, typelib_index};

    /// Writes a bundle at `path` holding `manifest` and `members`, by name.
    pub(crate) fn write_bundle(path: &Path, manifest: &str, members: &[(&str, &[u8])]) {
        let data = block_on(async {
            let mut writer = ZipFileWriter::new(Vec::new());
            let manifest = [(MANIFEST, manifest.as_bytes())];
            for (name, data) in manifest.iter().chain(members) {
                let entry = ZipEntryBuilder::new((*name).into(), Compression::Deflate);
                writer.write_entry_whole(entry, data).await.unwrap();
            }
            writer.close().await.unwrap()
        });
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
    }

    /// A site in `dir` with the bundled modules.
    fn site(dir: &Directory) -> Site {
        Site::new(Some(dir.0.clone()), Arc::default())
    }

    /// The bytes of the typelib a check of `source` as the module `name` writes,
    /// against the bundled modules it needs.
    fn typelib_bytes(site: &Site, name: &str, source: &str) -> Vec<u8> {
        let prelude = settings::default_prelude();
        let path = Path::new("host.dol");
        let unit = compile_document(path, source.to_owned(), &prelude, Some(name));
        let mut libraries: Vec<Arc<Library>> = Vec::new();
        let mut queue = {
            let mut probe = new_check();
            probe.unit(&unit).unwrap();
            owned(probe.missing())
        };
        let mut seen: HashSet<String> = queue.iter().cloned().collect();
        while let Some(module) = queue.pop() {
            let Some(library) = site.bundled.get(&module) else {
                continue;
            };
            for next in &library.depends {
                if seen.insert(next.clone()) {
                    queue.push(next.clone());
                }
            }
            libraries.push(library);
        }
        let mut check = new_check();
        check.typelibs(true);
        let id = check.unit(&unit).unwrap();
        for library in &libraries {
            check.typelib(&library.typelib).unwrap();
        }
        let mut bytes = Vec::new();
        check.run().typelib(id, &mut bytes).unwrap();
        bytes
    }

    /// Whether the bundled typelibs the exports' sources need are here,
    /// which only `dodo lsp-test` bundles.
    fn bundled() -> bool {
        typelib_index::lookup("std").is_some()
    }

    #[test]
    fn exports_without_usable_typelibs_are_checked_from_source() {
        if !bundled() {
            return;
        }
        let dir = Directory::new();
        let bundle = dir.0.join("pkg/host.dolz");
        write_bundle(
            &bundle,
            r#"{"format": 1, "exports": ["a.b", "c", "s"]}"#,
            &[
                ("main.dol", b""),
                ("lib/a/b.dol", b"import c\npub def f x@Int\n  c.g $x\n"),
                ("lib/c.dol", b"pub def g x@Int\n  x\n"),
                // Not this checker's typelib
                ("lib/c.dolt", b"junk"),
                ("stub/s.dol", b"pub def h() -> Int\n  ...\n"),
            ],
        );
        let site = site(&dir);
        assert!(site.refresh());
        let b = site.get("a.b").unwrap();
        let depends = &b.written.depends;
        assert!(depends.contains(&"c".to_owned()), "{depends:?}");
        for name in ["a.b", "c", "s"] {
            let export = site.get(name).unwrap();
            assert_eq!(export.written.typelib.module(), name);
        }
        // Each keeps the unit checked of its source
        let unit = site.get("c").unwrap().unit().unwrap();
        assert_eq!(unit.source(), "pub def g x@Int\n  x\n");
        // A module the bundle holds but doesn't export isn't seen
        assert!(site.get("main").is_none());
    }

    #[test]
    fn exports_are_read_from_their_typelibs() {
        if !bundled() {
            return;
        }
        let dir = Directory::new();
        write_bundle(
            &dir.0.join("pkg/from.dolz"),
            r#"{"format": 1, "exports": ["host"]}"#,
            &[
                ("main.dol", b""),
                ("lib/host.dol", b"pub def f x@Int\n  x\n"),
            ],
        );
        let site = site(&dir);
        site.refresh();
        let typelib = typelib_bytes(&site, "host", "pub def f x@Int\n  x\n");
        // The typelib stands for the export, whatever its source says
        fs::remove_dir_all(dir.0.join("pkg")).unwrap();
        write_bundle(
            &dir.0.join("pkg/host.dolz"),
            r#"{"format": 1, "exports": ["host"]}"#,
            &[
                ("main.dol", b""),
                ("lib/host.dol", b"pub def\n"),
                ("lib/host.dolt", &typelib),
            ],
        );
        assert!(site.refresh());
        let export = site.get("host").unwrap();
        assert_eq!(export.written.typelib.module(), "host");
        assert!(export.written.depends.contains(&"std".to_owned()));
        // Lookups read the source beside it
        assert_eq!(export.unit().unwrap().source(), "pub def\n");
    }

    #[test]
    fn unreadable_bundles_are_passed_over() {
        let dir = Directory::new();
        let source: &[(&str, &[u8])] = &[("main.dol", b""), ("lib/a.dol", b"")];
        write_bundle(
            &dir.0.join("pkg/newer.dolz"),
            r#"{"format": 2, "exports": ["a"]}"#,
            source,
        );
        write_bundle(
            &dir.0.join("pkg/invalid.dolz"),
            r#"{"format": 1, "exports": ["a-b"]}"#,
            source,
        );
        write_bundle(&dir.0.join("pkg/array.dolz"), "[]", source);
        dir.write("pkg/text.dolz", "not a bundle");
        // Only bundles are read
        write_bundle(
            &dir.0.join("pkg/other.zip"),
            r#"{"format": 1, "exports": ["a"]}"#,
            source,
        );
        let site = site(&dir);
        assert!(site.refresh());
        assert!(site.get("a").is_none());
        assert!(site.state().exports.is_empty());
    }

    #[test]
    fn refreshes_follow_installs() {
        if !bundled() {
            return;
        }
        let dir = Directory::new();
        let site = site(&dir);
        // No site directory yet
        assert!(!site.refresh());
        let install = |name: &str, source: &[u8]| {
            write_bundle(
                &dir.0.join(format!("pkg/{name}.dolz")),
                r#"{"format": 1, "exports": ["host"]}"#,
                &[("main.dol", b""), ("lib/host.dol", source)],
            );
        };
        install("b", b"pub def f x@Int\n  x\n");
        assert!(site.refresh());
        let first = site.get("host").unwrap();
        assert!(!site.refresh());
        assert!(Arc::ptr_eq(&first, &site.get("host").unwrap()));

        // A reinstall replaces the export
        install("b", b"pub def f x@Str\n  x # changed\n");
        assert!(site.refresh());
        let second = site.get("host").unwrap();
        assert!(!Arc::ptr_eq(&first, &second));

        // Of two packages exporting a name, the first by file name has it
        install("a", b"pub def g()\n  nil\n");
        assert!(site.refresh());
        let third = site.get("host").unwrap();
        assert!(!Arc::ptr_eq(&second, &third));

        fs::remove_file(dir.0.join("pkg/a.dolz")).unwrap();
        assert!(site.refresh());
        assert!(Arc::ptr_eq(&second, &site.get("host").unwrap()));
        fs::remove_file(dir.0.join("pkg/b.dolz")).unwrap();
        assert!(site.refresh());
        assert!(site.get("host").is_none());
    }
}
