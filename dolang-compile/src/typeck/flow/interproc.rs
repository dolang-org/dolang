//! Interprocedural state: shared-variable accumulators, `do`-block signatures,
//! output templates/writes, ambient channels, and rigid-scope containment.

use std::ops::ControlFlow;

use rustc_hash::{FxHashMap, FxHashSet};

use super::{
    At, Flow, Problem,
    state::{CtxId, State},
};
use crate::{
    Mode,
    diag::Span,
    typeck::{
        cfg::{BlockId, FuncId, FuncKind, Origin, VarFlags, VarId},
        elab::Designated,
        solver::{Gas, Status, Widening},
        types::{Database, Function, Kind, Type, TypeId, UnitId},
    },
};

/// Cross-function accumulators, `do`-block signatures, templates, and expected
/// results for a flow run
pub(super) struct Interproc {
    /// The accumulator of each ivar, and of each result a non-local return gives
    /// a value, once a value joins it or a block reads it
    pub(super) accumulators: FxHashMap<VarId, Accumulator>,
    /// The `do` block outputs its writes infer, by signature variable
    pub(super) written: FxHashMap<VarId, Written>,
    /// What each `do` block's parameters and channels have been given
    pub(super) given: FxHashMap<VarId, Sources<TypeId>>,
    /// What's expected of each `do` block's result, by its result's signature
    /// variable
    pub(super) expected: FxHashMap<VarId, Expected>,
    /// The `do` block each signature variable is a parameter or channel of
    pub(super) signatures: FxHashMap<VarId, FuncId>,
    /// The `do` block each signature variable is the result of
    pub(super) result_funcs: FxHashMap<VarId, FuncId>,
    /// The `do` blocks whose values have waited for their parameters and
    /// channels outside a rule that types them: no rule types such a block, so
    /// nothing else gives them anything
    pub(super) awaited: FxHashSet<FuncId>,
}

/// The type a variable is read as by functions that don't cache it, which every
/// value that reaches them joins
pub(super) struct Accumulator {
    pub(super) ty: TypeId,
    widening: Widening,
    /// The blocks that read it, queued again when it grows
    readers: FxHashSet<(BlockId, CtxId)>,
}

/// What a `do` block's output is when the call it's passed to leaves the item
/// types of the sink it gives open, for the block's writes to infer them: the
/// sink, with a reference at depth 0 to slot `i` for the `i`th open item, and
/// each slot's kind. A call may expect other outputs of the block as well, as a
/// pipeline's stage that may be last is given both a pipe and the pipeline's
/// own output. Its body is then the union of them all, so a write has to fit
/// each, and `sink` is the union of those that are sinks with items left
/// unsolved, which share the slots: what's written goes to each.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Template {
    pub(super) body: TypeId,
    pub(super) sink: TypeId,
    pub(super) kinds: Vec<Kind>,
}

/// What a call gives a `do` block's output as a template
#[derive(Default)]
enum Templated {
    #[default]
    None,
    Some(Template),
    /// Calls gave it different ones, so its output is inferred as it would be
    /// without one
    Conflicting,
}

/// A `do` block's output that its writes infer (see [`Template`]), by its
/// signature variable
#[derive(Default)]
pub(super) struct Written {
    template: Templated,
    /// By slot, the join of what the block's steps wrote, `Never` until one
    /// does, with the spans of the calls that wrote it
    items: Vec<(TypeId, Vec<Span>)>,
    /// The blocks that read it, queued again when it changes
    readers: FxHashSet<(BlockId, CtxId)>,
}

/// The output a call passes its callee
#[derive(Clone, Debug)]
pub(super) enum Ambient {
    Closed(Option<TypeId>),
    /// The running `do` block's, which its calls infer the items of
    Open(Template),
}

/// What gives a `do` block's parameter or channel its type
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Source {
    /// The rule at a span, run in a block and context, that the block is
    /// passed to
    Rule(BlockId, CtxId, Span),
    /// Nothing: it's dynamic (see [`Flow::dynamic_signatures`])
    Dynamic,
}

/// Epoch-coalesced table of what each source last contributed for a signature
/// variable, with a churn counter bounding non-monotone updates.
pub(super) struct Sources<T> {
    /// What each source last contributed, with the epoch of the block run that
    /// contributed it
    entries: Vec<(Source, u64, T)>,
    /// How often the aggregate has churned (replaced or changed)
    churn: u32,
}

impl<T> Default for Sources<T> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            churn: 0,
        }
    }
}

impl<T: Copy + PartialEq> Sources<T> {
    /// How often an aggregate may churn before stopping replacement/change
    const LIMIT: u32 = 16;

    fn capped(&self) -> bool {
        self.churn >= Self::LIMIT
    }

    /// Record `value` from `source` at `epoch`. Contributions from the same
    /// source within the same epoch are coalesced with `same_epoch`. Returns
    /// whether the source's stored value changed.
    fn record(
        &mut self,
        source: Source,
        epoch: u64,
        value: T,
        same_epoch: impl FnOnce(T, T) -> T,
    ) -> bool {
        match self.entries.iter_mut().find(|(from, ..)| *from == source) {
            Some((_, at, old)) => {
                let new = match *at == epoch {
                    true => same_epoch(*old, value),
                    false => value,
                };
                *at = epoch;
                if *old == new {
                    return false;
                }
                *old = new;
                true
            }
            None => {
                self.entries.push((source, epoch, value));
                true
            }
        }
    }

    fn values(&self) -> impl Iterator<Item = T> + '_ {
        self.entries.iter().map(|&(.., value)| value)
    }
}

/// What the rules a `do` block is passed to expect of its result (see
/// [`Flow::expect_result`])
#[derive(Default)]
pub(super) struct Expected {
    sources: Sources<Option<TypeId>>,
    /// What all of them expect alike, if they do
    ty: Option<TypeId>,
}

impl Flow<'_, '_> {
    /// The declared result a function's result variable is checked against: a
    /// def's, or a `do` block's written one
    pub(super) fn result_annotation(&mut self, var: VarId, at: At) -> Option<TypeId> {
        let data = self.ir.var(var);
        if data.origin != Origin::Result {
            return None;
        }
        let func = self.ir.func(data.owner);
        if func
            .signature
            .as_ref()
            .is_some_and(|sig| sig.result.is_some())
        {
            return None;
        }
        let result = self.declared_at(data.owner, at)?.result;
        (result != self.db.unknown()).then_some(result)
    }

    /// What a function's result variable is expected to be: its declared result,
    /// or for a `do` block whose result is inferred, what the rules it's passed
    /// to expect alike (see [`Flow::expect_result`])
    pub(super) fn result_expectation(&mut self, var: VarId, at: At) -> Option<TypeId> {
        if let Some(result) = self.result_annotation(var, at) {
            return Some(result);
        }
        let data = self.ir.var(var);
        if data.origin != Origin::Result {
            return None;
        }
        let signature = self.ir.func(data.owner).signature.as_ref()?;
        self.interproc.expected.get(&signature.result?)?.ty
    }

    /// A function's declared type, a `do` block's with its omitted channels as
    /// their signature variables are joined at `at`
    pub(super) fn declared_at(&mut self, func: FuncId, at: At) -> Option<Function> {
        let declared = self.declared[func.index()].as_ref()?.clone();
        let ir = self.ir;
        let Some(signature) = &ir.func(func).signature else {
            return Some(declared);
        };
        let own: Vec<TypeId> = [signature.input, signature.output]
            .into_iter()
            .flatten()
            .map(|var| self.joined(var, at))
            .collect();
        Some(instantiate_block(self.db, &declared, &own))
    }

    /// The ambient channels a function's calls pass, when it declares them. A `do`
    /// block's omitted channels are inferred like its parameters, as what the
    /// calls it's passed to give them, which its block then depends on. A unit's
    /// top level has those of its mode (see [`Flow::top_channels`]).
    pub(super) fn channels(&mut self, at: At) -> (Option<TypeId>, Option<TypeId>) {
        let Some(declared) = self.declared_at(at.func, at) else {
            return match self.ir.func(at.func).kind {
                FuncKind::Module(unit) => self.top_channels(unit),
                _ => (None, None),
            };
        };
        let signature = self.ir.func(at.func).signature.as_ref();
        let (input, output) = signature.map_or((None, None), |sig| (sig.input, sig.output));
        let written = output.and_then(|var| Some((var, self.template(var, at)?)));
        let mut channel = |var: Option<VarId>, declared| match var {
            Some(var) => Some(self.joined(var, at)),
            None => declared,
        };
        let input = channel(input, declared.input);
        let output = match written {
            None => channel(output, declared.output),
            Some((var, template)) => {
                let written = self.written_items(var, at);
                let items: Vec<TypeId> = written.iter().map(|&(ty, _)| ty).collect();
                Some(self.db.instantiate(template.body, &items))
            }
        };
        (input, output)
    }

    /// A unit's top-level channels. A module has none, as `Value`: any strand may
    /// import it, and the runtime isolates its body. A script or REPL turn has the
    /// embedding's script channels, `strand.ScriptIn` and `strand.ScriptOut`,
    /// which are dynamic when nothing is nominated or `strand` isn't checked.
    fn top_channels(&self, unit: UnitId) -> (Option<TypeId>, Option<TypeId>) {
        let module = (self.tables.info(unit).source)
            .is_none_or(|source| matches!(source.mode, Mode::Module { .. }));
        if module {
            let top = Some(self.db.top());
            return (top, top);
        }
        let channel = |role| {
            let decl = self.designated(role)?;
            Some(self.db.intern(Type::Decl(decl)))
        };
        (
            channel(Designated::ScriptIn),
            channel(Designated::ScriptOut),
        )
    }

    /// The ambient channels a call passes: the caller's, or `Value` for each to
    /// a callee that runs without them. A `do` block's output whose writes
    /// infer its items is passed open.
    pub(super) fn passed_channels(&mut self, at: At, isolated: bool) -> (Option<TypeId>, Ambient) {
        if isolated {
            return (Some(self.db.top()), Ambient::Closed(Some(self.db.top())));
        }
        if let Some(template) = self.step_template(at) {
            return (self.channels(at).0, Ambient::Open(template));
        }
        let (input, output) = self.channels(at);
        (input, Ambient::Closed(output))
    }

    /// The template of the running `do` block's output, if its writes infer its
    /// items, making the block depend on it
    pub(super) fn step_template(&mut self, at: At) -> Option<Template> {
        let var = self.step_output(at)?;
        self.template(var, at)
    }

    /// The signature variable of the running `do` block's output, if its
    /// signature leaves that to the call it's passed to
    pub(super) fn step_output(&self, at: At) -> Option<VarId> {
        self.ir.func(at.func).signature.as_ref()?.output
    }

    /// Whether a signature variable is a `do` block's output
    pub(super) fn block_output(&self, var: VarId) -> bool {
        self.interproc.signatures.get(&var).is_some_and(|&func| {
            self.ir
                .func(func)
                .signature
                .as_ref()
                .is_some_and(|signature| signature.output == Some(var))
        })
    }

    /// The template a call gave a `do` block's output, by its signature
    /// variable, unless calls gave it different ones, making the block depend on
    /// it
    pub(super) fn template(&mut self, var: VarId, at: At) -> Option<Template> {
        let written = self.interproc.written.entry(var).or_default();
        written.readers.insert((at.block, at.ctx));
        match &written.template {
            Templated::Some(template) => Some(template.clone()),
            Templated::None | Templated::Conflicting => None,
        }
    }

    /// What a `do` block's writes gave each slot of its output's template, by
    /// its signature variable, making the block depend on it
    pub(super) fn written_items(&mut self, var: VarId, at: At) -> Vec<(TypeId, Vec<Span>)> {
        let written = self.interproc.written.entry(var).or_default();
        written.readers.insert((at.block, at.ctx));
        written.items.clone()
    }

    /// Join a template a call gives a `do` block's output into what calls gave
    /// it, queueing its readers if that changed
    pub(super) fn join_template(&mut self, var: VarId, template: Template) {
        if self.observing() {
            return;
        }
        let bottom = self.db.bottom();
        let written = self.interproc.written.entry(var).or_default();
        let joined = match &written.template {
            Templated::None => {
                written.items = vec![(bottom, Vec::new()); template.kinds.len()];
                Templated::Some(template)
            }
            Templated::Some(other) if *other == template => return,
            Templated::Some(_) => Templated::Conflicting,
            Templated::Conflicting => return,
        };
        trace!(
            "template of {}: {}",
            self.var_name(var),
            match &joined {
                Templated::Some(template) => self.trace_type(template.body),
                _ => "conflicting".into(),
            }
        );
        let written = self.interproc.written.get_mut(&var).expect("just entered");
        written.template = joined;
        let readers = written.readers.clone();
        for (block, ctx) in readers {
            self.enqueue(block, ctx);
        }
    }

    /// Join what a step of a `do` block wrote into each slot of its output's
    /// template, with the spans of the calls that wrote it, queueing its readers
    /// if that grew
    pub(super) fn join_written(&mut self, var: VarId, items: Vec<(TypeId, Vec<Span>)>) {
        if self.observing() {
            return;
        }
        let gas = Gas::default();
        let solver = self.solver(&gas);
        let Some(written) = self.interproc.written.get_mut(&var) else {
            return;
        };
        let mut grew = false;
        for ((joined, spans), (ty, written)) in written.items.iter_mut().zip(items) {
            let new = solver.lub(*joined, ty);
            if new != *joined {
                *joined = new;
                grew = true;
            }
            for span in written {
                if !spans.contains(&span) {
                    spans.push(span);
                }
            }
        }
        if !grew {
            return;
        }
        let readers = written.readers.clone();
        trace!("written into {}", self.var_name(var));
        for (block, ctx) in readers {
            self.enqueue(block, ctx);
        }
    }

    /// Join a value into an ivar's accumulator, widening once it has grown too
    /// often, and queue the blocks that read it
    pub(super) fn join(&mut self, var: VarId, ty: TypeId) {
        if self.observing() {
            return;
        }
        let gas = Gas::default();
        let solver = self.solver(&gas);
        let annotation = self.annotation(var);
        let accumulator = self.accumulator(var);
        let old = accumulator.ty;
        let joined = solver.lub(old, ty);
        let new = match (accumulator.widening.join(&solver, old, ty), annotation) {
            (widened, Some(annotation)) if widened != joined => annotation,
            (widened, _) => widened,
        };
        if new == old {
            return;
        }
        accumulator.ty = new;
        let readers = accumulator.readers.clone();
        trace!(
            "accumulate {}: {}",
            self.var_name(var),
            self.trace_type(new)
        );
        for (block, ctx) in readers {
            self.enqueue(block, ctx);
        }
    }

    /// A variable's accumulator, made bottom if it has none yet
    pub(super) fn accumulator(&mut self, var: VarId) -> &mut Accumulator {
        let bottom = self.db.bottom();
        self.interproc
            .accumulators
            .entry(var)
            .or_insert_with(|| Accumulator {
                ty: bottom,
                widening: Widening::default(),
                readers: FxHashSet::default(),
            })
    }

    /// Give a `do` block's parameter or channel what `source` concludes for it,
    /// in place of what it concluded before: a rule passes a block what it
    /// finds while the block's result isn't known, and again once it is, and
    /// only the last stands. The variable's type is the join of what each
    /// source last gave. If that's no longer above what it was, what the block
    /// found with the earlier type is forgotten, and it runs again from its
    /// entry. A variable replaced too often joins what it's given from then on,
    /// which widens.
    pub(super) fn give(&mut self, var: VarId, source: Source, ty: TypeId) {
        if self.observing() {
            return;
        }
        let epoch = self.worklist.epoch;
        let gas = Gas::default();
        let solver = self.solver(&gas);
        let given = self.interproc.given.entry(var).or_default();
        if given.capped() {
            return self.join(var, ty);
        }
        // What one run of a block gives it more than once, as each alternative
        // of a callee's union does, is joined
        if !given.record(source, epoch, ty, |old, ty| solver.lub(old, ty)) {
            return;
        }
        let bottom = self.db.bottom();
        let new = given
            .values()
            .fold(bottom, |joined, ty| solver.lub(joined, ty));
        let old = self.accumulator(var).ty;
        if new == old {
            return;
        }
        let grew = self.below(old, new);
        let accumulator = self.accumulator(var);
        accumulator.ty = new;
        let readers = accumulator.readers.clone();
        trace!(
            "{} {}: {}",
            if grew { "accumulate" } else { "replace" },
            self.var_name(var),
            self.trace_type(new)
        );
        if !grew {
            self.interproc.given.entry(var).or_default().churn += 1;
            if let Some(&block) = self.interproc.signatures.get(&var) {
                self.restart(block);
            }
        }
        for (block, ctx) in readers {
            self.enqueue(block, ctx);
        }
    }

    /// Have a `do` block's result, by its signature variable, be checked against
    /// what `source` expects of it, in place of what it expected before. The
    /// result is checked against what every source expects alike, or nothing if
    /// they differ. When that changes, what the block found is forgotten, its
    /// result included, and it runs again from its entry. One that changes too
    /// often is checked against nothing from then on.
    pub(super) fn expect_result(&mut self, var: VarId, source: Source, ty: Option<TypeId>) {
        if self.observing() {
            return;
        }
        let epoch = self.worklist.epoch;
        let expected = self.interproc.expected.entry(var).or_default();
        if expected.sources.capped() {
            return;
        }
        // What one run of a block expects more than once is expected only if
        // it's expected alike
        if !expected.sources.record(source, epoch, ty, |old, ty| {
            (old == ty).then_some(ty).flatten()
        }) {
            return;
        }
        let new = {
            let mut sources = expected.sources.values();
            let first = sources.next().flatten();
            first.filter(|&first| sources.all(|ty| ty == Some(first)))
        };
        if new == expected.ty {
            return;
        }
        expected.sources.churn += 1;
        let new = match expected.sources.capped() {
            true => None,
            false => new,
        };
        expected.ty = new;
        trace!(
            "expect {}: {}",
            self.var_name(var),
            new.map_or("nothing".into(), |ty| self.trace_type(ty))
        );
        let Some(&func) = self.interproc.result_funcs.get(&var) else {
            return;
        };
        let bottom = self.db.bottom();
        let accumulator = self.accumulator(var);
        accumulator.ty = bottom;
        accumulator.widening = Widening::default();
        let readers = accumulator.readers.clone();
        self.restart(func);
        for (block, ctx) in readers {
            self.enqueue(block, ctx);
        }
    }

    /// Whether `func` is a `do` block with a parameter or channel left to the
    /// calls it's passed to that's still bottom, other than an output its writes
    /// infer
    pub(super) fn awaits_signature(&self, func: FuncId) -> bool {
        let Some(signature) = &self.ir.func(func).signature else {
            return false;
        };
        let bottom = self.db.bottom();
        signature
            .params
            .iter()
            .copied()
            .chain([signature.input, signature.output])
            .flatten()
            .filter(|var| {
                !self
                    .interproc
                    .written
                    .get(var)
                    .is_some_and(|written| matches!(written.template, Templated::Some(_)))
            })
            .any(|var| {
                self.interproc
                    .accumulators
                    .get(&var)
                    .is_none_or(|accumulator| accumulator.ty == bottom)
            })
    }

    /// Make each parameter and channel of the given `do` blocks that's still
    /// bottom dynamic, saying whether there was one. In a sound body, each
    /// instead takes `Value`, as a def's omitted channel is seen there.
    pub(super) fn dynamic_signatures(&mut self, funcs: &[FuncId]) -> bool {
        let bottom = self.db.bottom();
        let unknown = match self.settings().sound_bodies() {
            true => self.db.top(),
            false => self.db.unknown(),
        };
        let [input, output] = [unknown; 2];
        let ir = self.ir;
        let vars: Vec<(VarId, TypeId)> = self
            .run
            .funcs
            .iter()
            .filter(|func| funcs.contains(func))
            .filter_map(|&id| ir.func(id).signature.as_ref())
            .flat_map(|signature| {
                signature
                    .params
                    .iter()
                    .map(|&var| (var, unknown))
                    .chain([(signature.input, input), (signature.output, output)])
                    .filter_map(|(var, ty)| Some((var?, ty)))
            })
            // An output its writes infer has no other source
            .filter(|(var, _)| {
                !self
                    .interproc
                    .written
                    .get(var)
                    .is_some_and(|written| matches!(written.template, Templated::Some(_)))
            })
            .filter(|(var, _)| {
                self.interproc
                    .accumulators
                    .get(var)
                    .is_none_or(|acc| acc.ty == bottom)
            })
            .collect();
        for &(var, ty) in &vars {
            trace!("no call gives {}", self.var_name(var));
            self.give(var, Source::Dynamic, ty);
        }
        !vars.is_empty()
    }

    /// A variable's joined type, without making a block depend on it
    pub(super) fn peek(&mut self, var: VarId) -> TypeId {
        self.accumulator(var).ty
    }

    /// A variable's joined type, making the block depend on it
    pub(super) fn joined(&mut self, var: VarId, at: At) -> TypeId {
        let accumulator = self.accumulator(var);
        accumulator.readers.insert((at.block, at.ctx));
        accumulator.ty
    }

    /// A variable escapes through a function being created: what its owner holds
    /// joins its accumulator, and every assignment after does too. A type that
    /// doesn't fit its annotation, such as one with a default's sentinel, joins
    /// with the annotation.
    pub(super) fn escape(&mut self, state: &State, var: VarId) {
        let ty = state.vars[self.slot(var)].ty;
        let ty = match self.annotation(var) {
            Some(annotation) if self.holds(ty, annotation) == Status::Contradicted => {
                self.lub(annotation, ty)
            }
            _ => ty,
        };
        self.join(var, ty);
    }

    /// Whether assigning a variable joins its accumulator: an ivar's assignment by
    /// another function, or by its owner where it may have escaped
    pub(super) fn publishes(&self, at: At, var: VarId) -> bool {
        let data = self.ir.var(var);
        data.flags.contains(VarFlags::INTERPROCEDURAL)
            && (data.owner != at.func || self.escaped(var))
    }

    /// Whether the running function, which owns a variable, reads it from its
    /// accumulator: it's exported, or volatile and may have escaped, so another
    /// function may have assigned it
    pub(super) fn reads_through(&self, var: VarId) -> bool {
        let flags = self.ir.var(var).flags;
        flags.contains(VarFlags::EXPORTED)
            || (flags.contains(VarFlags::VOLATILE) && self.escaped(var))
    }

    /// Whether a variable the running function owns may have escaped at the
    /// running step: an exported variable or a `do` block's signature always may
    pub(super) fn escaped(&self, var: VarId) -> bool {
        let data = self.ir.var(var);
        data.flags.contains(VarFlags::EXPORTED)
            || data.origin == Origin::Signature
            || self.step.escaped[self.slot(var)]
    }

    /// A value a function gives a variable of an enclosing one, if its type
    /// holds only binders that function declares or is lifted over. Any other is
    /// a binder of a function between them, which means nothing outside it: the
    /// value is reported and is dynamic there. A `do` block's result is exempt,
    /// since it's only read as the result of the block's type, which is generic
    /// over the binders the block writes.
    pub(super) fn contained(&mut self, at: At, var: VarId, ty: TypeId, span: Span) -> TypeId {
        let (db, ir, tables) = (self.db, self.ir, self.tables);
        let owner = ir.var(var).owner;
        let signature = ir.func(at.func).signature.as_ref();
        if owner == at.func || signature.is_some_and(|signature| signature.result == Some(var)) {
            return ty;
        }
        let mut scope = None;
        let escaped = db.walk(ty, |id, _| {
            if !matches!(db.ty(id), Type::Rigid { .. }) {
                return ControlFlow::Continue(());
            }
            let scope = scope.get_or_insert_with(|| match ir.func(owner).kind.scope() {
                Some(decl) => tables.group_rigids(db, (decl, tables.primary_sig(decl))),
                None => Vec::new(),
            });
            match scope.contains(&id) {
                true => ControlFlow::Continue(()),
                false => ControlFlow::Break(id),
            }
        });
        let ControlFlow::Break(binder) = escaped else {
            return ty;
        };
        let found = self.subject(ty);
        let binder = (binder != ty).then(|| self.subject(binder));
        self.problem(Problem::Escaped {
            span,
            found,
            binder,
        });
        db.unknown()
    }
}

/// A `do` block's declared type with `own`, a type for each channel it omits,
/// in place of its references to them. A function type its signature writes
/// without a channel shares the block's.
///
/// The block isn't generic over a channel even when nothing at a use
/// constrains it: generalizing that one is #743's.
pub(super) fn instantiate_block(db: &Database, declared: &Function, own: &[TypeId]) -> Function {
    if own.is_empty() {
        return declared.clone();
    }
    let instantiate = |ty| db.instantiate(ty, own);
    Function {
        params: instantiate(declared.params),
        result: instantiate(declared.result),
        input: declared.input.map(instantiate),
        output: declared.output.map(instantiate),
        diverges: declared.diverges,
    }
}
