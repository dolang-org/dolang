//! Bundled modules, looked up by name: each one's typelib, which checks read
//! without loading source or extensions, and its source, which lookups read.

/// A bundled module's typelib.
pub(crate) fn lookup(name: &str) -> Option<&'static [u8]> {
    lookup_in(ENTRIES, name).map(|(typelib, _)| typelib)
}

/// Each bundled module's name and source.
pub(crate) fn sources() -> impl Iterator<Item = (&'static str, &'static str)> {
    ENTRIES.iter().map(|&(name, _, source)| (name, source))
}

fn lookup_in<'a>(entries: &[(&str, &'a [u8], &'a str)], name: &str) -> Option<(&'a [u8], &'a str)> {
    entries
        .binary_search_by_key(&name, |(module, ..)| *module)
        .ok()
        .map(|index| (entries[index].1, entries[index].2))
}

include!(concat!(env!("OUT_DIR"), "/typelib_index_data.rs"));

// The build script's module, for testing what it generates
#[cfg(test)]
#[allow(dead_code)]
#[path = "../typelib_build.rs"]
mod typelib_build;

#[cfg(test)]
mod tests {
    use super::*;
    use dolang_compile::{Config, Mode, typeck};
    use std::{fs, path::PathBuf};

    struct Directory(PathBuf);

    impl Directory {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "dolang-lsp-typelibs-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn write(&self, name: &str, module: &str) {
            let mut config = Config::new();
            config.mode(Mode::Module {
                name: module.into(),
            });
            config.typecheck(true);
            let path = PathBuf::from("fixture.dol");
            let unit = config.unit(&path, "pub let value = 1\n");
            let mut builder = typeck::Check::new();
            builder.typelibs(true);
            let id = builder.unit(&unit).unwrap();
            let mut typelib = Vec::new();
            builder.run().typelib(id, &mut typelib).unwrap();
            fs::write(self.0.join(format!("{name}.dolt")), typelib).unwrap();
            fs::write(self.0.join(format!("{name}.dol")), unit.source()).unwrap();
        }
    }

    impl Drop for Directory {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn lookup_handles_dotted_and_unknown_modules() {
        let entries = [("a", &b"first"[..], "one"), ("a.b", &b"nested"[..], "two")];
        assert_eq!(lookup_in(&entries, "a.b"), Some((&b"nested"[..], "two")));
        assert_eq!(lookup_in(&entries, "missing"), None);
        assert_eq!(lookup_in(&[], "a"), None);
    }

    #[test]
    fn generation_sorts_tracks_current_files_and_uses_absolute_paths() {
        let dir = Directory::new();
        dir.write("z", "z");
        dir.write("a.b", "a.b");
        fs::write(dir.0.join("ignored.json"), "{}").unwrap();
        let table = typelib_build::render(Some(&dir.0));
        assert!(table.find("\"a.b\"").unwrap() < table.find("\"z\"").unwrap());
        assert!(table.contains(&format!(
            "{:?}",
            dir.0.canonicalize().unwrap().join("a.b.dolt")
        )));
        assert!(table.contains(&format!(
            "{:?}",
            dir.0.canonicalize().unwrap().join("a.b.dol")
        )));
        assert!(!table.contains("ignored"));
        fs::remove_file(dir.0.join("z.dolt")).unwrap();
        dir.write("new", "new");
        let table = typelib_build::render(Some(&dir.0));
        assert!(!table.contains("\"z\""));
        assert!(table.contains("\"new\""));
        assert_eq!(
            typelib_build::render(None),
            "pub(crate) static ENTRIES: &[(&str, &[u8], &str)] = &[\n];\n"
        );
    }

    #[test]
    #[should_panic(expected = "failed to decode")]
    fn rejects_malformed_blob() {
        let dir = Directory::new();
        fs::write(dir.0.join("bad.dolt"), b"invalid").unwrap();
        typelib_build::render(Some(&dir.0));
    }

    #[test]
    #[should_panic(expected = "module mismatch")]
    fn rejects_mismatched_module() {
        let dir = Directory::new();
        dir.write("a", "b");
        typelib_build::render(Some(&dir.0));
    }

    #[test]
    #[should_panic(expected = "failed to read DOLANG_LSP_TYPELIB_DIR")]
    fn rejects_missing_directory() {
        let dir = Directory::new();
        typelib_build::render(Some(&dir.0.join("missing")));
    }

    #[test]
    fn embedded_bundle_decodes_and_checks_together() {
        // Ordinary builds have an empty index; populated builds exercise the real bundle.
        if ENTRIES.is_empty() {
            return;
        }
        for name in ["std", "strand", "json", "proc", "args"] {
            assert!(lookup(name).is_some(), "missing {name}");
        }
        let typelibs: Vec<_> = ENTRIES
            .iter()
            .map(|(name, bytes, _)| {
                let typelib = typeck::Typelib::read(bytes).unwrap();
                assert_eq!(*name, typelib.module());
                typelib
            })
            .collect();
        let mut builder = typeck::Check::new();
        builder
            .pipes(("proc", "PipeSender"), ("proc", "PipeReceiver"))
            .scripts(("shell", "Input"), ("shell", "Output"));
        for typelib in &typelibs {
            builder.typelib(typelib).unwrap();
        }
        let check = builder.run();
        let errors: Vec<_> = check
            .diagnostics()
            .filter(|diag| diag.severity() == dolang_compile::diag::Severity::Error)
            .map(|diag| diag.message().to_string())
            .collect();
        assert!(errors.is_empty(), "{errors:#?}");
    }
}
