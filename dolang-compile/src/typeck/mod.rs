//! Static checking of a set of compilation units.
//!
//! A [`Check`] collects the units checked together: units compiled with
//! [`Config::typecheck`](crate::Config::typecheck), and [`Typelib`]s standing for
//! modules without their source. A [`UnitId`] means something only within its
//! check. A module name may be added once. Paths don't identify units.
//!
//! A driver adds the units it starts from, then asks [`Check::missing`] what
//! they import that no unit provides, adds what it can find, from source or a
//! typelib, and repeats until every missing module is one it already looked
//! for. The check reports imports of what's still missing as not found.
//! [`Check::depends`] lists what one unit needs: its imports, the prelude
//! modules it uses, `std`, and for `strand`, the modules of the nominated pipe
//! and script channel types.
//!
//! The embedding states what the environment provides by nominating classes
//! for `strand`'s placeholders: [`Check::pipes`] for pipe ends and
//! [`Check::scripts`] for a script's input and output. A module's top level has
//! `Value` channels. A script's and a REPL turn's have the script placeholders,
//! which are dynamic when nothing is nominated or `strand` isn't checked.
//!
//! [`Check::run`] returns a [`Checked`], which borrows none of its units. It
//! holds the checker's diagnostics with locations already resolved to lines
//! and columns, each naming its unit. A unit's own compile diagnostics stay
//! with the unit. On request it also holds an [`Analysis`] of what was
//! concluded at each span, and each module's typelib.
//!
//! The design is in `ARCHITECTURE.md` in this directory.

mod analysis;
pub(crate) mod cfg;
#[cfg(test)]
mod diagnostics;
pub(crate) mod elab;
mod flow;
mod lower;
pub(crate) mod report;
pub(crate) mod settings;
pub(crate) mod solver;
#[cfg(feature = "debug")]
mod trace;
pub(crate) mod r#type;
pub(crate) mod typelib;
mod undecided;

use std::{
    borrow::Cow,
    io::Write,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::Arc,
};

use dolang_util::sort::SortDyn;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::{
    Error, ErrorInfo, Mode, Unit, UnitId,
    diag::{self, Diag},
};

pub use analysis::{Analysis, Declaration, Judged, Node};
pub use flow::Role;
pub use r#type::Style;

/// A module's typelib, as [`Checked::typelib`] wrote it, decoded and found to be one this
/// checker reads. It borrows its text from the bytes it was read from, or owns it
/// (see [`Typelib::read_owned`]).
///
/// A unit checked against a typelib (see [`Check::typelib`]) sees the same
/// declarations as if the module were checked from source, but the module's bodies
/// are not checked. A typelib is read only by the version of the checker that wrote
/// it.
pub struct Typelib<'a> {
    library: typelib::Library<'a>,
}

impl<'a> Typelib<'a> {
    /// Read a typelib, which borrows its text from `bytes`.
    ///
    /// # Errors
    ///
    /// | Kind | Condition |
    /// | ---- | --------- |
    /// | [`ErrorKind::Typelib`](crate::ErrorKind::Typelib) | The bytes are not a typelib this version of the checker reads |
    pub fn read(bytes: &'a [u8]) -> Result<Self, Error> {
        typelib::read(bytes)
            .map(|library| Self { library })
            .map_err(|invalid| Error(ErrorInfo::Typelib(invalid)))
    }

    /// The module's name.
    pub fn module(&self) -> &str {
        self.library.module()
    }

    /// The path of the module's source when the typelib was written, which locates
    /// its diagnostics.
    pub fn path(&self) -> &Path {
        self.library.path()
    }
}

impl Typelib<'static> {
    /// Read a typelib that owns what it holds, to keep without its bytes.
    ///
    /// # Errors
    ///
    /// | Kind | Condition |
    /// | ---- | --------- |
    /// | [`ErrorKind::Typelib`](crate::ErrorKind::Typelib) | The bytes are not a typelib this version of the checker reads |
    pub fn read_owned(bytes: &[u8]) -> Result<Self, Error> {
        typelib::read_owned(bytes)
            .map(|library| Self { library })
            .map_err(|invalid| Error(ErrorInfo::Typelib(invalid)))
    }
}

/// The units to check together, and what they need.
///
/// Each unit is identified by the [`UnitId`] returned when it is added; IDs
/// are meaningful only for this check and the [`Checked`] it produces.
///
/// A check knows which modules its units need: [`Check::missing`] names those
/// it doesn't have. A driver adds the units it starts from, then adds a unit
/// for each missing module it can find, until every module still missing is one
/// it has already looked for, and then runs the check, which reports any module
/// still missing as not found.
pub struct Check<'u> {
    /// Each unit's shard, collected when it was added, and what elaboration
    /// concluded of it already, by [`UnitId`]
    units: Vec<(elab::Shard<'u>, elab::UnitFacts<'u>)>,
    modules: FxHashSet<&'u str>,
    /// The types `strand`'s nominated placeholders stand for (see [`Check::pipes`]
    /// and [`Check::scripts`])
    nominations: elab::Nominations<&'u str>,
    /// The threads to check units on, if not rayon's global pool
    threads: Option<NonZeroUsize>,
    /// Whether to give the check an [`Analysis`]
    analysis: bool,
    /// Whether the check keeps what it writes its modules' typelibs from
    typelibs: bool,
}

impl Default for Check<'_> {
    fn default() -> Self {
        Self::new()
    }
}

impl<'u> Check<'u> {
    pub fn new() -> Self {
        Self {
            units: Vec::new(),
            modules: FxHashSet::default(),
            nominations: [
                Some(("strand", "Sender")),
                Some(("strand", "Receiver")),
                None,
                None,
            ],
            threads: None,
            analysis: false,
            typelibs: false,
        }
    }

    /// Check units on a pool of `threads` threads of their own. Defaults to rayon's
    /// global pool, which `RAYON_NUM_THREADS` sizes, else the available
    /// parallelism. The results don't depend on it.
    pub fn threads(&mut self, threads: NonZeroUsize) -> &mut Self {
        self.threads = Some(threads);
        self
    }

    /// Give the check an [`Analysis`] of its units checked from source, which
    /// [`Checked::analysis`] borrows and [`Checked::into_analysis`] takes. Defaults to
    /// off, which costs nothing.
    pub fn analysis(&mut self, enabled: bool) -> &mut Self {
        self.analysis = enabled;
        self
    }

    /// Have the check keep the typelib of each module it checks from source, which
    /// [`Checked::typelib`] writes. Defaults to off, which costs nothing.
    pub fn typelibs(&mut self, enabled: bool) -> &mut Self {
        self.typelibs = enabled;
        self
    }

    /// Nominate the types `strand.PipeSender` and `strand.PipeReceiver` stand for,
    /// each by module and item: the pipes the embedding gives `strand.stream` and
    /// `strand.pipeline` stages.
    ///
    /// Each placeholder becomes an alias of its nominee applied to the
    /// placeholder's type arguments. A nominee whose module is not checked leaves
    /// the placeholder dynamic. Defaults to `strand.Sender` and `strand.Receiver`.
    ///
    /// A typelib whose module is or imports `strand` records the nominations of the
    /// check that wrote it, which only a check nominating the same types loads.
    ///
    /// # Panics
    ///
    /// Panics if a typelib was already added; nominate the pipes first.
    pub fn pipes(&mut self, sender: (&'u str, &'u str), receiver: (&'u str, &'u str)) -> &mut Self {
        self.nominate(0, [sender, receiver])
    }

    /// Nominate the types `strand.ScriptIn` and `strand.ScriptOut` stand for,
    /// each by module and item: the input and output the embedding runs scripts
    /// with, which a script's or REPL turn's top level reads and writes.
    ///
    /// Each placeholder becomes an alias of its nominee. A nominee whose module is
    /// not checked leaves the placeholder dynamic, as does nominating nothing,
    /// the default. A module's top level has neither input nor output, whatever
    /// is nominated.
    ///
    /// A typelib whose module is or imports `strand` records the nominations of the
    /// check that wrote it, which only a check nominating the same types loads.
    ///
    /// # Panics
    ///
    /// Panics if a typelib was already added; nominate the script channels first.
    pub fn scripts(&mut self, input: (&'u str, &'u str), output: (&'u str, &'u str)) -> &mut Self {
        self.nominate(2, [input, output])
    }

    fn nominate(&mut self, start: usize, nominees: [(&'u str, &'u str); 2]) -> &mut Self {
        assert!(
            !(self.units.iter()).any(|(shard, _)| shard.info.source.is_none()),
            "nominations are made before typelibs are added"
        );
        for (slot, nominee) in self.nominations[start..].iter_mut().zip(nominees) {
            *slot = Some(nominee);
        }
        self
    }

    /// Add a unit to check.
    ///
    /// The unit must have been compiled with [`Config::typecheck`](crate::Config::typecheck).
    ///
    /// # Errors
    ///
    /// | Kind | Condition |
    /// | ---- | --------- |
    /// | [`ErrorKind::Fail`](crate::ErrorKind::Fail) | The unit failed to compile |
    /// | [`ErrorKind::Unresolved`](crate::ErrorKind::Unresolved) | The unit was compiled without resolving types |
    /// | [`ErrorKind::DuplicateModule`](crate::ErrorKind::DuplicateModule) | A module of the same name was already added |
    pub fn unit(&mut self, unit: &'u Unit<'_>) -> Result<UnitId, Error> {
        if unit.failed {
            return Err(Error(ErrorInfo::Fail));
        }
        if !unit.resolved {
            return Err(Error(ErrorInfo::Unresolved));
        }
        if let Mode::Module { name } = &unit.mode {
            self.module(name)?;
        }
        let facts = elab::UnitFacts::Own(Box::default());
        self.units.push((elab::collect(unit), facts));
        Ok(UnitId::from_index(self.units.len() - 1))
    }

    /// Add a module to check by its typelib, which the check borrows and doesn't
    /// copy. The same typelib may be added to any number of checks.
    ///
    /// Its declarations are taken as the typelib records them, as elaborated with
    /// its source: their types' well-formedness and its classes' conformance to
    /// their supertypes are not checked again, and its decorators are never
    /// evaluated. A type it names of another module that the check finds changed
    /// since the typelib was written is unknown, and reported.
    ///
    /// Diagnostics may locate spans of the module, by line and column; it has no
    /// source to show.
    ///
    /// # Errors
    ///
    /// | Kind | Condition |
    /// | ---- | --------- |
    /// | [`ErrorKind::DuplicateModule`](crate::ErrorKind::DuplicateModule) | A module of the same name was already added |
    /// | [`ErrorKind::Pipes`](crate::ErrorKind::Pipes) | The typelib was written by a check that nominated other types (see [`Check::pipes`] and [`Check::scripts`]) |
    pub fn typelib(&mut self, typelib: &'u Typelib<'_>) -> Result<UnitId, Error> {
        let library = &typelib.library;
        if let Some(nominations) = library.nominations {
            let text = |id: elab::surface::StrId| &*library.strings[id.index()];
            let nominations = nominations.map(|nominee| nominee.map(|(m, i)| (text(m), text(i))));
            if nominations != self.nominations {
                return Err(Error(ErrorInfo::Pipes(typelib.module().to_owned())));
            }
        }
        self.module(typelib.module())?;
        (self.units).push((library.shard(), elab::UnitFacts::Lent(library)));
        Ok(UnitId::from_index(self.units.len() - 1))
    }

    fn module(&mut self, name: &'u str) -> Result<(), Error> {
        match self.modules.insert(name) {
            true => Ok(()),
            false => Err(Error(ErrorInfo::DuplicateModule(name.to_owned()))),
        }
    }

    /// The modules a unit needs, sorted and listed once each: those it imports,
    /// by statement or through the prelude bindings it uses, and `std`, which
    /// holds the types the checker designates, such as those of literals. A
    /// script or REPL turn needs `strand`, whose placeholders type its top-level
    /// input and output. For `strand`, they include the modules of the nominated
    /// types (see [`Check::pipes`] and [`Check::scripts`]). A unit doesn't need
    /// its own module.
    pub fn depends(&self, unit: UnitId) -> Vec<&str> {
        let (shard, _) = &self.units[unit.index()];
        let own = shard.info.module;
        let nominees = (own == Some("strand"))
            .then_some(self.nominations)
            .into_iter()
            .flatten()
            .flatten()
            .map(|(module, _)| module);
        let channels = own.is_none().then_some("strand");
        let mut modules: Vec<&str> = (shard.modules.iter())
            .map(|module| &*shard.strings[module.name.index()])
            .chain(["std"])
            .chain(channels)
            .chain(nominees)
            .filter(|&module| Some(module) != own)
            .collect();
        modules.sort_unstable_dyn();
        modules.dedup();
        modules
    }

    /// The modules the check's units need (see [`Check::depends`]) that none of
    /// them is, sorted and listed once each.
    pub fn missing(&self) -> Vec<&str> {
        let mut missing: Vec<&str> = (0..self.units.len())
            .flat_map(|index| self.depends(UnitId::from_index(index)))
            .filter(|module| !self.modules.contains(module))
            .collect();
        missing.sort_unstable_dyn();
        missing.dedup();
        missing
    }

    /// Check the units.
    ///
    /// Units are checked in a fixed order, modules by name and then scripts by path,
    /// whatever order they were added in.
    pub fn run(self) -> Checked {
        self.elaborate().0
    }

    /// Check the units, keeping the tables elaboration built
    #[cfg(test)]
    pub(crate) fn run_tables(self) -> (Checked, elab::Tables<'u>) {
        self.elaborate()
    }

    fn elaborate(self) -> (Checked, elab::Tables<'u>) {
        let mut db = r#type::Database::new();
        for index in 0..self.units.len() {
            assert_eq!(
                db.allocate_unit().index(),
                index,
                "units are allocated in order"
            );
        }
        let units = self.units;
        let mut order: Vec<UnitId> = (0..units.len()).map(UnitId::from_index).collect();
        order.sort_by_key_dyn(&mut |id| {
            let info = &units[id.index()].0.info;
            match info.module {
                Some(name) => (0, name, None),
                None => (1, "", Some(info.path)),
            }
        });
        let (mut tables, mut diags) = elab::link(&mut db, units, &order, self.nominations);
        elab::aliases(&mut tables, &mut diags);
        elab::kinds(&mut tables, &mut diags);
        elab::signatures(&mut tables, &mut diags);
        elab::captures(&mut tables);
        elab::variances(&mut tables);
        elab::install(&mut db, &mut tables, &mut diags);
        elab::populate(&mut db, &mut tables, &mut diags);
        elab::exhaustive(&mut db, &tables, &mut diags);
        db.seal();
        elab::specialize(&mut db, &tables, &mut diags);
        let mut recursion = Vec::new();
        let recursion_unresolved = elab::recursion(&mut db, &tables, &mut recursion);
        elab::families(&mut db, &tables, &mut recursion);
        elab::overloads(&db, &tables, &mut recursion);
        // Every later pass runs in a fork per unit, so no unit's results depend on
        // what another interned
        let shared = db.share();
        let (mut outputs, settled) = check_units(&shared, &tables, self.threads, self.analysis);
        // Written once settled, with what public declarations settled to
        let typelibs = self
            .typelibs
            .then(|| typelibs(&tables, &settled, self.nominations));
        // Gather each kind of output across units, in the order the passes ran
        let mut unresolved = Vec::new();
        for output in &mut outputs {
            diags.append(&mut output.wellformed.0);
            unresolved.append(&mut output.wellformed.1);
        }
        diags.append(&mut recursion);
        unresolved.extend(recursion_unresolved);
        for output in &mut outputs {
            diags.append(&mut output.overrides.0);
            unresolved.append(&mut output.overrides.1);
        }
        let mut subjects = Vec::new();
        #[cfg(not(test))]
        let analysis = if !self.analysis {
            gather_diagnostics(outputs, &mut diags, &mut unresolved, &mut subjects);
            None
        } else {
            let (_, _, _, _, analysis) = collect_full(
                &shared,
                &tables,
                outputs,
                true,
                &mut diags,
                &mut unresolved,
                &mut subjects,
            );
            analysis
        };
        #[cfg(test)]
        let (types, cfgs, layers, flows, analysis) = collect_full(
            &shared,
            &tables,
            outputs,
            self.analysis,
            &mut diags,
            &mut unresolved,
            &mut subjects,
        );
        #[cfg(feature = "debug")]
        if let Some(analysis) = &analysis {
            trace::elab(analysis, &tables);
        }
        undecided::report(&tables, &unresolved, &subjects, &mut diags);
        report::merge_alternatives(&mut diags);
        let check = Checked {
            #[cfg(test)]
            cfgs,
            #[cfg(test)]
            layers,
            #[cfg(test)]
            flows,
            diagnostics: diags
                .iter()
                .map(|(unit, diag)| diag.resolve(*unit))
                .collect(),
            units: tables
                .shards
                .iter()
                .map(|shard| Located {
                    name: shard.info.module.map(str::to_owned),
                    path: shard.info.path.to_owned(),
                })
                .collect(),
            site_kinds: tables.site_kinds().collect(),
            shared,
            #[cfg(test)]
            types,
            analysis,
            typelibs,
        };
        (check, tables)
    }
}

/// Collect only problems, undecided checks, and subjects when neither an
/// analysis nor test inspection is requested
#[cfg(not(test))]
fn gather_diagnostics(
    outputs: Vec<UnitOutput>,
    diags: &mut Vec<elab::UnitDiag>,
    unresolved: &mut Vec<elab::Unresolved>,
    subjects: &mut Vec<(r#type::UnitSpan, flow::Subject)>,
) {
    for (index, output) in outputs.into_iter().enumerate() {
        let unit = UnitId::from_index(index);
        if output.cfg.is_none() {
            continue;
        }
        let mut problems = Vec::new();
        let mut undecided = Vec::new();
        for (_, mut run) in output.runs {
            problems.append(&mut run.problems);
            undecided.append(&mut run.unresolved);
            subjects.extend(
                run.subjects
                    .into_iter()
                    .map(|(span, subject)| (r#type::UnitSpan { unit, span }, subject)),
            );
        }
        flow::sort(&mut problems, &mut undecided);
        for problem in problems {
            diags.push((unit, report::Diag::new(problem)));
        }
        unresolved.extend(
            undecided
                .into_iter()
                .map(|(span, residual)| elab::Unresolved {
                    span: r#type::UnitSpan { unit, span },
                    residual,
                }),
        );
    }
}

/// Copy every flow run's facts into a database of the check's own, build
/// declaration labels, merge facts, and construct `Analysis` if requested
#[expect(clippy::type_complexity, reason = "internal check collection tuple")]
fn collect_full(
    shared: &Arc<r#type::Shared>,
    tables: &elab::Tables<'_>,
    outputs: Vec<UnitOutput>,
    want_analysis: bool,
    diags: &mut Vec<elab::UnitDiag>,
    unresolved: &mut Vec<elab::Unresolved>,
    subjects: &mut Vec<(r#type::UnitSpan, flow::Subject)>,
) -> (
    Arc<analysis::Types>,
    Vec<Option<cfg::Ir>>,
    Vec<Option<Arc<r#type::Shared>>>,
    Vec<Option<flow::Results>>,
    Option<Analysis>,
) {
    // Each run's logged facts are copied into a database of the check's own,
    // which copies what the check's base holds once
    let mut results = r#type::Database::new();
    let mut copies = r#type::Copies::default();
    let mut cfgs = Vec::with_capacity(outputs.len());
    let mut layers = Vec::with_capacity(outputs.len());
    let mut gathered = Vec::with_capacity(outputs.len());
    for (index, output) in outputs.into_iter().enumerate() {
        let unit = UnitId::from_index(index);
        let flow = output.cfg.is_some().then(|| {
            let (facts, problems, undecided, turned) =
                gather(output.runs, &mut results, &mut copies);
            subjects.extend(
                turned
                    .into_iter()
                    .map(|(span, subject)| (r#type::UnitSpan { unit, span }, subject)),
            );
            for problem in &problems {
                diags.push((unit, report::Diag::new(problem.clone())));
            }
            unresolved.extend(undecided.iter().map(|&(span, residual)| elab::Unresolved {
                span: r#type::UnitSpan { unit, span },
                residual,
            }));
            (facts, problems, undecided)
        });
        cfgs.push(output.cfg);
        layers.push(output.layer);
        gathered.push(flow);
    }
    // What elaboration concluded about each unit with source, copied in too
    let elaborated: Vec<_> = {
        let from = r#type::Database::fork(shared);
        let mut copier = results.copier(&from, &mut copies);
        (0..tables.shards.len())
            .map(|index| {
                let unit = UnitId::from_index(index);
                match want_analysis && tables.info(unit).source.is_some() {
                    true => tables.entries(&from, &mut copier, unit),
                    false => Vec::new(),
                }
            })
            .collect()
    };
    results.seal();
    // Named now, so the results render without the units
    let labels = results
        .declarations()
        .map(|(copy, _)| {
            let original = copies
                .origin(copy)
                .expect("every declaration in the results is a copy");
            let name = r#type::Names::declaration(tables, original).into_owned();
            (
                name.into_boxed_str(),
                r#type::Names::collection(tables, original),
            )
        })
        .collect();
    let flows: Vec<_> = gathered
        .into_iter()
        .map(|flow| {
            flow.map(|(facts, problems, unresolved)| flow::Results {
                facts: merge(&results, facts),
                problems,
                unresolved,
                subjects: Vec::new(),
            })
        })
        .collect();
    let types = Arc::new(analysis::Types {
        db: results.share(),
        labels,
    });
    let analysis = want_analysis.then(|| {
        let db = r#type::Database::fork(&types.db);
        let units = flows
            .iter()
            .zip(&cfgs)
            .zip(&layers)
            .zip(elaborated)
            .enumerate()
            .map(|(index, (((flow, cfg), layer), elaborated))| {
                let unit = UnitId::from_index(index);
                let (flow, cfg, layer) = (flow.as_ref()?, cfg.as_ref()?, layer.as_ref()?);
                Some(tree(tables, &db, unit, flow, cfg, layer, elaborated))
            })
            .collect();
        // Placed now, so a member use's class is found without the units
        let places = db
            .declarations()
            .map(|(copy, _)| {
                let original = copies
                    .origin(copy)
                    .expect("every declaration in the results is a copy");
                let (module, name) = tables.place(original)?;
                Some((module.map(String::into_boxed_str), name.into_boxed_str()))
            })
            .collect();
        Analysis::new(Arc::clone(&types), units, places)
    });
    (types, cfgs, layers, flows, analysis)
}

/// Why a unit's typelib can't be written
enum Unwritten {
    /// The unit was checked from its typelib
    NoSource,
    NotModule,
    /// The module imports this module, which wasn't checked with it
    MissingImport(String),
    /// The module's facts depend on the pipes, and this module of a nominated
    /// pipe type wasn't checked with it
    MissingNominee(String),
    /// The module's interface names a private declaration
    NotExportable,
}

/// Each unit's typelib, or why it has none: the declarations of each module
/// checked from source, all of whose imports are checked with it, as settled
fn typelibs(
    tables: &elab::Tables<'_>,
    settled: &Settled,
    nominations: elab::Nominations<&str>,
) -> Vec<Result<typelib::Written, Unwritten>> {
    let db = r#type::Database::fork(&settled.layer);
    let names = typelib::exported(tables);
    // The units whose facts can depend on the nominations: the one declaring the
    // placeholders, and those importing it, directly or not
    let mut depends = vec![false; tables.shards.len()];
    if let Some(&placeholder) = tables.nominated.keys().next() {
        depends[tables.unit_of(placeholder).index()] = true;
        let mut changed = true;
        while changed {
            changed = false;
            for index in 0..tables.shards.len() {
                let providers = &tables.linked[index].providers;
                if !depends[index] && providers.iter().flatten().any(|p| depends[p.index()]) {
                    depends[index] = true;
                    changed = true;
                }
            }
        }
    }
    // A nominee's module that isn't checked leaves its placeholder dynamic, which
    // the facts would assume as a missing import's interface would be assumed
    let unchecked = nominations.into_iter().flatten().find(|&(module, _)| {
        !(tables.shards.iter()).any(|shard| shard.info.module == Some(module))
    });
    (tables.shards.iter().enumerate())
        .map(|(index, shard)| {
            if shard.info.source.is_none() {
                return Err(Unwritten::NoSource);
            }
            if shard.info.module.is_none() {
                return Err(Unwritten::NotModule);
            }
            let missing = (shard.modules.iter())
                .zip(&tables.linked[index].providers)
                .find(|(_, provider)| provider.is_none());
            if let Some((module, _)) = missing {
                return Err(Unwritten::MissingImport(
                    shard.strings[module.name.index()].to_string(),
                ));
            }
            if let (true, Some((module, _))) = (depends[index], unchecked) {
                return Err(Unwritten::MissingNominee(module.to_owned()));
            }
            let Some(kept) = &tables.linked[index].kept else {
                return Err(Unwritten::NotExportable);
            };
            let source = typelib::Source {
                tables,
                db: &db,
                unit: UnitId::from_index(index),
                kept,
                names: &names,
                members: &settled.members,
                public: &settled.public,
                nominations: depends[index].then_some(nominations),
            };
            typelib::write(&source).ok_or(Unwritten::NotExportable)
        })
        .collect()
}

/// What checking a unit in forks of its own concludes
struct UnitOutput {
    wellformed: (Vec<elab::UnitDiag>, Vec<elab::Unresolved>),
    overrides: (Vec<elab::UnitDiag>, Vec<elab::Unresolved>),
    cfg: Option<cfg::Ir>,
    /// The layer over the one lowering interned in that settles decorated
    /// members, which each flow run's fork is of
    layer: Option<Arc<r#type::Shared>>,
    /// Each flow run's fork, which its results are interned in, and its results,
    /// by run ID
    runs: Vec<(r#type::Database, flow::Results)>,
}

/// A unit's judgments, each variable named by its unit's source, and each
/// member by `results`, the check's own database its facts are interned in,
/// with what elaboration concluded about the unit
fn tree(
    tables: &elab::Tables<'_>,
    results: &r#type::Database,
    unit: UnitId,
    flow: &flow::Results,
    cfg: &cfg::Ir,
    layer: &Arc<r#type::Shared>,
    elaborated: Vec<(diag::Span, analysis::Entry)>,
) -> analysis::Tree {
    let db = r#type::Database::fork(layer);
    let file = &tables
        .info(unit)
        .source
        .expect("a unit judged has source")
        .file;
    let judgments = flow
        .facts
        .iter()
        .map(|&((span, role), seen)| {
            let (mut decl, mut overload, mut item) = (None, None, None);
            let name = match seen.detail {
                flow::Detail::Var(var) => match cfg.var(var).origin {
                    cfg::Origin::Source(_, name) => Some(Cow::Borrowed(db.symbol(name))),
                    cfg::Origin::Field(key) => Some(Cow::Borrowed(db.symbol(key.name))),
                    _ => None,
                },
                flow::Detail::Member(key) => {
                    if let &r#type::Type::Decl(class) = results.ty(seen.fact.ty) {
                        decl = Some(class);
                    }
                    let name = results.symbol(key.name);
                    Some(match key.special {
                        true => Cow::Owned(format!("({name})")),
                        false => Cow::Borrowed(name),
                    })
                }
                flow::Detail::Overload(index) => {
                    overload = Some(index);
                    None
                }
                flow::Detail::Item(module, name) => {
                    let name = results.symbol(name);
                    let module = tables.info(module).module.expect("only modules export");
                    item = Some((Some(Box::from(module)), Box::from(name)));
                    Some(Cow::Borrowed(name))
                }
                flow::Detail::None => None,
            };
            let entry = analysis::Entry {
                role,
                name: name.map(Box::from),
                ty: seen.fact.ty,
                unassigned: seen.fact.unassigned,
                decl,
                overload,
                item,
                group: None,
            };
            (span, entry)
        })
        .chain(elaborated)
        .map(|(span, entry)| (span, span.start()..file.end(span), entry))
        .collect();
    analysis::Tree::new(judgments)
}

/// A unit's flow runs' facts, copied into `results` through `copies`, then their
/// problems and undecided checks, each run's in turn, in source order
#[expect(clippy::type_complexity, reason = "taken apart by the caller")]
fn gather(
    runs: Vec<(r#type::Database, flow::Results)>,
    results: &mut r#type::Database,
    copies: &mut r#type::Copies,
) -> (
    Vec<((diag::Span, flow::Role), flow::Seen)>,
    Vec<flow::Problem>,
    Vec<(diag::Span, solver::Residual)>,
    Vec<(diag::Span, flow::Subject)>,
) {
    let mut facts = Vec::new();
    let mut problems = Vec::new();
    let mut unresolved = Vec::new();
    let mut subjects = Vec::new();
    for (db, mut run) in runs {
        if !run.facts.is_empty() {
            let mut copier = results.copier(&db, copies);
            facts.extend(run.facts.into_iter().map(|(key, mut seen)| {
                seen.fact.ty = copier.ty(seen.fact.ty);
                match &mut seen.detail {
                    flow::Detail::Member(member) => member.name = copier.symbol(member.name),
                    flow::Detail::Item(_, name) => *name = copier.symbol(*name),
                    _ => {}
                }
                (key, seen)
            }));
        }
        problems.append(&mut run.problems);
        unresolved.append(&mut run.unresolved);
        subjects.append(&mut run.subjects);
    }
    flow::sort(&mut problems, &mut unresolved);
    (facts, problems, unresolved, subjects)
}

/// Facts by span and role, joined where runs logged facts at one
fn merge(
    db: &r#type::Database,
    mut facts: Vec<((diag::Span, flow::Role), flow::Seen)>,
) -> Vec<((diag::Span, flow::Role), flow::Seen)> {
    if facts.is_empty() {
        return facts;
    }
    let gas = solver::Gas::default();
    let solver = solver::Solver::new(db, &gas);
    flow::collate(&mut facts, |old, new| solver.lub(old, new));
    facts
}

// Units are checked on other threads than the one that shares them
const _: () = {
    const fn send<T: Send>() {}
    const fn sync<T: Sync>() {}
    const fn owned<T: Send + 'static>() {}
    send::<UnitOutput>();
    send::<Lowered>();
    sync::<elab::Tables<'_>>();
    // A unit's runs are analyzed on other threads than the one that lowered it
    send::<r#type::Database>();
    send::<flow::Results>();
    sync::<cfg::Ir>();
    sync::<flow::Layout>();
    // A check's results outlive its units, and are shared among the threads
    // that query them
    owned::<Analysis>();
    sync::<Analysis>();
};

/// Check every unit, on a pool of `threads` threads, else the global pool,
/// giving their outputs by [`UnitId`]: each unit is lowered by [`lower_unit`],
/// every unit's decorator regions settled by [`settle_units`], and each
/// unit finished by [`finish_unit`] with what they settled to, which it gives too. Flow logs facts
/// only for an `analysis`.
fn check_units(
    shared: &Arc<r#type::Shared>,
    tables: &elab::Tables<'_>,
    threads: Option<NonZeroUsize>,
    analysis: bool,
) -> (Vec<UnitOutput>, Settled) {
    let count = tables.shards.len();
    let run = || {
        let lowered = each(tables, vec![(); count], |unit, ()| {
            lower_unit(shared, tables, unit)
        });
        let (lowered, settled) = settle_units(shared, tables, lowered, analysis);
        let outputs = each(tables, lowered, |unit, lowered| {
            finish_unit(tables, unit, lowered, &settled, analysis)
        });
        (outputs, settled)
    };
    // With traces, one thread, so that they don't interleave
    let threads = if cfg!(feature = "debug") && std::env::var_os("DOLANG_DEBUG").is_some() {
        NonZeroUsize::new(1)
    } else {
        threads
    };
    match threads {
        Some(threads) if !cfg!(target_family = "wasm") => rayon::ThreadPoolBuilder::new()
            .num_threads(threads.get().min(count).max(1))
            .build()
            .expect("the pool's threads start")
            .install(run),
        // The global pool, which runs everything on this thread without threads to
        // spawn
        _ => run(),
    }
}

/// `f` of each unit and its item, `items` and the results both by [`UnitId`], in
/// tasks on the current pool, returning once all are done
fn each<I: Send, T: Send>(
    tables: &elab::Tables<'_>,
    items: Vec<I>,
    f: impl Fn(UnitId, I) -> T + Sync,
) -> Vec<T> {
    let mut slots: Vec<Option<T>> = items.iter().map(|_| None).collect();
    let mut work: Vec<_> = items
        .into_iter()
        .zip(slots.iter_mut())
        .enumerate()
        .map(|(index, (item, slot))| (UnitId::from_index(index), item, slot))
        .collect();
    // Largest first, so that no large unit starts last; typelibs have nothing of
    // their own to check
    work.sort_by_key_dyn(&mut |(unit, ..)| {
        let info = tables.info(*unit);
        std::cmp::Reverse(info.source.map_or(0, |source| source.file.newlines().len()))
    });
    // FIFO, so that the worker spawning the units takes them largest first too
    let f = &f;
    rayon::scope_fifo(|scope| {
        for (unit, item, slot) in work {
            scope.spawn_fifo(move |_| *slot = Some(f(unit, item)));
        }
    });
    slots
        .into_iter()
        .map(|slot| slot.expect("every unit is done"))
        .collect()
}

/// What checking a unit concludes before its decorated members and exports settle
struct Lowered {
    wellformed: (Vec<elab::UnitDiag>, Vec<elab::Unresolved>),
    /// A unit with source's CFG, and the layer lowering interned in
    lowered: Option<(cfg::Ir, Arc<r#type::Shared>)>,
    /// Each region that settled, by its index: what its declaration settled to,
    /// and its settle run's fork, which that type is interned in, with what the
    /// run concluded
    settled: Vec<RegionSettled>,
    /// How many of `settled` came before the current round
    gathered: usize,
    /// The regions to settle in the next round, by index
    pending: Vec<usize>,
    /// Each region, by index, whose last settle run reached the declaration not
    /// settled yet
    blocked: Vec<(usize, r#type::DeclId)>,
}

/// A region that settled
struct RegionSettled {
    index: usize,
    member: r#type::SettledMember,
    /// Whether its declaration is public, so that its typelib writes what it
    /// settled to
    public: bool,
    /// Why what its public declaration settled to can't be quoted, if it can't,
    /// which leaves it unknown
    unquotable: Option<elab::quote::Unquotable>,
    db: r#type::Database,
    results: flow::Results,
}

/// What every unit's decorated members and exports settled to, in a layer over
/// the shared base that holds their types, and those whose regions block on each
/// other
struct Settled {
    layer: Arc<r#type::Shared>,
    members: r#type::Settled,
    /// The public declarations among them, settled from source
    public: FxHashSet<r#type::DeclId>,
    cycles: FxHashSet<r#type::DeclId>,
}

/// Check a unit's well-formedness and lower its bodies, each in a new fork of
/// `shared`; a typelib's well-formedness was checked with its source, and it has
/// no bodies
fn lower_unit(shared: &Arc<r#type::Shared>, tables: &elab::Tables<'_>, unit: UnitId) -> Lowered {
    if tables.info(unit).source.is_none() {
        // The solver copes with an ill-formed type
        return Lowered {
            wellformed: (Vec::new(), Vec::new()),
            lowered: None,
            settled: Vec::new(),
            gathered: 0,
            pending: Vec::new(),
            blocked: Vec::new(),
        };
    }
    // A fork of its own, so that what it interns isn't in the layer
    let mut wellformed = Vec::new();
    let unresolved = elab::wellformed(
        &r#type::Database::fork(shared),
        tables,
        unit,
        &mut wellformed,
    );
    let db = r#type::Database::fork(shared);
    let ir = lower::lower(tables, &db, unit);
    debug_assert_eq!(ir.validate(), Ok(()), "lowering builds a valid graph");
    #[cfg(debug_assertions)]
    ir.check_stack_depths();
    #[cfg(feature = "debug")]
    if let Err(e) = export_dot(&ir, &db, tables.info(unit)) {
        dolang_util::debug_eprintln!(topic: "dot", "Typing CFG DOT export failed: {e}");
    }
    let pending = (0..ir.regions().len()).collect();
    Lowered {
        wellformed: (wellformed, unresolved),
        lowered: Some((ir, db.share())),
        settled: Vec::new(),
        gathered: 0,
        pending,
        blocked: Vec::new(),
    }
}

/// Settle every unit's decorator regions, in rounds until none settles more. A
/// region blocked on a declaration not settled yet runs again in the round after
/// that declaration settles; one that otherwise can't settle stays, for flow to
/// check. Then splice out the regions that settled.
fn settle_units(
    shared: &Arc<r#type::Shared>,
    tables: &elab::Tables<'_>,
    mut lowered: Vec<Lowered>,
    analysis: bool,
) -> (Vec<Lowered>, Settled) {
    let mut settled = Settled {
        layer: Arc::clone(shared),
        // A typelib's are given, so no region waits on them
        members: given(tables, shared),
        public: FxHashSet::default(),
        cycles: FxHashSet::default(),
    };
    while lowered.iter().any(|lowered| !lowered.pending.is_empty()) {
        lowered = each(tables, lowered, |_, lowered| {
            settle_round(tables, lowered, &settled, analysis)
        });
        // Copied into a layer over the last, so that each round copies only
        // what it settled
        let mut db = r#type::Database::fork(&settled.layer);
        let mut fresh = FxHashSet::default();
        for lowered in &mut lowered {
            let Some((ir, _)) = &lowered.lowered else {
                continue;
            };
            for region in &lowered.settled[lowered.gathered..] {
                let decl = ir.regions()[region.index].decl;
                let mut copies = r#type::Copies::default();
                let mut copier = db.copier(&region.db, &mut copies);
                // What a typelib can't write, every importer reads as unknown
                let member = match region.unquotable {
                    Some(_) => region.member.map(|_| db.unknown()),
                    None => region.member.map(|ty| copier.ty(ty)),
                };
                settled.members.insert(decl, member);
                if region.public {
                    settled.public.insert(decl);
                }
                fresh.insert(decl);
            }
            lowered.gathered = lowered.settled.len();
        }
        settled.layer = db.share();
        for lowered in &mut lowered {
            let (retry, blocked) = std::mem::take(&mut lowered.blocked)
                .into_iter()
                .partition(|(_, decl)| fresh.contains(decl));
            lowered.blocked = blocked;
            lowered.pending = retry.into_iter().map(|(index, _)| index).collect();
        }
    }
    settled.cycles = cycles(&lowered);
    for lowered in &mut lowered {
        let Some((ir, _)) = &mut lowered.lowered else {
            continue;
        };
        for region in &lowered.settled {
            ir.splice(region.index);
        }
        debug_assert_eq!(ir.validate(), Ok(()), "splicing keeps a valid graph");
    }
    (lowered, settled)
}

/// Settle a lowered unit's pending regions, each in a fork of its own of the
/// unit's layer with the members `settled` so far
fn settle_round(
    tables: &elab::Tables<'_>,
    mut lowered: Lowered,
    settled: &Settled,
    analysis: bool,
) -> Lowered {
    let Some((ir, layer)) = &lowered.lowered else {
        return lowered;
    };
    if lowered.pending.is_empty() {
        return lowered;
    }
    let layer = with_settled(layer, settled);
    let layout = flow::Layout::new(ir);
    let runs = ir.runs();
    let run = &runs[cfg::RunId::module().index()];
    for index in std::mem::take(&mut lowered.pending) {
        let region = &ir.regions()[index];
        match flow::settle(ir, &layout, run, region, &layer, tables, analysis) {
            flow::Settle::Settled(settled) => {
                let (db, results, member, escaped) = *settled;
                let public = public(tables, region);
                let unquotable = escaped.or_else(|| {
                    let (_, ty) = typelib::Form::of(member);
                    public
                        .then(|| elab::quote::unquotable(&db, tables, ty))
                        .flatten()
                });
                lowered.settled.push(RegionSettled {
                    index,
                    member,
                    public,
                    unquotable,
                    db,
                    results,
                });
            }
            flow::Settle::Blocked(decl) => lowered.blocked.push((index, decl)),
            flow::Settle::Failed => {}
        }
    }
    lowered
}

/// Whether a region's declaration is public, so that what it settles to is
/// quoted in its unit's typelib: an export, or a public or special method of an
/// exported class, as the typelib keeps
fn public(tables: &elab::Tables<'_>, region: &cfg::Region) -> bool {
    match region.owner {
        cfg::Owner::Export { .. } => true,
        cfg::Owner::Method { class, .. } => {
            let Some(elab::DeclNode::Methods(methods)) = tables.decl(region.decl).surface() else {
                unreachable!("a method is declared as one")
            };
            let primary = (methods.iter())
                .find(|method| !method.overload)
                .unwrap_or(&methods[0]);
            elab::sig::exported(tables, class) && (primary.public || primary.special.is_some())
        }
    }
}

/// What typelibs' decorated declarations settled to, interned in `db`: what each
/// typelib records, and for a declaration it records nothing of, an unknown
/// value
fn given(tables: &elab::Tables<'_>, db: &r#type::Shared) -> r#type::Settled {
    let mut members = r#type::Settled::default();
    for (index, shard) in tables.shards.iter().enumerate() {
        if shard.info.source.is_some() {
            continue;
        }
        members.extend(tables.given[index].iter().copied());
        // What a typelib couldn't write is unknown
        let base = tables.base(UnitId::from_index(index)).decls;
        for decl in (base..base + shard.decls.len()).map(r#type::DeclId::from_index) {
            if db.declaration(decl).source.decorated {
                members
                    .entry(decl)
                    .or_insert(r#type::SettledMember::Value(db.unknown()));
            }
        }
    }
    members
}

/// A layer over a unit's `layer` with the members `settled` copied into it
fn with_settled(layer: &Arc<r#type::Shared>, settled: &Settled) -> Arc<r#type::Shared> {
    let mut db = r#type::Database::fork(layer);
    let from = r#type::Database::fork(&settled.layer);
    let mut copies = r#type::Copies::default();
    let mut copier = db.copier(&from, &mut copies);
    let members = settled
        .members
        .iter()
        .map(|(&decl, &member)| (decl, member.map(|ty| copier.ty(ty))))
        .collect();
    db.settle(Arc::new(members));
    db.share()
}

/// The declarations of regions still blocked that block on each other, each
/// region blocked on the declaration it reached first, or its own
fn cycles(lowered: &[Lowered]) -> FxHashSet<r#type::DeclId> {
    let waits: FxHashMap<r#type::DeclId, r#type::DeclId> = lowered
        .iter()
        .filter_map(|lowered| Some((lowered.lowered.as_ref()?, &lowered.blocked)))
        .flat_map(|((ir, _), blocked)| {
            blocked
                .iter()
                .map(|&(index, on)| (ir.regions()[index].decl, on))
        })
        .collect();
    let mut cycles = FxHashSet::default();
    let mut done = FxHashSet::default();
    for &start in waits.keys() {
        // Follow what each waits on until it ends, or comes back to the path
        let mut path = Vec::new();
        let mut at = start;
        while !done.contains(&at) && !path.contains(&at) {
            path.push(at);
            match waits.get(&at) {
                Some(&next) => at = next,
                None => break,
            }
        }
        if let Some(from) = path.iter().position(|&decl| decl == at) {
            cycles.extend(path[from..].iter().copied());
        }
        done.extend(path);
    }
    cycles
}

/// Check a lowered unit's overrides and bodies with every unit's decorated members
/// and exports `settled`, copied into a layer over the one it was lowered in that
/// each check forks; a typelib's overrides were checked with its source, and it has no bodies
fn finish_unit(
    tables: &elab::Tables<'_>,
    unit: UnitId,
    lowered: Lowered,
    settled: &Settled,
    analysis: bool,
) -> UnitOutput {
    let Lowered {
        wellformed,
        lowered,
        settled: regions,
        ..
    } = lowered;
    let Some((ir, layer)) = lowered else {
        // A nonconforming member only misleads checks against it
        return UnitOutput {
            wellformed,
            overrides: (Vec::new(), Vec::new()),
            cfg: None,
            layer: None,
            runs: Vec::new(),
        };
    };
    let layer = with_settled(&layer, settled);
    let unquotable = regions
        .iter()
        .filter_map(|settled| {
            let region = &ir.regions()[settled.index];
            Some((region.decl, (region.decorator, settled.unquotable?)))
        })
        .collect();
    let mut overrides = Vec::new();
    let mut unresolved = elab::settled_members(
        &r#type::Database::fork(&layer),
        tables,
        unit,
        &settled.cycles,
        &unquotable,
        &mut overrides,
    );
    unresolved.extend(elab::overrides(
        &r#type::Database::fork(&layer),
        tables,
        unit,
        &mut overrides,
    ));
    // Each run has a fork of the layer of its own
    let layout = flow::Layout::new(&ir);
    let mut runs = flow::analyze(&ir, &layout, &ir.runs(), &layer, tables, analysis);
    // A settled region's run is the only one that saw its blocks
    runs.extend(
        regions
            .into_iter()
            .map(|region| (region.db, region.results)),
    );
    UnitOutput {
        wellformed,
        overrides: (overrides, unresolved),
        cfg: Some(ir),
        layer: Some(layer),
        runs,
    }
}

/// Export a unit's typing CFG to a DOT file under `DOLANG_EXPORT_DOT`, if it is set
#[cfg(feature = "debug")]
fn export_dot(ir: &cfg::Ir, db: &r#type::Database, info: &elab::UnitInfo) -> std::io::Result<()> {
    let Some(out) = crate::dot_path(info.path, "typeck.dot")? else {
        return Ok(());
    };
    ir.dot(db, &mut std::fs::File::create(&out)?)?;
    dolang_util::debug_eprintln!(topic: "dot", "Typing CFG DOT exported to: {}", out.display());
    Ok(())
}

/// The result of checking a set of units.
///
/// A check the checker couldn't decide in a strict unit is an error by default
/// (configurable via `@check`'s `undecided:` override); in a gradual unit, which
/// accepts `Unknown`, it isn't reported by default. Units that could not be
/// checked at all are refused by [`Check::unit`].
pub struct Checked {
    diagnostics: Vec<Diag>,
    /// Each unit's name and path, by [`UnitId`]
    units: Vec<Located>,
    /// Each written type, with the kinds of its binder group's binders, for
    /// [`Checked::smoke`]
    site_kinds: Vec<(r#type::TypeId, Vec<r#type::Kind>)>,
    /// The database every unit's fork is of
    shared: Arc<r#type::Shared>,
    /// A database of the check's own, which flow's facts are copied into, and the
    /// names of its declarations
    #[cfg(test)]
    types: Arc<analysis::Types>,
    /// What the check concluded about its units' spans, if the check asked
    analysis: Option<Analysis>,
    /// Each unit's typelib, or why it has none, by [`UnitId`],
    /// if the check asked
    typelibs: Option<Vec<Result<typelib::Written, Unwritten>>>,
    /// Each unit's typing CFG, by [`UnitId`], for a unit checked from source
    #[cfg(test)]
    cfgs: Vec<Option<cfg::Ir>>,
    /// The layer each unit's flow runs forked, by [`UnitId`], for a unit checked
    /// from source
    #[cfg(test)]
    layers: Vec<Option<Arc<r#type::Shared>>>,
    /// What flow analysis concluded about each unit, by [`UnitId`], for a unit checked
    /// from source, its facts' types interned in `types`
    #[cfg(test)]
    flows: Vec<Option<flow::Results>>,
}

/// A checked unit's name and path
struct Located {
    /// A module's name, absent for a script
    name: Option<String>,
    path: PathBuf,
}

impl Checked {
    /// Iterate the type checker's diagnostics.
    ///
    /// Every location names the unit it refers to. The units' own diagnostics
    /// are not included.
    pub fn diagnostics(&self) -> impl Iterator<Item = &Diag> {
        self.diagnostics.iter()
    }

    /// The path of a checked unit: the one it was compiled with, or for a typelib,
    /// its module's when the typelib was written.
    pub fn path(&self, unit: UnitId) -> &Path {
        &self.units[unit.index()].path
    }

    /// The module name of a checked unit, as an [`Analysis`] names the modules
    /// declarations are in. `None` for a script, which has none.
    pub fn name(&self, unit: UnitId) -> Option<&str> {
        self.units[unit.index()].name.as_deref()
    }

    /// Write a module's typelib: its declarations as the checker holds them, without
    /// its source. Read it back with [`Typelib::read`].
    ///
    /// The typelib is written whatever the check's diagnostics, which report what
    /// is wrong with the declarations it holds.
    ///
    /// # Errors
    ///
    /// | Kind | Condition |
    /// | ---- | --------- |
    /// | [`ErrorKind::NotRequested`](crate::ErrorKind::NotRequested) | The check wasn't asked for typelibs with [`Check::typelibs`] |
    /// | [`ErrorKind::NoSource`](crate::ErrorKind::NoSource) | The unit was checked from its typelib |
    /// | [`ErrorKind::NotModule`](crate::ErrorKind::NotModule) | The unit is not a module |
    /// | [`ErrorKind::MissingImport`](crate::ErrorKind::MissingImport) | The module imports a module that wasn't checked with it, or is or imports `strand` and the module of a nominated type wasn't (see [`Check::pipes`] and [`Check::scripts`]) |
    /// | [`ErrorKind::NotExportable`](crate::ErrorKind::NotExportable) | The module's public interface names a private declaration, which the check's diagnostics report |
    /// | [`ErrorKind::Io`](crate::ErrorKind::Io) | Writing failed |
    pub fn typelib(&self, unit: UnitId, write: &mut dyn Write) -> Result<(), Error> {
        Ok(write.write_all(&self.written(unit)?.bytes())?)
    }

    /// A module's typelib as [`Checked::typelib`] writes it, read back without
    /// making its bytes, for an embedder that only checks against it.
    ///
    /// # Errors
    ///
    /// As [`Checked::typelib`], but for [`ErrorKind::Io`](crate::ErrorKind::Io).
    pub fn typelib_owned(&self, unit: UnitId) -> Result<Typelib<'static>, Error> {
        (self.written(unit)?.library())
            .map(|library| Typelib { library })
            .map_err(|invalid| Error(ErrorInfo::Typelib(invalid)))
    }

    /// What the check wrote a unit's typelib from, or why it has none
    fn written(&self, unit: UnitId) -> Result<&typelib::Written, Error> {
        let typelibs = self
            .typelibs
            .as_ref()
            .ok_or(Error(ErrorInfo::NotRequested))?;
        match &typelibs[unit.index()] {
            Ok(written) => Ok(written),
            Err(Unwritten::NoSource) => Err(Error(ErrorInfo::NoSource)),
            Err(Unwritten::NotModule) => Err(Error(ErrorInfo::NotModule)),
            Err(Unwritten::MissingImport(name)) => {
                Err(Error(ErrorInfo::MissingImport(name.clone())))
            }
            Err(Unwritten::MissingNominee(name)) => {
                Err(Error(ErrorInfo::MissingNominee(name.clone())))
            }
            Err(Unwritten::NotExportable) => Err(Error(ErrorInfo::NotExportable)),
        }
    }

    /// What the check concluded about its units' spans, if the check asked for it
    /// with [`Check::analysis`].
    pub fn analysis(&self) -> Option<&Analysis> {
        self.analysis.as_ref()
    }

    /// Take what the check concluded about its units' spans, if the check asked
    /// for it with [`Check::analysis`].
    pub fn into_analysis(self) -> Option<Analysis> {
        self.analysis
    }

    /// A fact's type, interned in the results
    #[cfg(test)]
    fn render_fact(&self, ty: r#type::TypeId) -> String {
        self.types.render(ty, &[], Style::Full)
    }

    /// Relate every type the database holds to itself and to top, interpreting each
    /// binder as the dynamic type or schema of its kind, to show that the solver can
    /// judge the sealed database without panicking. The outcomes are discarded.
    #[doc(hidden)]
    pub fn smoke(&self) {
        use solver::{Gas, Provenance, Solver};

        let db = &r#type::Database::fork(&self.shared);
        let gas = Gas::default();
        let mut solver = Solver::new(db, &gas);
        let relate = |solver: &mut Solver<'_>, ty, kinds: &[r#type::Kind]| {
            let group = kinds
                .iter()
                .map(|&kind| solver.closed(db.unknown_of(kind)))
                .collect();
            let environment = solver.environment(solver.empty_environment(), group);
            let view = solver.view(ty, environment);
            solver.constrain(view, view, Provenance::probe());
            if db.kind(ty) == r#type::Kind::Type {
                solver.constrain(view, solver.closed(db.top()), Provenance::probe());
            }
        };
        for (_, declaration) in db.declarations() {
            let kinds: Vec<_> = match db.ty(declaration.ty) {
                r#type::Type::Quantified { binders, .. } => {
                    binders.iter().map(|binder| binder.kind).collect()
                }
                _ => Vec::new(),
            };
            let body = match db.ty(declaration.ty) {
                r#type::Type::Quantified { body, .. } => *body,
                _ => declaration.ty,
            };
            relate(&mut solver, body, &kinds);
            for supertype in declaration.supertypes.iter() {
                relate(&mut solver, supertype.ty, &kinds);
            }
            for (_, member) in declaration.members.iter() {
                if let r#type::Member::Field { ty, .. } = member {
                    relate(&mut solver, *ty, &kinds);
                }
            }
            // A case is closed over its family's binders and its own
            for case in declaration.cases.iter() {
                relate(&mut solver, case.body, &[]);
                relate(&mut solver, case.result, &[]);
            }
        }
        for (ty, kinds) in &self.site_kinds {
            relate(&mut solver, *ty, kinds);
        }
        solver.quiesce();
        self.smoke_members();
    }

    /// Look up every member a class or its direct supertypes declare, through the
    /// receiver of one of its instance methods under that method's rigids.
    fn smoke_members(&self) {
        use solver::{Gas, Solver};
        use r#type::{Element, Member, Scope, Type};

        let db = &r#type::Database::fork(&self.shared);
        let declared = |ty| match *db.ty(ty) {
            Type::Decl(decl) => Some(decl),
            Type::Apply { base, .. } => match *db.ty(base) {
                Type::Decl(decl) => Some(decl),
                _ => None,
            },
            _ => None,
        };
        for (class, declaration) in db.declarations() {
            let mut keys: Vec<_> = declaration.members.iter().map(|(key, _)| *key).collect();
            for decl in declaration
                .supertypes
                .iter()
                .filter_map(|supertype| declared(supertype.ty))
            {
                let members = &db.declaration(decl).members;
                keys.extend(
                    members
                        .iter()
                        .map(|(key, _)| *key)
                        .filter(|key| !key.private),
                );
            }
            let receiver = declaration.members.iter().find_map(|(_, member)| {
                let Member::Method {
                    decl,
                    scope: Scope::Instance,
                    ..
                } = *member
                else {
                    return None;
                };
                let mut ty = db.declaration(decl).ty;
                if let Type::Quantified { body, .. } = db.ty(ty) {
                    ty = *body;
                }
                let Type::Function(function) = db.ty(ty) else {
                    return None;
                };
                let Type::Schema(items) = db.ty(function.params) else {
                    return None;
                };
                match items.first()?.element {
                    Element::Positional(receiver) => Some((decl, receiver)),
                    _ => None,
                }
            });
            let Some((method, receiver)) = receiver else {
                continue;
            };
            let gas = Gas::default();
            let mut solver = Solver::new(db, &gas);
            let environment = solver.rigid_environment(method);
            let receiver = solver.view(receiver, environment);
            for key in keys {
                let _ = if key.private {
                    solver.private_member(receiver, class, key)
                } else {
                    solver.member(receiver, key)
                };
            }
        }
    }
}
