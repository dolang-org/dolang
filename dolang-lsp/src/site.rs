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
//! `doze install --editable` writes a link file `pkg/<name>.json` instead:
//! the manifest of an unpacked bundle, with the absolute paths of the
//! program's module directories.  Its exports are checked from their sources
//! there, which a refresh stamps, so an edit to a host's API reaches the checks
//! of its plugins at the next refresh.
//!
//! Each export's source is kept too, and parsed when first asked for, so that
//! hover can find its declarations and their docs.  The unit serves lookups
//! alone: checks read the export's typelib.
//!
//! `dolang --check` reads the same exports in `_site.dol`.  Keep the two in
//! step.
//!
//! The site directory belongs to the user, unlike configuration, which comes
//! from whatever tree the editor opens, so the server reads it although it
//! lies outside every root.  Reading a bundle or link file runs nothing in it.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ffi::OsString,
    fs,
    io::Read,
    path::{MAIN_SEPARATOR, Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
};

use async_zip::base::read::mem::ZipFileReader;
use futures::{AsyncReadExt, executor::block_on};
use serde_json::Value;
use tower_lsp_server::ls_types::Uri;

use crate::{
    interface::{self, Interface, Parsed},
    lookup::SOURCE_SCHEME,
    module_path::{self, Stamp},
    settings,
    workspace::Bundled,
};

/// The most bundles and link files a listing of the site directory reads
const MAX_PACKAGES: usize = 1024;
/// The largest bundle read
const MAX_BUNDLE_BYTES: u64 = 64 << 20;
/// The largest manifest or link file read
const MAX_MANIFEST_BYTES: u64 = 64 << 10;
/// The largest source or typelib read from a bundle
const MAX_MEMBER_BYTES: u64 = 16 << 20;
/// The member describing a bundle, at the archive root
const MANIFEST: &str = "manifest.json";
/// The newest manifest format read
const FORMAT: i64 = 1;

/// The site directory of the default install root, as `_script.site_dir`
/// finds it: `site` in the platform's local data directory for `dolang`, which
/// `fs.data_local_dir` puts under `data` on Windows.  Keep the two in step.
pub(crate) fn default_dir() -> Option<PathBuf> {
    let base = dirs::data_local_dir()?.join("dolang");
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
    /// Each bundle or link file read, by its file name
    packages: BTreeMap<OsString, Package>,
    /// Each export, from the first package by file name that exports it
    exports: HashMap<String, Arc<Interface>>,
}

/// A bundle's or link file's exports: each one's typelib, which checks read,
/// with its source, which lookups read, unless the bundle holds none the
/// server can read.
struct Package {
    stamp: Stamp,
    /// The files a link file's exports were read from or looked for, with
    /// their stamps then, `None` for one that was absent
    sources: Sources,
    exports: Vec<(String, Arc<Interface>)>,
}

type Sources = Vec<(PathBuf, Option<Stamp>)>;

/// What reading a bundle or link file yields: its exports, and for a link
/// file the sources they depend on.
type Loaded = (Vec<(String, Arc<Interface>)>, Sources);

impl Site {
    pub(crate) fn new(dir: Option<PathBuf>, bundled: Arc<Bundled>) -> Self {
        Self {
            dir,
            bundled,
            state: Mutex::default(),
        }
    }

    /// An installed export.
    pub(crate) fn get(&self, name: &str) -> Option<Arc<Interface>> {
        self.state().exports.get(name).cloned()
    }

    /// The source of the export at `uri`, as the exports locate theirs.
    pub(crate) fn source(&self, uri: &Uri) -> Option<Arc<Parsed>> {
        let state = self.state();
        let mut exports = state.exports.values();
        exports
            .find(|export| export.uri() == Some(uri))?
            .source()
            .cloned()
    }

    /// Brings the exports up to the bundles and link files in the site
    /// directory, reading those added or changed since the last refresh, or
    /// whose exports' sources changed, and dropping those removed.  Returns
    /// whether any export changed.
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
                    state.packages.get(*name).is_none_or(|old| {
                        old.stamp != *stamp
                            || (old.sources.iter()).any(|(path, then)| file_stamp(path) != *then)
                    })
                })
                .map(|(name, (path, stamp))| (name.clone(), path.clone(), *stamp))
                .collect()
        };
        // Read outside the lock
        let read: Vec<_> = (stale.into_iter())
            .map(|(name, path, stamp)| {
                let loaded = match is_link(&path) {
                    true => self.load_link(&path),
                    false => self.load(&path).map(|exports| (exports, Vec::new())),
                };
                let (exports, sources) = loaded.unwrap_or_else(|err| {
                    log::error!("installed program {} is unreadable: {err}", path.display());
                    Default::default()
                });
                let package = Package {
                    stamp,
                    sources,
                    exports,
                };
                (name, package)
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
                        "installed program {} exports {name}, which another exports",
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
    fn load(&self, path: &Path) -> Result<Vec<(String, Arc<Interface>)>, String> {
        let data = read_capped(path, MAX_BUNDLE_BYTES)?;
        let archive = block_on(ZipFileReader::new(data)).map_err(|err| err.to_string())?;
        let manifest = read(&archive, MANIFEST, MAX_MANIFEST_BYTES)?
            .ok_or_else(|| "it has no manifest".to_owned())?;
        let manifest = Manifest::parse(&manifest, false)?;
        let mut typed = Vec::new();
        let mut sources = Vec::new();
        for name in &manifest.exports {
            let relative = name.replace('.', "/");
            let has = |stem: &str, ext: &str| member(&archive, &format!("{stem}.{ext}")).is_some();
            let stem = (manifest.dirs())
                .map(|dir| format!("{dir}/{relative}"))
                .find(|stem| has(stem, "dol") || has(stem, "dolt"));
            let Some(stem) = stem else {
                log::error!("{}: export {name} has no source", path.display());
                continue;
            };
            // The source's path in the bundle is under the bundle's own
            let source = |text| {
                let path = path.join(format!("{stem}.dol"));
                Arc::new(Parsed::new(path, Some(name.clone()), text))
            };
            let typelib = read(&archive, &format!("{stem}.dolt"), MAX_MEMBER_BYTES)?;
            let typelib = typelib.and_then(|bytes| Interface::read(&bytes, name).ok());
            if let Some(interface) = typelib {
                // The source only serves lookups, so the export stands without it
                let text = read(&archive, &format!("{stem}.dol"), MAX_MEMBER_BYTES)
                    .ok()
                    .flatten()
                    .and_then(|bytes| String::from_utf8(bytes).ok());
                let interface = match text {
                    Some(text) => {
                        let source = source(text);
                        let uri = source_uri(path, &source);
                        interface.with_source(source, uri)
                    }
                    None => interface,
                };
                typed.push((name.clone(), Arc::new(interface)));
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

    /// The exports of the link file at `path`, each checked from its source in
    /// the program's module or stub directory, with the files read or looked
    /// for.  An export with no readable source is logged and left out.
    fn load_link(&self, path: &Path) -> Result<Loaded, String> {
        let manifest = Manifest::parse(&read_capped(path, MAX_MANIFEST_BYTES)?, true)?;
        let mut sources = Vec::new();
        let mut seen = Vec::new();
        for name in &manifest.exports {
            let relative = format!("{}.dol", name.replace('.', "/"));
            let mut found = None;
            for dir in manifest.dirs() {
                let file = Path::new(dir).join(&relative);
                let stamp = file_stamp(&file);
                seen.push((file.clone(), stamp));
                if stamp.is_some() {
                    found = Some(file);
                    break;
                }
            }
            let Some(file) = found else {
                log::error!("{}: export {name} has no source", path.display());
                continue;
            };
            let text = read_capped(&file, MAX_MEMBER_BYTES)
                .and_then(|bytes| String::from_utf8(bytes).map_err(|_| "it isn't UTF-8".into()));
            match text {
                Ok(text) => sources.push(Arc::new(Parsed::new(file, Some(name.clone()), text))),
                Err(err) => log::error!(
                    "{}: export {name}: {}: {err}",
                    path.display(),
                    file.display()
                ),
            }
        }
        let exports = match sources.is_empty() {
            true => Vec::new(),
            false => self.check_sources(path, sources, &[]),
        };
        Ok((exports, seen))
    }

    /// The exports `sources`, with the typelibs of a check of them together
    /// against the package's exports `typed` and the bundled modules.  Each
    /// keeps the unit checked as its own.  An export whose typelib can't be
    /// written is logged and left out.
    fn check_sources(
        &self,
        bundle: &Path,
        sources: Vec<Arc<Parsed>>,
        typed: &[(String, Arc<Interface>)],
    ) -> Vec<(String, Arc<Interface>)> {
        let name = |source: &Parsed| source.module().unwrap_or_default().to_owned();
        let units: Vec<_> = (sources.iter())
            .map(|source| source.unit(|| settings::default_prelude().into()))
            .collect();
        let own: Vec<_> = typed.iter().map(|(_, export)| export.typelib()).collect();
        // What the sources need, and the bundled modules that provides
        let mut depends = Vec::new();
        let mut bundled: Vec<Arc<Interface>> = Vec::new();
        {
            let mut probe = interface::check();
            for unit in &units {
                let id = probe.unit(unit).ok();
                depends.push(id.map(|id| interface::depends(&probe, id)));
            }
            for &typelib in &own {
                let _ = probe.typelib(typelib);
            }
            let mut queue: Vec<String> = (probe.missing().into_iter()).map(str::to_owned).collect();
            let mut seen: HashSet<String> = queue.iter().cloned().collect();
            while let Some(name) = queue.pop() {
                let Some(interface) = self.bundled.get(&name) else {
                    continue;
                };
                for next in interface.depends() {
                    if seen.insert(next.clone()) {
                        queue.push(next.clone());
                    }
                }
                bundled.push(interface);
            }
        }
        let mut check = interface::check();
        check.typelibs(true);
        let ids: Vec<_> = (sources.iter().zip(&units))
            .map(|(source, unit)| {
                check
                    .unit(unit)
                    .inspect_err(|err| {
                        log::error!("{}: export {}: {err}", bundle.display(), name(source))
                    })
                    .ok()
            })
            .collect();
        let bundled = bundled.iter().map(|interface| interface.typelib());
        for typelib in own.iter().copied().chain(bundled) {
            if let Err(err) = check.typelib(typelib) {
                log::error!(
                    "{}: cannot check against {}: {err}",
                    bundle.display(),
                    typelib.module()
                );
            }
        }
        let checked = check.run();
        (sources.iter().zip(ids).zip(depends))
            .filter_map(|((source, id), depends)| {
                let typelib = checked
                    .typelib_owned(id?)
                    .inspect_err(|err| {
                        log::error!("{}: export {}: {err}", bundle.display(), name(source))
                    })
                    .ok()?;
                let written = Interface::written(typelib, depends?);
                let uri = match is_link(bundle) {
                    true => Uri::from_file_path(source.path()),
                    false => source_uri(bundle, source),
                };
                let export = written.with_source(source.clone(), uri);
                Some((name(source), Arc::new(export)))
            })
            .collect()
    }
}

/// The URI of `source`, a member of `bundle`.  The site has one bundle of each
/// file name, so the name stands for it.
fn source_uri(bundle: &Path, source: &Parsed) -> Option<Uri> {
    let file = bundle.file_name()?.to_str()?;
    let member = source.path().strip_prefix(bundle).ok()?.to_str()?;
    let member = member.replace(MAIN_SEPARATOR, "/");
    format!("{SOURCE_SCHEME}:/pkg/{file}/{member}").parse().ok()
}

/// Whether the installed program at `path` is a link file rather than a
/// bundle.
fn is_link(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "json")
}

/// The stamp of the file at `path`, or `None` if there is no such file.
fn file_stamp(path: &Path) -> Option<Stamp> {
    let meta = fs::metadata(path).ok()?;
    meta.is_file().then(|| Stamp::of(&meta))
}

/// The bundles and link files in `dir`, by file name, with their paths and
/// stamps.
fn list(dir: &Path) -> BTreeMap<OsString, (PathBuf, Stamp)> {
    let mut found = BTreeMap::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return found;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path
            .extension()
            .is_none_or(|ext| ext != "dolz" && ext != "json")
        {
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
                "more than {MAX_PACKAGES} installed programs in {}",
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
    let file = module_path::open_nonblocking(path).map_err(|err| err.to_string())?;
    if !file.metadata().map_err(|err| err.to_string())?.is_file() {
        return Err("not a regular file".to_owned());
    }
    let mut data = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut data)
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
        let reader = archive.reader_with_entry(index).await?;
        let mut limited = reader.take(limit + 1);
        limited.read_to_end(&mut data).await?;
        Ok::<(), async_zip::error::ZipError>(())
    })
    .map_err(|err| format!("{name}: {err}"))?;
    if data.len() as u64 > limit {
        return Err(format!("{name} is larger than {limit} bytes"));
    }
    Ok(Some(data))
}

/// What the server reads of a bundle's manifest or a link file.
struct Manifest {
    /// The directories modules are in, absolute in a link file
    lib: Vec<String>,
    /// The directories checker-only stub modules are in, absolute in a link
    /// file
    stub: Vec<String>,
    exports: Vec<String>,
}

impl Manifest {
    /// Reads a manifest as `_bundle.read_manifest` does, or a link file's if
    /// `linked`, ignoring the keys the server doesn't need.
    fn parse(data: &[u8], linked: bool) -> Result<Self, String> {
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
        let lib = strings("module_path", &["lib"])?;
        let stub = strings("stub_path", &["stub"])?;
        if linked
            && let Some(dir) = (lib.iter().chain(&stub)).find(|dir| !Path::new(dir).is_absolute())
        {
            return Err(format!("the link file holds a relative path: {dir}"));
        }
        let exports = strings("exports", &[])?;
        if let Some(bad) = exports.iter().find(|name| !module_name(name)) {
            return Err(format!(
                "the manifest exports an invalid module name: {bad}"
            ));
        }
        Ok(Self { lib, stub, exports })
    }

    /// The module directories, then the stub directories, in the order an
    /// export's source is looked for.
    fn dirs(&self) -> impl Iterator<Item = &String> {
        self.lib.iter().chain(&self.stub)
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
    use crate::{backend::compile_document, module_path::tests::Directory, typelib_index};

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
        let mut libraries: Vec<Arc<Interface>> = Vec::new();
        let mut queue: Vec<String> = {
            let mut probe = interface::check();
            probe.unit(&unit).unwrap();
            (probe.missing().into_iter()).map(str::to_owned).collect()
        };
        let mut seen: HashSet<String> = queue.iter().cloned().collect();
        while let Some(module) = queue.pop() {
            let Some(library) = site.bundled.get(&module) else {
                continue;
            };
            for next in library.depends() {
                if seen.insert(next.clone()) {
                    queue.push(next.clone());
                }
            }
            libraries.push(library);
        }
        let mut check = interface::check();
        check.typelibs(true);
        let id = check.unit(&unit).unwrap();
        for library in &libraries {
            check.typelib(library.typelib()).unwrap();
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
        let depends = b.depends();
        assert!(depends.contains(&"c".to_owned()), "{depends:?}");
        for name in ["a.b", "c", "s"] {
            let export = site.get(name).unwrap();
            assert_eq!(export.module(), name);
        }
        // Each keeps the unit checked of its source
        let export = site.get("c").unwrap();
        let unit = export.source().unwrap().get().unwrap();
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
        assert_eq!(export.module(), "host");
        assert!(export.depends().contains(&"std".to_owned()));
        // Lookups read the source beside it
        assert_eq!(export.source().unwrap().text(), Some("pub def\n"));
        // And it is found by where the export says it is
        let uri = export.uri().unwrap();
        assert_eq!(uri.as_str(), "dolang-source:/pkg/host.dolz/lib/host.dol");
        assert_eq!(site.source(uri).unwrap().text(), Some("pub def\n"));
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
        // A link file's paths are absolute
        dir.write("lib/a.dol", "");
        dir.write(
            "pkg/relative.json",
            r#"{"format": 1, "module_path": ["lib"], "stub_path": ["stub"], "exports": ["a"]}"#,
        );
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

    /// Writes the link file `pkg/<name>.json` for a program in `root`
    /// exporting `exports`.
    fn write_link(dir: &Directory, name: &str, root: &Path, exports: &[&str]) {
        let manifest = serde_json::json!({
            "format": 1,
            "main": root.join("main.dol"),
            "module_path": [root.join("lib")],
            "stub_path": [root.join("stub")],
            "exports": exports,
        });
        dir.write(&format!("pkg/{name}.json"), &manifest.to_string());
    }

    #[test]
    fn link_files_follow_their_sources() {
        if !bundled() {
            return;
        }
        let dir = Directory::new();
        let root = dir.0.join("host");
        dir.write("host/main.dol", "");
        dir.write(
            "host/lib/host.dol",
            "import util\npub def f x@Int\n  util.g $x\n",
        );
        dir.write("host/lib/util.dol", "pub def g x@Int\n  x\n");
        dir.write("host/stub/api.dol", "pub def h() -> Int\n  ...\n");
        write_link(&dir, "host", &root, &["host", "util", "api"]);
        let site = site(&dir);
        assert!(site.refresh());
        for name in ["host", "util", "api"] {
            assert_eq!(site.get(name).unwrap().module(), name);
        }
        // An export is found where it is on disk
        let first = site.get("host").unwrap();
        let uri = first.uri().unwrap();
        assert_eq!(
            *uri,
            Uri::from_file_path(root.join("lib/host.dol")).unwrap()
        );
        assert!(!site.refresh());

        // An edit to an export's source reads the link file again
        dir.write("host/lib/host.dol", "pub def f x@Str\n  x # changed\n");
        assert!(site.refresh());
        let second = site.get("host").unwrap();
        assert!(!Arc::ptr_eq(&first, &second));
        assert!(!second.depends().contains(&"util".to_owned()));

        // As does a source appearing where one was looked for
        dir.write("host/lib/later.dol", "pub let X = 1\n");
        write_link(&dir, "host", &root, &["host", "later", "missing"]);
        assert!(site.refresh());
        assert!(site.get("later").is_some());
        assert!(site.get("missing").is_none());
        dir.write("host/stub/missing.dol", "pub let Y @ Int = ...\n");
        assert!(site.refresh());
        assert!(site.get("missing").is_some());

        fs::remove_file(dir.0.join("pkg/host.json")).unwrap();
        assert!(site.refresh());
        assert!(site.get("host").is_none());
    }

    #[test]
    fn exports_are_found_in_each_listed_directory() {
        if !bundled() {
            return;
        }
        let dir = Directory::new();
        write_bundle(
            &dir.0.join("pkg/bundled.dolz"),
            r#"{"format": 1, "module_path": ["mods", "more"], "stub_path": [], "exports": ["b"]}"#,
            &[("main.dol", b""), ("more/b.dol", b"pub let B = 1\n")],
        );
        // A link file may list no module directories
        let root = dir.0.join("host");
        dir.write("host/main.dol", "");
        dir.write("host/stub/api.dol", "pub def h() -> Int\n  ...\n");
        let manifest = serde_json::json!({
            "format": 1,
            "main": root.join("main.dol"),
            "module_path": [],
            "stub_path": [root.join("stub")],
            "exports": ["api", "missing"],
        });
        dir.write("pkg/host.json", &manifest.to_string());
        let site = site(&dir);
        assert!(site.refresh());
        for name in ["b", "api"] {
            assert_eq!(site.get(name).unwrap().module(), name);
        }
        assert!(site.get("missing").is_none());
    }
}
