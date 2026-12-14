//! What a check reads of a module it doesn't check from source, whatever the
//! module comes from: a workspace member's typelib, a bundled module, or an
//! installed program's export.
//!
//! An interface is a decoded typelib, which every check against it borrows,
//! and the modules a check of it needs.  It may carry a source matching the
//! typelib, parsed into a unit the first time a lookup asks for one of its
//! declarations.  A check never reads that unit.

use std::{
    borrow::Cow,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

use dolang_compile::{Unit, UnitId, typeck};
use tower_lsp_server::ls_types::Uri;

use crate::{backend::compile_document, settings::Import};

/// The types `strand`'s pipe placeholders stand for: the shell's pipelines
/// connect stages with `proc`'s pipes
const PIPES: [(&str, &str); 2] = [("proc", "PipeSender"), ("proc", "PipeReceiver")];

/// The types `strand`'s script channel placeholders stand for: the shell runs
/// scripts with any input and output its protocols describe
const SCRIPTS: [(&str, &str); 2] = [("shell", "Input"), ("shell", "Output")];

/// A check nominating the types the server's checks do.
pub(crate) fn check<'u>() -> typeck::Check<'u> {
    let mut check = typeck::Check::new();
    check
        .pipes(PIPES[0], PIPES[1])
        .scripts(SCRIPTS[0], SCRIPTS[1]);
    check
}

/// The modules a check of `unit` needs, as [`typeck::Check::depends`] lists
/// them.
pub(crate) fn depends(check: &typeck::Check<'_>, unit: UnitId) -> Vec<String> {
    (check.depends(unit).into_iter())
        .map(str::to_owned)
        .collect()
}

/// A source, and its unit once parsed.
pub(crate) struct Parsed {
    /// The path it is compiled as
    path: PathBuf,
    /// The module it is, or `None` for a script
    module: Option<String>,
    /// `None` for one made of its unit, which holds its text
    text: Option<Cow<'static, str>>,
    unit: OnceLock<Arc<Unit<'static>>>,
}

impl Parsed {
    /// A source to parse when its unit is first needed.
    pub(crate) fn new(
        path: PathBuf,
        module: Option<String>,
        text: impl Into<Cow<'static, str>>,
    ) -> Self {
        Self {
            path,
            module,
            text: Some(text.into()),
            unit: OnceLock::new(),
        }
    }

    /// A source already parsed into `unit`.
    pub(crate) fn compiled(path: PathBuf, module: Option<String>, unit: Unit<'static>) -> Self {
        Self {
            path,
            module,
            text: None,
            unit: OnceLock::from(Arc::new(unit)),
        }
    }

    /// Takes `unit`, parsed from the same text, as its own.
    pub(crate) fn seed(&self, unit: Arc<Unit<'static>>) {
        let _ = self.unit.set(unit);
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn module(&self) -> Option<&str> {
        self.module.as_deref()
    }

    /// The text it is to be parsed from, unless it was made of its unit.
    pub(crate) fn text(&self) -> Option<&str> {
        self.text.as_deref()
    }

    /// Its unit, if it is parsed.
    pub(crate) fn get(&self) -> Option<&Arc<Unit<'static>>> {
        self.unit.get()
    }

    /// Its unit, parsed with `prelude` the first time it is needed.
    pub(crate) fn unit(&self, prelude: impl FnOnce() -> Arc<[Import]>) -> &Arc<Unit<'static>> {
        self.unit.get_or_init(|| {
            let text = (self.text.as_deref()).expect("a source has its text or its unit");
            let module = self.module.as_deref();
            let unit = compile_document(&self.path, text.to_owned(), &prelude(), module);
            Arc::new(unit)
        })
    }
}

/// A module as a check reads it without its source.
pub(crate) struct Interface {
    typelib: Arc<typeck::Typelib<'static>>,
    /// The modules a check of it needs
    depends: Arc<[String]>,
    /// A source the typelib was written of, which locates its declarations
    source: Option<Arc<Parsed>>,
    /// The document the source is: a file, or for a bundled module or an
    /// installed export, one the server gives the text of
    uri: Option<Uri>,
}

impl Interface {
    /// The interface of the module `name`, if this checker reads `bytes` as
    /// its typelib.
    pub(crate) fn read(bytes: &[u8], name: &str) -> Result<Self, String> {
        let typelib = typeck::Typelib::read_owned(bytes).map_err(|err| err.to_string())?;
        Self::probe(typelib, name)
    }

    /// The interface of the module `name`, read as `typelib`, with what a
    /// trial check finds it to need.
    pub(crate) fn probe(typelib: typeck::Typelib<'static>, name: &str) -> Result<Self, String> {
        if typelib.module() != name {
            return Err(format!("it is of the module {}", typelib.module()));
        }
        let depends = {
            let mut check = check();
            let id = check.typelib(&typelib).map_err(|err| err.to_string())?;
            depends(&check, id)
        };
        Ok(Self::written(typelib, depends))
    }

    /// The interface a check wrote as `typelib`, of a unit needing `depends`.
    pub(crate) fn written(typelib: typeck::Typelib<'static>, depends: Vec<String>) -> Self {
        Self {
            typelib: Arc::new(typelib),
            depends: depends.into(),
            source: None,
            uri: None,
        }
    }

    /// The interface, with the source its typelib was written of: the
    /// document `uri`, if it is one.
    pub(crate) fn with_source(self, source: Arc<Parsed>, uri: Option<Uri>) -> Self {
        Self {
            source: Some(source),
            uri,
            ..self
        }
    }

    /// The interface with no source, for when its module's source no longer
    /// matches the typelib.
    pub(crate) fn without_source(&self) -> Self {
        Self {
            typelib: self.typelib.clone(),
            depends: self.depends.clone(),
            source: None,
            uri: None,
        }
    }

    pub(crate) fn typelib(&self) -> &typeck::Typelib<'static> {
        &self.typelib
    }

    /// The module it is of.
    pub(crate) fn module(&self) -> &str {
        self.typelib.module()
    }

    /// The modules a check of it needs.
    pub(crate) fn depends(&self) -> &[String] {
        &self.depends
    }

    /// The source its typelib was written of, if it has one.
    pub(crate) fn source(&self) -> Option<&Arc<Parsed>> {
        self.source.as_ref()
    }

    /// The document its source is, if a client can open it.
    pub(crate) fn uri(&self) -> Option<&Uri> {
        self.uri.as_ref()
    }
}
