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
mod cfg;
#[cfg(test)]
mod diagnostics;
mod elab;
mod flow;
mod lower;
mod report;
pub(crate) mod settings;
mod settle;
mod smoke;
mod solver;
#[cfg(feature = "debug")]
mod trace;
pub(crate) mod typelib;
mod types;
mod undecided;

use std::{
    io::Write,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::Arc,
};

use dolang_util::sort::SortDyn;
use rustc_hash::FxHashSet;

use crate::{
    Error, ErrorInfo, Mode, Unit, UnitId,
    diag::{self, Diag},
};

pub use analysis::{Analysis, Declaration, Judged, Node};
pub use flow::Role;
pub use types::Style;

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
    /// Each unit's shard, collected when it was added, and its typelib if it has
    /// no source, by [`UnitId`]
    units: Vec<(elab::Shard<'u>, Option<&'u typelib::Library<'u>>)>,
    modules: FxHashSet<&'u str>,
    /// The types `strand`'s nominated placeholders stand for (see [`Check::pipes`]
    /// and [`Check::scripts`])
    nominations: elab::Nominations<&'u str>,
    /// The threads to check units on, if not rayon's global pool
    threads: Option<NonZeroUsize>,
    /// Whether to give the check an [`Analysis`]
    analysis: bool,
    /// Whether to keep test inspection data (`types`, `cfgs`, `layers`, `flows`)
    #[cfg(test)]
    inspect: bool,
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
            #[cfg(test)]
            inspect: true,
            typelibs: false,
        }
    }

    /// Whether to keep test inspection data (`types`, `cfgs`, `layers`, `flows`).
    /// Defaults to `true` in tests; setting `false` exercises the CLI
    /// diagnostics-only path.
    #[cfg(test)]
    pub(crate) fn inspect(&mut self, enabled: bool) -> &mut Self {
        self.inspect = enabled;
        self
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
        self.units.push((elab::collect(unit), None));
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
        (self.units).push((library.shard(), Some(library)));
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
        let mut db = types::Database::new();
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
        let (mut outputs, settled) =
            settle::check_units(&shared, &tables, self.threads, self.analysis);
        // Written once settled, with what public declarations settled to
        let typelibs = self
            .typelibs
            .then(|| typelib::typelibs(&tables, &settled, self.nominations));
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
        let full = {
            #[cfg(test)]
            {
                self.analysis || self.inspect
            }
            #[cfg(not(test))]
            {
                self.analysis
            }
        };
        let collected = if full {
            collect_full(
                &shared,
                &tables,
                outputs,
                self.analysis,
                &mut diags,
                &mut unresolved,
                &mut subjects,
            )
        } else {
            gather_diagnostics(outputs, &mut diags, &mut unresolved, &mut subjects);
            Collected::default()
        };
        #[cfg(feature = "debug")]
        if let Some(analysis) = &collected.analysis {
            trace::elab(analysis, &tables);
        }
        undecided::report(&tables, &unresolved, &subjects, &mut diags);
        report::merge_alternatives(&mut diags);
        let check = Checked {
            #[cfg(test)]
            cfgs: collected.cfgs,
            #[cfg(test)]
            layers: collected.layers,
            #[cfg(test)]
            flows: collected.flows,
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
            types: collected.types,
            analysis: collected.analysis,
            typelibs,
        };
        (check, tables)
    }
}

/// Outputs collected from flow analysis for [`Checked`]
#[derive(Default)]
struct Collected {
    analysis: Option<Analysis>,
    #[cfg(test)]
    types: Option<Arc<analysis::Types>>,
    #[cfg(test)]
    cfgs: Vec<Option<cfg::Ir>>,
    #[cfg(test)]
    layers: Vec<Option<Arc<types::Shared>>>,
    #[cfg(test)]
    flows: Vec<Option<flow::Results>>,
}

/// What a unit's flow runs produced, in source order
struct Gathered {
    facts: Vec<((diag::Span, flow::Role), flow::Seen)>,
    problems: Vec<flow::Problem>,
    unresolved: Vec<(diag::Span, solver::Residual)>,
    subjects: Vec<(diag::Span, flow::Subject)>,
}

/// Collect only problems, undecided checks, and subjects when neither an
/// analysis nor test inspection is requested
fn gather_diagnostics(
    outputs: Vec<settle::UnitOutput>,
    diags: &mut Vec<elab::UnitDiag>,
    unresolved: &mut Vec<elab::Unresolved>,
    subjects: &mut Vec<(types::UnitSpan, flow::Subject)>,
) {
    for (index, output) in outputs.into_iter().enumerate() {
        let unit = UnitId::from_index(index);
        if output.cfg.is_none() {
            continue;
        }
        let gathered = gather(output.runs, None);
        subjects.extend(
            gathered
                .subjects
                .into_iter()
                .map(|(span, subject)| (types::UnitSpan { unit, span }, subject)),
        );
        for problem in gathered.problems {
            diags.push((unit, report::Diag::new(problem)));
        }
        unresolved.extend(
            gathered
                .unresolved
                .into_iter()
                .map(|(span, residual)| elab::Unresolved {
                    span: types::UnitSpan { unit, span },
                    residual,
                }),
        );
    }
}

/// Copy every flow run's facts into a database of the check's own, build
/// declaration labels, merge facts, and construct `Analysis` if requested
fn collect_full(
    shared: &Arc<types::Shared>,
    tables: &elab::Tables<'_>,
    outputs: Vec<settle::UnitOutput>,
    want_analysis: bool,
    diags: &mut Vec<elab::UnitDiag>,
    unresolved: &mut Vec<elab::Unresolved>,
    subjects: &mut Vec<(types::UnitSpan, flow::Subject)>,
) -> Collected {
    // Each run's logged facts are copied into a database of the check's own,
    // which copies what the check's base holds once
    let mut results = types::Database::new();
    let mut copies = types::Copies::default();
    let mut cfgs = Vec::with_capacity(outputs.len());
    let mut layers = Vec::with_capacity(outputs.len());
    let mut gathered = Vec::with_capacity(outputs.len());
    for (index, output) in outputs.into_iter().enumerate() {
        let unit = UnitId::from_index(index);
        let flow = output.cfg.is_some().then(|| {
            let unit_gathered = gather(output.runs, Some((&mut results, &mut copies)));
            subjects.extend(
                unit_gathered
                    .subjects
                    .into_iter()
                    .map(|(span, subject)| (types::UnitSpan { unit, span }, subject)),
            );
            for problem in &unit_gathered.problems {
                diags.push((unit, report::Diag::new(problem.clone())));
            }
            unresolved.extend(
                unit_gathered
                    .unresolved
                    .iter()
                    .map(|&(span, residual)| elab::Unresolved {
                        span: types::UnitSpan { unit, span },
                        residual,
                    }),
            );
            (
                unit_gathered.facts,
                unit_gathered.problems,
                unit_gathered.unresolved,
            )
        });
        cfgs.push(output.cfg);
        layers.push(output.layer);
        gathered.push(flow);
    }
    // What elaboration concluded about each unit with source, copied in too
    let elaborated: Vec<_> = {
        let from = types::Database::fork(shared);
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
            let name = types::Names::declaration(tables, original).into_owned();
            (
                name.into_boxed_str(),
                types::Names::collection(tables, original),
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
        let db = types::Database::fork(&types.db);
        let units = flows
            .iter()
            .zip(&cfgs)
            .zip(&layers)
            .zip(elaborated)
            .enumerate()
            .map(|(index, (((flow, cfg), layer), elaborated))| {
                let unit = UnitId::from_index(index);
                let (flow, cfg, layer) = (flow.as_ref()?, cfg.as_ref()?, layer.as_ref()?);
                Some(analysis::Tree::build(
                    tables, &db, unit, flow, cfg, layer, elaborated,
                ))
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
    Collected {
        analysis,
        #[cfg(test)]
        types: Some(types),
        #[cfg(test)]
        cfgs,
        #[cfg(test)]
        layers,
        #[cfg(test)]
        flows,
    }
}

/// Gather a unit's flow runs' problems, undecided checks, subjects, and—when
/// `into` is given—facts copied into the check's database, in source order
fn gather(
    runs: Vec<(types::Database, flow::Results)>,
    mut into: Option<(&mut types::Database, &mut types::Copies)>,
) -> Gathered {
    let mut facts = Vec::new();
    let mut problems = Vec::new();
    let mut unresolved = Vec::new();
    let mut subjects = Vec::new();
    for (db, mut run) in runs {
        if let Some((results, copies)) = &mut into
            && !run.facts.is_empty()
        {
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
    Gathered {
        facts,
        problems,
        unresolved,
        subjects,
    }
}

/// Facts by span and role, joined where runs logged facts at one
fn merge(
    db: &types::Database,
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
    sync::<elab::Tables<'_>>();
    // A unit's runs are analyzed on other threads than the one that lowered it
    send::<types::Database>();
    send::<flow::Results>();
    sync::<cfg::Ir>();
    sync::<flow::Layout>();
    // A check's results outlive its units, and are shared among the threads
    // that query them
    owned::<Analysis>();
    sync::<Analysis>();
};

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
    site_kinds: Vec<(types::TypeId, Vec<types::Kind>)>,
    /// The database every unit's fork is of
    shared: Arc<types::Shared>,
    /// A database of the check's own, which flow's facts are copied into, and the
    /// names of its declarations
    #[cfg(test)]
    types: Option<Arc<analysis::Types>>,
    /// What the check concluded about its units' spans, if the check asked
    analysis: Option<Analysis>,
    /// Each unit's typelib, or why it has none, by [`UnitId`],
    /// if the check asked
    typelibs: Option<Vec<Result<typelib::Written, typelib::Unwritten>>>,
    /// Each unit's typing CFG, by [`UnitId`], for a unit checked from source
    #[cfg(test)]
    cfgs: Vec<Option<cfg::Ir>>,
    /// The layer each unit's flow runs forked, by [`UnitId`], for a unit checked
    /// from source
    #[cfg(test)]
    layers: Vec<Option<Arc<types::Shared>>>,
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
            Err(typelib::Unwritten::NoSource) => Err(Error(ErrorInfo::NoSource)),
            Err(typelib::Unwritten::NotModule) => Err(Error(ErrorInfo::NotModule)),
            Err(typelib::Unwritten::MissingImport(name)) => {
                Err(Error(ErrorInfo::MissingImport(name.clone())))
            }
            Err(typelib::Unwritten::MissingNominee(name)) => {
                Err(Error(ErrorInfo::MissingNominee(name.clone())))
            }
            Err(typelib::Unwritten::NotExportable) => Err(Error(ErrorInfo::NotExportable)),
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
    fn render_fact(&self, ty: types::TypeId) -> String {
        self.types
            .as_ref()
            .expect("check collected inspection data")
            .render(ty, &[], Style::Full)
    }
}
