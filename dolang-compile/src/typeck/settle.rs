//! Per-unit parallel execution and multi-round decorator settling.

use std::{num::NonZeroUsize, sync::Arc};

use dolang_util::sort::SortDyn;
use rustc_hash::{FxHashMap, FxHashSet};

use super::{cfg, elab, flow, lower, typelib, types};
use crate::UnitId;

/// What checking a unit in forks of its own concludes
pub(super) struct UnitOutput {
    pub(super) wellformed: (Vec<elab::UnitDiag>, Vec<elab::Unresolved>),
    pub(super) overrides: (Vec<elab::UnitDiag>, Vec<elab::Unresolved>),
    pub(super) cfg: Option<cfg::Ir>,
    /// The layer over the one lowering interned in that settles decorated
    /// members, which each flow run's fork is of
    pub(super) layer: Option<Arc<types::Shared>>,
    /// Each flow run's fork, which its results are interned in, and its results,
    /// by run ID
    pub(super) runs: Vec<(types::Database, flow::Results)>,
}

/// What every unit's decorated members and exports settled to, in a layer over
/// the shared base that holds their types, and those whose regions block on each
/// other
pub(super) struct Settled {
    pub(super) layer: Arc<types::Shared>,
    pub(super) members: types::Settled,
    /// The public declarations among them, settled from source
    pub(super) public: FxHashSet<types::DeclId>,
    pub(super) cycles: FxHashSet<types::DeclId>,
}

/// What checking a unit concludes before its decorated members and exports settle
struct Lowered {
    wellformed: (Vec<elab::UnitDiag>, Vec<elab::Unresolved>),
    /// A unit with source's CFG, and the layer lowering interned in
    lowered: Option<(cfg::Ir, Arc<types::Shared>)>,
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
    blocked: Vec<(usize, types::DeclId)>,
}

/// A region that settled
struct RegionSettled {
    index: usize,
    member: types::SettledMember,
    /// Whether its declaration is public, so that its typelib writes what it
    /// settled to
    public: bool,
    /// Why what its public declaration settled to can't be quoted, if it can't,
    /// which leaves it unknown
    unquotable: Option<elab::quote::Unquotable>,
    db: types::Database,
    results: flow::Results,
}

const _: () = {
    const fn send<T: Send>() {}
    send::<UnitOutput>();
    send::<Lowered>();
};

/// Check every unit, on a pool of `threads` threads, else the global pool,
/// giving their outputs by [`UnitId`]: each unit is lowered by [`lower_unit`],
/// every unit's decorator regions settled by [`settle_units`], and each
/// unit finished by [`finish_unit`] with what they settled to, which it gives too. Flow logs facts
/// only for an `analysis`.
pub(super) fn check_units(
    shared: &Arc<types::Shared>,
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

/// Check a unit's well-formedness and lower its bodies, each in a new fork of
/// `shared`; a typelib's well-formedness was checked with its source, and it has
/// no bodies
fn lower_unit(shared: &Arc<types::Shared>, tables: &elab::Tables<'_>, unit: UnitId) -> Lowered {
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
        &types::Database::fork(shared),
        tables,
        unit,
        &mut wellformed,
    );
    let db = types::Database::fork(shared);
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
    shared: &Arc<types::Shared>,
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
        let mut db = types::Database::fork(&settled.layer);
        let mut fresh = FxHashSet::default();
        for lowered in &mut lowered {
            let Some((ir, _)) = &lowered.lowered else {
                continue;
            };
            for region in &lowered.settled[lowered.gathered..] {
                let decl = ir.regions()[region.index].decl;
                let mut copies = types::Copies::default();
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
fn given(tables: &elab::Tables<'_>, db: &types::Shared) -> types::Settled {
    let mut members = types::Settled::default();
    for (index, shard) in tables.shards.iter().enumerate() {
        if shard.info.source.is_some() {
            continue;
        }
        members.extend(tables.given[index].iter().copied());
        // What a typelib couldn't write is unknown
        let base = tables.base(UnitId::from_index(index)).decls;
        for decl in (base..base + shard.decls.len()).map(types::DeclId::from_index) {
            if db.declaration(decl).source.decorated {
                members
                    .entry(decl)
                    .or_insert(types::SettledMember::Value(db.unknown()));
            }
        }
    }
    members
}

/// A layer over a unit's `layer` with the members `settled` copied into it
fn with_settled(layer: &Arc<types::Shared>, settled: &Settled) -> Arc<types::Shared> {
    let mut db = types::Database::fork(layer);
    let from = types::Database::fork(&settled.layer);
    let mut copies = types::Copies::default();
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
fn cycles(lowered: &[Lowered]) -> FxHashSet<types::DeclId> {
    let waits: FxHashMap<types::DeclId, types::DeclId> = lowered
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
        &types::Database::fork(&layer),
        tables,
        unit,
        &settled.cycles,
        &unquotable,
        &mut overrides,
    );
    unresolved.extend(elab::overrides(
        &types::Database::fork(&layer),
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
fn export_dot(ir: &cfg::Ir, db: &types::Database, info: &elab::UnitInfo) -> std::io::Result<()> {
    let Some(out) = crate::dot_path(info.path, "typeck.dot")? else {
        return Ok(());
    };
    ir.dot(db, &mut std::fs::File::create(&out)?)?;
    dolang_util::debug_eprintln!(topic: "dot", "Typing CFG DOT exported to: {}", out.display());
    Ok(())
}
