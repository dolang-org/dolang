//! Well-formedness of the sealed database's declarations.
//!
//! Every check is local: it holds the binders of the declaration it is written in
//! as rigids, assuming only their bounds, and every application of a declaration
//! is checked against that declaration's bounds. So if every check passes, every
//! assumption is backed by one, and an invalid database can never validate
//! whatever order the checks run in. No verdict is cached or fed into another
//! check. A check the solver can't decide doesn't pass: it is returned as
//! unresolved. A recovery stand-in is `Unknown`, so checks through it pass, but
//! its site was already diagnosed.
//!
//! Written types are checked where they are written, to point diagnostics at the
//! offending application: each type argument, including defaults and variadic
//! items, against its binder's bound; each function type's parameters for symbol
//! keys, except within a `Phantom` argument, which only marks variance; a checked
//! cast's type for a name that brings in `Unknown`, which only `!@` can assert. An
//! ambient channel may be any type, except that a getter's or setter's must admit
//! `Value`, since it runs with none wherever its field is accessed; reading or
//! writing a channel is checked where that happens. A declaration's own signature
//! and binder defaults are checked as declared: each rest's schema against its
//! lanes, which leaves no other way for a signature to admit a key that isn't a
//! symbol. Recursion among transparent aliases must be contractive and regular.

use std::borrow::Cow;

use dolang_util::sort::SortDyn;

use rustc_hash::{FxHashMap, FxHashSet};

use super::{
    AccessorChannel, BadRecursion, BinderRef, BoundLanes, BoundViolation, DeclNode, Designated,
    Diag, DynamicCast, Fill, Head, KeyedPatternPacks, NegativeCount, NotAClass, ParameterKeys,
    QuantifiedArgument, Referent, RestLanes, Role, SettledCycle, SettledValue, Tables, UnitDiag,
    UnquotableResult, interface,
    quote::Unquotable,
    sig::{self, Form},
    surface::{
        Class, Interned, ParamKind, Quantifier, Ref, TypeExpr, TypeKey, TypeParam, TypeQuant,
    },
};
use crate::{
    RestKind,
    diag::Span,
    typeck::{
        report::Report,
        settings::Level,
        solver::{EnvironmentId, Gas, Issue, Provenance, Residual, Solver, Status},
        r#type::{
            Argument, Binder, Binding, BoundRef, Collection, Database, DeclId, DeclKind, Element,
            Function, Intrinsic, Kind, Literal, Multiplicity, Names, Rest, SchemaItem,
            SettledMember, Style, Type, TypeId, UnionMember, UnitId, UnitSpan,
        },
    },
};

/// A check the solver could not decide, so it did not pass
pub(crate) struct Unresolved {
    pub(crate) span: UnitSpan,
    pub(crate) residual: Residual,
}

/// Check the well-formedness of `unit`'s declarations and written types.
/// Violations are diagnosed; undecided checks are returned.
pub(crate) fn wellformed(
    db: &Database,
    tables: &Tables<'_>,
    unit: UnitId,
    diags: &mut Vec<UnitDiag>,
) -> Vec<Unresolved> {
    let mut check = Check {
        db,
        tables,
        diags,
        unresolved: Vec::new(),
    };
    for (_, site) in tables.unit_sites(unit) {
        if matches!(site.role, Role::Pattern) {
            continue;
        }
        let scope = site.group().map(|key| check.declaration(key));
        let mark = check.diags.len();
        check.ty(site.unit, scope, &site.ty, false);
        if let Role::CaseResult(quantifier) = site.role {
            super::under_alternative(tables, quantifier, check.diags, mark);
        }
        if site.role == Role::Cast
            && let Some(span) = tables.written_unknown(&site.ty)
        {
            let at = UnitSpan {
                unit: site.unit,
                span,
            };
            check.report(Verdict::Fails, at, DynamicCast(span));
        }
    }
    for id in tables.unit_decl_ids(unit) {
        for sig in 0..tables.sig_count(id) {
            check.signature(id, sig);
        }
    }
    check.unresolved
}

/// Check what a unit's decorated methods settled to, once their members are
/// settled: each must be a function, since a class installs nothing else, as
/// must an overloaded def's implementation, which its overloads describe, and
/// each channel a decorated getter's or setter's function writes must admit
/// `Value`, as a written accessor's must. One that settled to what's unknown
/// passes. A decorated method, or an export whose decorators settling finds
/// ([`sig::settles`]), that didn't settle is diagnosed if it's in `cycles`, its
/// region blocked on its own declaration; otherwise, in a strict unit, it's
/// undecided, since its value is of unknown type. One in `unquotable`, a public
/// declaration whose decorators gave what no typelib can write, is diagnosed at
/// its first decorator.
pub(crate) fn settled_members(
    db: &Database,
    tables: &Tables<'_>,
    unit: UnitId,
    cycles: &FxHashSet<DeclId>,
    unquotable: &FxHashMap<DeclId, (Span, Unquotable)>,
    diags: &mut Vec<UnitDiag>,
) -> Vec<Unresolved> {
    let report = tables.info(unit).settings.undecided() != Level::Quiet;
    let mut check = Check {
        db,
        tables,
        diags,
        unresolved: Vec::new(),
    };
    for id in tables.unit_decl_ids(unit) {
        let (what, accessor) = match tables.surface(id) {
            DeclNode::Methods(methods) => {
                let primary = methods
                    .iter()
                    .find(|method| !method.overload)
                    .unwrap_or(&methods[0]);
                match sig::method_form(tables, primary) {
                    Form::Getter { decorated: true } => ("getter", Some(false)),
                    Form::Setter { decorated: true } => ("setter", Some(true)),
                    Form::Decorated => ("method", None),
                    Form::Plain | Form::Getter { .. } | Form::Setter { .. } => continue,
                }
            }
            DeclNode::Defs(_) if sig::settles(tables, id) => ("def", None),
            DeclNode::Class(_) if sig::settles(tables, id) => ("class", None),
            _ => continue,
        };
        let span = db.declaration(id).source.span;
        let Some(settled) = db.settled(id) else {
            // Its value is of unknown type
            if cycles.contains(&id) {
                let diag = SettledCycle {
                    span: span.span,
                    what,
                };
                check.report(Verdict::Fails, span, diag);
            } else if report {
                let residual = Residual::Unsupported("decorators that don't settle");
                check.unresolved.push(Unresolved { span, residual });
            }
            continue;
        };
        // What a typelib can't write is unknown, whatever it is
        if let Some(&(decorator, why)) = unquotable.get(&id) {
            let why = match why {
                Unquotable::Form(form) => Ok(form),
                Unquotable::Private(private) => {
                    let declaration = tables.decl(private);
                    let name = declaration
                        .name
                        .map_or("", |name| tables.name(declaration.unit, name));
                    Err((interface::kind_word(declaration.kind), name.to_owned()))
                }
            };
            let diag = UnquotableResult {
                span: decorator,
                what,
                why,
            };
            let span = UnitSpan {
                unit,
                span: decorator,
            };
            check.report(Verdict::Fails, span, diag);
            continue;
        }
        let ty = match settled {
            // An export's value may be anything
            SettledMember::Declared(_) => continue,
            SettledMember::Method(ty) => ty,
            // What's unknown may be a function
            SettledMember::Value(ty) if matches!(db.ty(ty), Type::Unknown(_)) => continue,
            SettledMember::Value(_) => {
                let diag = SettledValue {
                    span: span.span,
                    what,
                };
                check.report(Verdict::Fails, span, diag);
                continue;
            }
        };
        // Its channels may name its own binders, which a check can't hold
        let (Some(setter), Type::Function(function)) = (accessor, db.ty(ty)) else {
            continue;
        };
        let class = tables.decl(id).outer.map(|(class, _)| class);
        let channels = [(true, function.input), (false, function.output)];
        for (input, channel) in channels {
            let Some(channel) = channel else {
                continue;
            };
            let verdict = check.relate(class, db.top(), channel);
            let diag = AccessorChannel {
                span: span.span,
                setter,
                input,
            };
            check.report(verdict, span, diag);
        }
    }
    check.unresolved
}

/// Check that recursion among every unit's transparent aliases is contractive and
/// regular. A cycle may cross units, so this is checked over them all at once.
/// An alias with a rejected reference stands for the dynamic type or schema
/// afterward, so that exposing it can't revisit it.
pub(crate) fn recursion(
    db: &mut Database,
    tables: &Tables<'_>,
    diags: &mut Vec<UnitDiag>,
) -> Vec<Unresolved> {
    let mut check = Check {
        db,
        tables,
        diags,
        unresolved: Vec::new(),
    };
    let rejected = check.recursion();
    let unresolved = check.unresolved;
    for id in rejected {
        let declaration = db.declaration(id);
        let unknown = db.unknown_of(declaration.source.result_kind);
        let ty = match db.ty(declaration.ty) {
            Type::Quantified { binders, .. } => db.intern(Type::Quantified {
                binders: binders.clone(),
                body: unknown,
            }),
            _ => unknown,
        };
        db.retype(id, ty);
    }
    unresolved
}

/// Whether a check held
enum Verdict {
    Holds,
    Fails,
    Undecided(Residual),
}

struct Check<'a, 'u> {
    db: &'a Database,
    tables: &'a Tables<'u>,
    diags: &'a mut Vec<UnitDiag>,
    unresolved: Vec<Unresolved>,
}

impl Check<'_, '_> {
    /// The database declaration of a declaration signature
    fn declaration(&self, key: (DeclId, usize)) -> DeclId {
        self.tables
            .sig_decl(key)
            .expect("every signature is declared")
    }

    /// Relate two types interpreted in `scope`'s group, holding its binders rigid,
    /// with a solver of its own
    fn relate(&self, scope: Option<DeclId>, actual: TypeId, expected: TypeId) -> Verdict {
        let gas = Gas::default();
        let mut solver = Solver::new(self.db, &gas);
        #[cfg(feature = "debug")]
        {
            solver.named(self.tables, crate::typeck::r#type::Style::Full);
        }
        let environment = self.environment(&mut solver, scope);
        solver.constrain(
            solver.view(actual, environment),
            solver.view(expected, environment),
            Provenance::default(),
        );
        let outcome = solver.solve().remove(0);
        match outcome.status {
            Status::Proven => Verdict::Holds,
            Status::Contradicted => Verdict::Fails,
            Status::Unresolved => Verdict::Undecided(
                outcome
                    .diagnostics
                    .iter()
                    .find_map(|diagnostic| match diagnostic.issue {
                        Issue::Residual(residual) => Some(residual),
                        Issue::Contradiction(_) => None,
                    })
                    .unwrap_or(Residual::Unsupported("no reason recorded")),
            ),
        }
    }

    /// The environment types interpreted in `scope`'s group are checked in: its
    /// binders as rigids, or a quantified type's as skolems inside the group it is
    /// written in
    fn environment(&self, solver: &mut Solver<'_>, scope: Option<DeclId>) -> EnvironmentId {
        let Some(decl) = scope else {
            return solver.empty_environment();
        };
        if let Some(quantifier) = self.tables.try_decl(decl)
            && let Some(DeclNode::Quantifier(node)) = quantifier.surface()
        {
            let outer = quantifier.outer.map(|key| self.declaration(key));
            let parent = self.environment(solver, outer);
            return match node.interned.get() {
                Some(ty) => solver.skolem_environment(parent, ty),
                None => parent,
            };
        }
        solver.rigid_environment(decl)
    }

    /// Whether a type argument is a quantified function type, directly, as a union
    /// member, or through transparent aliases
    fn quantified(&self, ty: TypeId) -> bool {
        let mut ty = ty;
        let mut seen = FxHashSet::default();
        while seen.insert(ty) {
            ty = match self.db.ty(ty) {
                Type::Quantified { binders, body } => {
                    return !binders.is_empty() && matches!(self.db.ty(*body), Type::Function(_));
                }
                Type::Union(members) => {
                    return members.iter().any(|member| match member {
                        UnionMember::Type(member) => self.quantified(*member),
                        _ => false,
                    });
                }
                Type::Decl(decl) => {
                    let declaration = self.db.declaration(*decl);
                    if declaration.source.kind != DeclKind::Alias || !declaration.binders.is_empty()
                    {
                        return false;
                    }
                    declaration.ty
                }
                Type::Apply { base, .. } => {
                    let Type::Decl(decl) = *self.db.ty(*base) else {
                        return false;
                    };
                    let declaration = self.db.declaration(decl);
                    if declaration.source.kind != DeclKind::Alias {
                        return false;
                    }
                    match self.db.ty(declaration.ty) {
                        Type::Quantified { body, .. } => *body,
                        _ => declaration.ty,
                    }
                }
                _ => return false,
            };
        }
        false
    }

    /// Diagnose each quantified function type written directly among a collection
    /// type's items, which are its type argument
    fn items(&mut self, unit: UnitId, params: &[TypeParam]) {
        for ty in params.iter().flat_map(TypeParam::tys) {
            self.argument(unit, ty);
        }
    }

    /// Check that each keyed `...` pattern among `params` maps over packs of only
    /// positional items, since its key replaces theirs, whether the pack is named
    /// in the key or the value
    fn mappings(&mut self, unit: UnitId, scope: Option<DeclId>, params: &[TypeParam]) {
        for param in params {
            let TypeParam::Key {
                quant: Some(TypeQuant::Include),
                key: TypeKey::Type(key),
                mapping,
                ..
            } = param
            else {
                continue;
            };
            let Some(mapping) = mapping.get().and_then(|ty| self.db.mapping(ty)) else {
                continue;
            };
            let span = UnitSpan {
                unit,
                span: key.span(),
            };
            let shape = self.db.rest_shape(Rest::Positional);
            for &pack in mapping.packs.iter() {
                let verdict = self.relate(scope, pack, shape);
                let failed = matches!(verdict, Verdict::Fails);
                self.report(verdict, span, KeyedPatternPacks(span.span));
                if failed {
                    break;
                }
            }
        }
    }

    /// Whether `ty` is a keyed `...` pattern that [`Self::mappings`] rejects: one
    /// that maps over a pack that may have keyed items. It's reported there, so
    /// nothing else is checked of it.
    fn rejected_mapping(&self, scope: Option<DeclId>, ty: TypeId) -> bool {
        let Some(mapping) = self.db.mapping(ty) else {
            return false;
        };
        if mapping.key.is_none() {
            return false;
        }
        let shape = self.db.rest_shape(Rest::Positional);
        mapping
            .packs
            .iter()
            .any(|&pack| matches!(self.relate(scope, pack, shape), Verdict::Fails))
    }

    /// Diagnose a quantified function type written as a type argument, directly or
    /// as a union member
    fn argument(&mut self, unit: UnitId, ty: &TypeExpr) {
        match ty.ungrouped() {
            TypeExpr::Quantified { span, .. } => {
                let span = UnitSpan { unit, span: *span };
                self.report(Verdict::Fails, span, QuantifiedArgument(span.span));
            }
            TypeExpr::Union { members, .. } => {
                for member in members {
                    self.argument(unit, member);
                }
            }
            _ => {}
        }
    }

    /// Whether `Meta` or `Impl` may be written of a type: a class's application,
    /// a binder, or the dynamic type
    fn class_or_binder(&self, ty: TypeId) -> bool {
        let base = match *self.db.ty(ty) {
            Type::Apply { base, .. } => base,
            _ => ty,
        };
        match *self.db.ty(base) {
            Type::Decl(decl) => self.db.declaration(decl).source.kind == DeclKind::Class,
            Type::Rigid { .. } | Type::Bound { .. } | Type::Unknown(_) => true,
            _ => false,
        }
    }

    /// Diagnose a failed check, or record an undecided one
    fn report(&mut self, verdict: Verdict, span: UnitSpan, diag: impl Report + Send + 'static) {
        #[cfg(feature = "debug")]
        if !matches!(verdict, Verdict::Holds) {
            let mut message = String::new();
            let _ = diag.message(&mut message);
            let location = self.tables.locate(span.unit, span.span);
            match verdict {
                Verdict::Undecided(residual) => dolang_util::debug_eprintln!(
                    topic: "typeck.wf",
                    "{location}: undecided ({residual:?}): {message}"
                ),
                _ => {
                    dolang_util::debug_eprintln!(topic: "typeck.wf", "{location}: fails: {message}")
                }
            }
        }
        match verdict {
            Verdict::Holds => {}
            Verdict::Fails => self.diags.push((span.unit, Diag::new(diag))),
            Verdict::Undecided(residual) => self.unresolved.push(Unresolved { span, residual }),
        }
    }

    /// Check a written type and everything written within it
    fn ty(&mut self, unit: UnitId, scope: Option<DeclId>, ty: &TypeExpr, phantom: bool) {
        match ty {
            TypeExpr::Name { .. } | TypeExpr::Const { .. } | TypeExpr::Error { .. } => {}
            TypeExpr::Group { ty, .. } => self.ty(unit, scope, ty, phantom),
            // Its function is checked in its own group
            TypeExpr::Quantified { decl, func, .. } => {
                let scope = Some(self.declaration((*decl, 0)));
                self.ty(unit, scope, func, phantom);
            }
            TypeExpr::Union { members, .. } => {
                for member in members {
                    self.ty(unit, scope, member, phantom);
                }
            }
            // A schema may be a parameter list's
            TypeExpr::Schema { params, .. } => {
                self.mappings(unit, scope, params);
                for ty in params.iter().flat_map(TypeParam::tys) {
                    self.ty(unit, scope, ty, phantom);
                }
            }
            // The designated classes these forms stand for bound nothing
            TypeExpr::Tuple { params, .. } | TypeExpr::Pack { params, .. } => {
                self.items(unit, params);
                self.mappings(unit, scope, params);
                for ty in params.iter().flat_map(TypeParam::tys) {
                    self.ty(unit, scope, ty, phantom);
                }
            }
            TypeExpr::App { args, interned, .. } => {
                // Interning keeps a negative constant count as written
                if let Some(id) = interned.get()
                    && let Type::Repeat { count, .. } = *self.db.ty(id)
                    && let Some(&Literal::Int(..0)) = self.db.literal(count)
                {
                    let at = args.get(1).map_or(ty.span(), TypeParam::span);
                    self.report(
                        Verdict::Fails,
                        UnitSpan { unit, span: at },
                        NegativeCount(at),
                    );
                }
                let phantom = self.application(unit, scope, ty.span(), interned, args) || phantom;
                self.mappings(unit, scope, args);
                for ty in args.iter().flat_map(TypeParam::tys) {
                    self.ty(unit, scope, ty, phantom);
                }
            }
            TypeExpr::Func {
                params,
                input,
                output,
                ret,
                ..
            } => {
                self.function(unit, scope, ty, phantom);
                self.mappings(unit, scope, params);
                for ty in params.iter().flat_map(TypeParam::tys) {
                    self.ty(unit, scope, ty, phantom);
                }
                for ty in [input, output].into_iter().flatten() {
                    self.ty(unit, scope, ty, phantom);
                }
                self.ty(unit, scope, ret, phantom);
            }
        }
    }

    /// Check each argument of the application written at `span`, interned as
    /// `interned`, against its binder's bound. Whether the base is `Phantom`, whose
    /// arguments only mark variance.
    fn application(
        &mut self,
        unit: UnitId,
        scope: Option<DeclId>,
        span: Span,
        interned: &Interned,
        written: &[TypeParam],
    ) -> bool {
        let span = UnitSpan { unit, span };
        let Some(id) = interned.get() else {
            return false;
        };
        let Type::Apply { base, args, .. } = self.db.ty(id) else {
            return false;
        };
        let Type::Decl(decl) = *self.db.ty(*base) else {
            return false;
        };
        // `Phantom` marks variance with any types or schemas, so its pack has no
        // shape to satisfy
        if self.tables.designated.get(&decl) == Some(&Designated::Phantom) {
            return true;
        }
        // An application of `Meta` or `Impl` to a class is its metatype or
        // implementation, which isn't this application. A binder's is checked
        // where the binder is solved, which only a class's object fits.
        let former = match self.tables.designated.get(&decl) {
            Some(Designated::Intrinsic(Intrinsic::Meta)) => Some("Meta"),
            Some(Designated::Intrinsic(Intrinsic::Impl)) => Some("Impl"),
            _ => None,
        };
        if let Some(former) = former
            && let [Argument::Positional(argument)] = args[..]
            && !self.class_or_binder(argument)
        {
            let at = written.first().map_or(span, |arg| UnitSpan {
                unit,
                span: arg.span(),
            });
            self.report(
                Verdict::Fails,
                at,
                NotAClass {
                    span: at.span,
                    former,
                },
            );
            return false;
        }
        // Where arguments after an expansion go is not known
        let Some(args) = args
            .iter()
            .map(|arg| match *arg {
                Argument::Positional(ty) => Some(ty),
                Argument::Keyword(..) | Argument::Expand(_) => None,
            })
            .collect::<Option<Vec<_>>>()
        else {
            self.unresolved.push(Unresolved {
                span,
                residual: Residual::GenericArguments,
            });
            return false;
        };
        let declaration = self.db.declaration(decl);
        let Type::Quantified { binders, .. } = self.db.ty(declaration.ty) else {
            return false;
        };
        let lifted = self.tables.lifted(decl).map_or(0, |lifted| lifted.len());
        let fills = self.tables.fill(unit, decl, written);
        // The written arguments filling a slot, or else the whole application
        let at = |slot: usize| {
            let at = slot.checked_sub(lifted).and_then(|slot| {
                fills
                    .iter()
                    .zip(written)
                    .filter(|(fill, _)| {
                        matches!(fill, Fill::Binder(s) | Fill::Item(s) | Fill::Expand(Some(s)) if *s == slot)
                    })
                    .map(|(_, arg)| arg.span())
                    .reduce(|first, last| self.tables.info(unit).join(first, last))
            });
            at.map_or(span, |span| UnitSpan { unit, span })
        };
        let spans: Vec<UnitSpan> = (0..args.len()).map(at).collect();
        for (&arg, &at) in args.iter().zip(&spans) {
            if self.quantified(arg) {
                self.report(Verdict::Fails, at, QuantifiedArgument(at.span));
            }
        }
        for (slot, binder) in binders.iter().enumerate() {
            let Some(bound) = self.db.binder_bound(binder, &args) else {
                continue;
            };
            if self.rejected_mapping(scope, args[slot]) {
                continue;
            }
            // A bound that doesn't limit the argument to the binder's sigil
            // leaves that to the sigil's shape, which is then asked first
            let shape = self.db.sigil_shape(binder, slot as u16);
            let verdict = match shape.map(|shape| self.relate(scope, args[slot], shape)) {
                Some(verdict @ (Verdict::Fails | Verdict::Undecided(_))) => verdict,
                _ => self.relate(scope, args[slot], bound),
            };
            let at = spans[slot];
            let binder = self.binder(unit, decl, slot, binder);
            self.report(
                verdict,
                at,
                BoundViolation {
                    span: at.span,
                    binder,
                    default: false,
                },
            );
        }
        false
    }

    /// A binder with its bound, such as `T @ Num` or `*Ts @ {*Value}`, as the
    /// database declares it, alike for a declaration with source and a
    /// typelib's. For readability, declarations are named as `unit` would name
    /// them where that is bare, and a variadic binder's bound of each item as
    /// the item.
    fn binder(&self, unit: UnitId, decl: DeclId, slot: usize, binder: &Binder) -> String {
        let db = self.db;
        let declared = &db.declaration(decl).binders;
        let sigil = match binder.binding {
            Binding::Positional | Binding::Implicit => "",
            Binding::Keyword(_) => ":",
            Binding::Rest(Rest::Positional) => "*",
            Binding::Rest(Rest::Keyed) => "**",
            Binding::Rest(Rest::All) => "...",
        };
        let bound = match (binder.bound, binder.binding) {
            (Some(bound), binding) => {
                let bound = match binding {
                    Binding::Rest(rest) => each_item(db, rest, bound).unwrap_or(bound),
                    _ => bound,
                };
                // The bound is interpreted in the declaration's group
                let names: Vec<String> = (declared.iter())
                    .map(|binder| db.symbol(binder.name).to_owned())
                    .collect();
                let spelled = Spelled {
                    db,
                    tables: self.tables,
                    unit,
                };
                db.render_in(bound, &names, &spelled, Style::Reader)
            }
            (None, Binding::Rest(Rest::Positional)) => "{*Value}".to_owned(),
            // A variadic binder's keys are symbols
            (None, Binding::Rest(Rest::Keyed)) => "{*(Sym): Value}".to_owned(),
            (None, _) => "{*, *(Sym): Value}".to_owned(),
        };
        format!("{sigil}{} @ {bound}", db.symbol(declared[slot].name))
    }

    /// Check a written function type's parameter keys and channels
    fn function(&mut self, unit: UnitId, scope: Option<DeclId>, ty: &TypeExpr, phantom: bool) {
        let span = UnitSpan {
            unit,
            span: ty.span(),
        };
        let TypeExpr::Func { interned, .. } = ty else {
            return;
        };
        let Some(id) = interned.get() else {
            return;
        };
        let Type::Function(function) = self.db.ty(id) else {
            return;
        };
        if !phantom {
            let verdict = self.relate(scope, function.params, self.db.rest_shape(Rest::All));
            self.report(verdict, span, ParameterKeys(span.span));
        }
    }

    /// Check a declaration signature as declared: its binders' bounds and
    /// defaults, and a def's or method's rests and written channels
    fn signature(&mut self, id: DeclId, sig: usize) {
        let decl = self.declaration((id, sig));
        if let Some(DeclNode::Class(class)) = self.tables.decl(id).surface() {
            self.supertypes(id, decl, class);
        }
        if let Some(DeclNode::Quantifier(quantifier)) = self.tables.decl(id).surface() {
            return self.quantifier(id, decl, quantifier);
        }
        let declaration = self.db.declaration(decl);
        // An alias without binders may be of a quantified type
        let (false, Type::Quantified { binders, body }) =
            (declaration.binders.is_empty(), self.db.ty(declaration.ty))
        else {
            return self.function_signature(id, sig, decl, declaration.ty);
        };
        for (slot, binder) in binders.iter().enumerate() {
            let source = &declaration.binders[slot];
            if let Some(span) = source.bound {
                self.bound_lanes(decl, binder, span);
            }
            let (Some(default), Some(span)) = (binder.default, source.default) else {
                continue;
            };
            // Both are interpreted in the group, so they relate under its rigids as written
            let bound = match (binder.bound, binder.binding) {
                (Some(bound), _) => bound,
                (None, Binding::Rest(rest)) => self.db.rest_shape(rest),
                (None, _) => continue,
            };
            let verdict = self.relate(Some(decl), default, bound);
            let unit = self.tables.decl(id).unit;
            let binder = self.binder(unit, decl, slot, binder);
            self.report(
                verdict,
                span,
                BoundViolation {
                    span: span.span,
                    binder,
                    default: true,
                },
            );
        }
        self.function_signature(id, sig, decl, *body);
    }

    /// Check the binders of a quantified type or a family's case, which its type
    /// holds: its declaration is only the group its sites are checked in
    fn quantifier(&mut self, id: DeclId, decl: DeclId, quantifier: &Quantifier) {
        let tables = self.tables;
        let unit = tables.decl(id).unit;
        let Some(Type::Quantified { binders, .. }) =
            quantifier.interned.get().map(|ty| self.db.ty(ty))
        else {
            return;
        };
        for (binder, written) in binders.iter().zip(&quantifier.binders) {
            if let Some(bound) = written.bound {
                let span = tables.site_ty(bound).span();
                self.bound_lanes(decl, binder, UnitSpan { unit, span });
            }
        }
    }

    /// Check that a rest binder's written bound admits only the items its sigil
    /// takes: positional for `*`, keyed by symbols for `**`, and either for
    /// `...`. Both are interpreted in `decl`'s group.
    fn bound_lanes(&mut self, decl: DeclId, binder: &Binder, span: UnitSpan) {
        let (Binding::Rest(rest), Some(bound)) = (binder.binding, binder.bound) else {
            return;
        };
        let verdict = self.relate(Some(decl), bound, self.db.rest_shape(rest));
        self.report(verdict, span, BoundLanes(span.span, rest));
    }

    /// Check a class's supertypes, which are applications with no type expression
    /// of their own
    fn supertypes(&mut self, id: DeclId, decl: DeclId, class: &Class) {
        let unit = self.tables.decl(id).unit;
        for super_ref in &class.supers {
            let span = super_ref.head.span;
            let phantom =
                self.application(unit, Some(decl), span, &super_ref.interned, &super_ref.args);
            for ty in super_ref.args.iter().flat_map(TypeParam::tys) {
                self.ty(unit, Some(decl), ty, phantom);
            }
        }
    }

    fn function_signature(&mut self, id: DeclId, sig: usize, decl: DeclId, body: TypeId) {
        if let Some(DeclNode::Class(_) | DeclNode::Alias(_)) = self.tables.decl(id).surface() {
            return;
        }
        let Type::Function(function) = self.db.ty(body) else {
            return;
        };
        self.rest_lanes(id, sig, decl);
        self.accessor_channels(id, sig, decl, function);
    }

    /// Check that each rest annotated with a schema or pattern takes only the
    /// items of its lanes: positional for `*`, keyed by symbols for `**`, and
    /// either for `...`. Every other parameter is positional or has a symbol key.
    /// A mapping keeps each item's lane and key, so a pattern's expansion does
    /// exactly when every pack it maps over does.
    fn rest_lanes(&mut self, id: DeclId, sig: usize, decl: DeclId) {
        let tables = self.tables;
        let unit = tables.decl(id).unit;
        for param in &tables.surface(id).signature(sig).params {
            let (ParamKind::Rest { kind, pattern }, Some(annot)) = (&param.kind, param.annot)
            else {
                continue;
            };
            let lanes = match kind {
                RestKind::Pos => Rest::Positional,
                RestKind::Key => Rest::Keyed,
                RestKind::Mixed => Rest::All,
            };
            let site = tables.site(annot);
            let Some(ty) = site.interned.get() else {
                continue;
            };
            if self.rejected_mapping(Some(decl), ty) {
                continue;
            }
            let schemas = match (*pattern, self.db.mapping(ty)) {
                (true, Some(mapping)) => mapping.packs.to_vec(),
                (true, None) => continue,
                (false, _) if self.db.kind(ty) == Kind::Schema => vec![ty],
                (false, _) => continue,
            };
            let shape = self.db.rest_shape(lanes);
            let span = UnitSpan {
                unit,
                span: site.ty.span(),
            };
            for schema in schemas {
                let verdict = self.relate(Some(decl), schema, shape);
                let diag = RestLanes {
                    span: span.span,
                    kind: *kind,
                    pattern: *pattern,
                };
                self.report(verdict, span, diag);
            }
        }
    }

    /// A getter or setter runs wherever its field is accessed, with no input and
    /// its output discarded, so each channel it writes must admit `Value`. One it
    /// omits is its caller's, whatever that is.
    fn accessor_channels(&mut self, id: DeclId, sig: usize, decl: DeclId, function: &Function) {
        let Some(DeclNode::Methods(methods)) = self.tables.decl(id).surface() else {
            return;
        };
        let method = &methods[sig];
        // A decorated accessor's channels are its settled type's, checked once
        // it's settled
        let setter = match sig::method_form(self.tables, method) {
            Form::Getter { decorated: false } => false,
            Form::Setter { decorated: false } => true,
            Form::Plain | Form::Getter { .. } | Form::Setter { .. } | Form::Decorated => return,
        };
        let channels = [
            (true, method.sig.input, function.input),
            (false, method.sig.output, function.output),
        ];
        for (input, site, ty) in channels {
            let (Some(site), Some(ty)) = (site, ty) else {
                continue;
            };
            let site = self.tables.site(site);
            let span = UnitSpan {
                unit: site.unit,
                span: site.ty.span(),
            };
            let verdict = self.relate(Some(decl), self.db.top(), ty);
            self.report(
                verdict,
                span,
                AccessorChannel {
                    span: span.span,
                    setter,
                    input,
                },
            );
        }
    }

    /// Check recursion among transparent aliases: every cycle must pass through a
    /// reference guarded by a nominal application's arguments, a function type or
    /// a schema's items (contractive), and each reference within a cycle must pass
    /// the referring alias's binders unchanged (regular). An argument to an alias
    /// is guarded when the alias's body puts the binder it fills only under a
    /// guard. Returns the aliases with a reference diagnosed.
    fn recursion(&mut self) -> Vec<DeclId> {
        let mut rejected = Vec::new();
        let mut aliases: Vec<DeclId> = self
            .tables
            .own_facts()
            .flat_map(|facts| &facts.aliases)
            .filter(|(_, head)| !matches!(head, Head::Error))
            .map(|(&id, _)| id)
            .collect();
        aliases.sort_by_key_dyn(&mut |id| id.index());
        // An alias standing for an error is left out of the graph, so an edge
        // to one would reach a node with nothing computed for it
        let checked: FxHashSet<DeclId> = aliases.iter().copied().collect();
        let mut edges: FxHashMap<DeclId, Vec<DeclId>> = FxHashMap::default();
        for &id in &aliases {
            let decl = self.tables.decl(id);
            let targets = edges.entry(id).or_default();
            if let Some(body) = alias_body(self.tables, decl.surface()) {
                body.names(&mut |head| {
                    if let Some(Referent::Decl(target)) = self.tables.linked(head.link)
                        && checked.contains(target)
                    {
                        targets.push(*target);
                    }
                });
            }
        }
        let sccs = components(&aliases, &edges);
        let unguarded = self.unguarded_binders(&aliases, &sccs);
        for component in sccs {
            let cyclic = component.len() > 1
                || edges
                    .get(&component[0])
                    .is_some_and(|targets| targets.contains(&component[0]));
            if !cyclic {
                continue;
            }
            let members: FxHashSet<DeclId> = component.iter().copied().collect();
            let mut found = Vec::new();
            for &id in &component {
                let decl = self.tables.decl(id);
                if let Some(body) = alias_body(self.tables, decl.surface()) {
                    self.walk(body, false, &unguarded, &mut |head, span, app, guarded| {
                        self.reference(
                            decl.unit, id, &members, head, span, app, guarded, &mut found,
                        );
                    });
                }
            }
            // A cycle needs one guard, so an unguarded reference is only wrong on a
            // cycle of unguarded references
            let mut bare: FxHashMap<DeclId, Vec<DeclId>> = FxHashMap::default();
            for reference in found.iter().filter(|reference| !reference.guarded) {
                bare.entry(reference.alias)
                    .or_default()
                    .push(reference.target);
            }
            let mut unguarded = FxHashMap::default();
            for bare_component in components(&component, &bare) {
                for &id in &bare_component {
                    unguarded.insert(id, bare_component.clone());
                }
            }
            for reference in found {
                let cyclic = !reference.guarded
                    && (reference.alias == reference.target
                        || unguarded[&reference.alias].contains(&reference.target));
                if cyclic || !reference.regular {
                    let diag = BadRecursion {
                        span: reference.span,
                        alias: reference.name,
                        irregular: !cyclic,
                    };
                    #[cfg(feature = "debug")]
                    {
                        let mut message = String::new();
                        let _ = diag.message(&mut message);
                        let location = self.tables.locate(reference.unit, reference.span);
                        dolang_util::debug_eprintln!(topic: "typeck.wf", "{location}: fails: {message}");
                    }
                    self.diags.push((reference.unit, Diag::new(diag)));
                    if !rejected.contains(&reference.alias) {
                        rejected.push(reference.alias);
                    }
                }
            }
        }
        rejected
    }

    /// For each alias, its own binders that its body names outside a guard.
    /// A binder the body never names is guarded, since nothing filling it
    /// recurs. Aliases in a cycle start with every binder unguarded and shed
    /// them until nothing changes, so that the cycle grants itself no guard;
    /// `components` come dependencies first.
    fn unguarded_binders(
        &self,
        aliases: &[DeclId],
        components: &[Vec<DeclId>],
    ) -> FxHashMap<DeclId, FxHashSet<BinderRef>> {
        let mut unguarded: FxHashMap<DeclId, FxHashSet<BinderRef>> = aliases
            .iter()
            .map(|&id| (id, self.own_binders(id).collect()))
            .collect();
        for component in components {
            loop {
                let mut changed = false;
                for &id in component {
                    let decl = self.tables.decl(id);
                    let Some(body) = alias_body(self.tables, decl.surface()) else {
                        continue;
                    };
                    let mut named = FxHashSet::default();
                    self.walk(body, false, &unguarded, &mut |head, _, _, guarded| {
                        if !guarded
                            && let Some(&Referent::Binder(binder)) = self.tables.linked(head.link)
                            && binder.decl == id
                        {
                            named.insert(binder);
                        }
                    });
                    if named != unguarded[&id] {
                        unguarded.insert(id, named);
                        changed = true;
                    }
                }
                if !changed {
                    break;
                }
            }
        }
        unguarded
    }

    /// The binders a declaration declares itself, not those it's lifted over,
    /// in order
    fn own_binders(&self, decl: DeclId) -> impl Iterator<Item = BinderRef> {
        self.tables
            .group((decl, 0))
            .into_iter()
            .flatten()
            .filter(move |binder| binder.decl == decl)
    }

    /// Walk an alias's body, calling `visit` with each name heading a type,
    /// the application it heads if any, and whether it's guarded
    fn walk<F>(
        &self,
        ty: &TypeExpr,
        guarded: bool,
        unguarded: &FxHashMap<DeclId, FxHashSet<BinderRef>>,
        visit: &mut F,
    ) where
        F: FnMut(&Ref, Span, Option<&TypeExpr>, bool),
    {
        match ty {
            TypeExpr::Const { .. } | TypeExpr::Error { .. } => {}
            TypeExpr::Group { ty, .. } => self.walk(ty, guarded, unguarded, visit),
            TypeExpr::Union { members: union, .. } => {
                for member in union {
                    self.walk(member, guarded, unguarded, visit);
                }
            }
            TypeExpr::Name(head) => visit(head, ty.span(), None, guarded),
            TypeExpr::App { base, args, .. } => {
                let TypeExpr::Name(head) = base.ungrouped() else {
                    return;
                };
                visit(head, ty.span(), Some(ty), guarded);
                let target = match self.tables.linked(head.link) {
                    Some(&Referent::Decl(target)) => Some(target),
                    _ => None,
                };
                let nominal = target.is_some_and(|target| {
                    !self.tables.alias(target).is_some()
                        && self.db.declaration(target).source.kind.nominal()
                });
                // An alias's positional argument fills its binder in order, and
                // is guarded if the alias guards that binder
                let positional = args
                    .iter()
                    .all(|arg| matches!(arg, TypeParam::Pos { quant: None, .. }));
                let alias = target.and_then(|target| Some((target, unguarded.get(&target)?)));
                let filled: Vec<bool> = match alias {
                    Some((target, names)) if positional => {
                        let own: Vec<BinderRef> = self.own_binders(target).collect();
                        (0..args.len())
                            .map(|i| own.get(i).is_some_and(|binder| !names.contains(binder)))
                            .collect()
                    }
                    _ => vec![false; args.len()],
                };
                for (arg, filled) in args.iter().zip(filled) {
                    for ty in arg.tys() {
                        self.walk(ty, guarded || nominal || filled, unguarded, visit);
                    }
                }
            }
            TypeExpr::Schema { params, .. } => {
                for param in params {
                    // An inclusion's items are the schema's own
                    let guarded = guarded
                        || !matches!(
                            param,
                            TypeParam::Pos {
                                quant: Some(TypeQuant::Include),
                                ..
                            }
                        );
                    for ty in param.tys() {
                        self.walk(ty, guarded, unguarded, visit);
                    }
                }
            }
            // These forms apply a class, which guards them as any nominal type does
            TypeExpr::Tuple { params, .. } | TypeExpr::Pack { params, .. } => {
                for ty in params.iter().flat_map(TypeParam::tys) {
                    self.walk(ty, true, unguarded, visit);
                }
            }
            TypeExpr::Quantified { func, .. } => self.walk(func, guarded, unguarded, visit),
            TypeExpr::Func {
                params,
                input,
                output,
                ret,
                ..
            } => {
                for ty in params.iter().flat_map(TypeParam::tys) {
                    self.walk(ty, true, unguarded, visit);
                }
                for ty in [input, output].into_iter().flatten() {
                    self.walk(ty, true, unguarded, visit);
                }
                self.walk(ret, true, unguarded, visit);
            }
        }
    }

    /// Note a name in a recursive alias's body, applied as `app` if it is, if it
    /// refers to the cycle
    #[allow(clippy::too_many_arguments)]
    fn reference(
        &self,
        unit: UnitId,
        alias: DeclId,
        members: &FxHashSet<DeclId>,
        head: &Ref,
        span: Span,
        app: Option<&TypeExpr>,
        guarded: bool,
        found: &mut Vec<Recursive>,
    ) {
        let Some(&Referent::Decl(target)) = self.tables.linked(head.link) else {
            return;
        };
        if members.contains(&target) {
            found.push(Recursive {
                unit,
                alias,
                target,
                span,
                name: self.tables.quote(unit, *head),
                guarded,
                regular: self.regular(alias, target, app),
            });
        }
    }

    /// Whether a reference to `target` passes the referring alias's binders
    /// unchanged
    fn regular(&self, alias: DeclId, target: DeclId, app: Option<&TypeExpr>) -> bool {
        let own = self
            .tables
            .group((alias, 0))
            .expect("population groups each signature")
            .len();
        let args: Vec<TypeId> = match app {
            Some(app) => {
                let TypeExpr::App { interned, .. } = app else {
                    return true;
                };
                let Some(id) = interned.get() else {
                    return true;
                };
                match self.db.ty(id) {
                    Type::Apply { args, .. } => {
                        let Some(args) = args
                            .iter()
                            .map(|arg| match *arg {
                                Argument::Positional(ty) => Some(ty),
                                _ => None,
                            })
                            .collect::<Option<Vec<_>>>()
                        else {
                            return false;
                        };
                        args
                    }
                    // Recovered, and already diagnosed
                    _ => return true,
                }
            }
            // A bare name passes only the binders the target is lifted over
            None => {
                let group = self
                    .tables
                    .group((alias, 0))
                    .expect("population groups each signature");
                let Some(slots) = self
                    .tables
                    .group((target, 0))
                    .expect("population groups each signature")
                    .iter()
                    .map(|binder| group.iter().position(|b| b == binder))
                    .collect::<Option<Vec<_>>>()
                else {
                    return false;
                };
                return slots.len() == own && slots.iter().enumerate().all(|(i, &s)| i == s);
            }
        };
        args.len() == own
            && args.iter().enumerate().all(|(slot, &arg)| {
                matches!(*self.db.ty(arg), Type::Bound { reference, .. }
                    if reference == BoundRef::new(0, slot))
            })
    }
}

/// A reference to an alias of a cycle, in the body of one
struct Recursive {
    unit: UnitId,
    /// The alias it's written in
    alias: DeclId,
    target: DeclId,
    span: Span,
    name: String,
    guarded: bool,
    /// Whether it passes the referring alias's binders unchanged
    regular: bool,
}

/// The written body of a transparent alias
fn alias_body<'t>(tables: &'t Tables<'_>, node: Option<&DeclNode>) -> Option<&'t TypeExpr> {
    match node {
        Some(DeclNode::Alias(alias)) => alias.body.map(|body| tables.site_ty(body)),
        _ => None,
    }
}

/// The strongly connected components of a graph, by Tarjan's algorithm
fn components(nodes: &[DeclId], edges: &FxHashMap<DeclId, Vec<DeclId>>) -> Vec<Vec<DeclId>> {
    struct Tarjan<'a> {
        edges: &'a FxHashMap<DeclId, Vec<DeclId>>,
        index: FxHashMap<DeclId, usize>,
        low: FxHashMap<DeclId, usize>,
        stack: Vec<DeclId>,
        on_stack: FxHashSet<DeclId>,
        components: Vec<Vec<DeclId>>,
    }

    impl Tarjan<'_> {
        fn visit(&mut self, node: DeclId) {
            let index = self.index.len();
            self.index.insert(node, index);
            self.low.insert(node, index);
            self.stack.push(node);
            self.on_stack.insert(node);
            for &next in self.edges.get(&node).into_iter().flatten() {
                if !self.index.contains_key(&next) {
                    self.visit(next);
                    let low = self.low[&node].min(self.low[&next]);
                    self.low.insert(node, low);
                } else if self.on_stack.contains(&next) {
                    let low = self.low[&node].min(self.index[&next]);
                    self.low.insert(node, low);
                }
            }
            if self.low[&node] == index {
                let mut component = Vec::new();
                while let Some(member) = self.stack.pop() {
                    self.on_stack.remove(&member);
                    component.push(member);
                    if member == node {
                        break;
                    }
                }
                self.components.push(component);
            }
        }
    }

    let mut tarjan = Tarjan {
        edges,
        index: FxHashMap::default(),
        low: FxHashMap::default(),
        stack: Vec::new(),
        on_stack: FxHashSet::default(),
        components: Vec::new(),
    };
    for &node in nodes {
        if !tarjan.index.contains_key(&node) {
            tarjan.visit(node);
        }
    }
    tarjan.components
}

/// The item each of a variadic binder's items is bounded by, if its bound is
/// only that: the schema [`populate`](super::populate()) makes of an item bound.
/// An item of `Value` bounds only the lanes, which the schema shows.
fn each_item(db: &Database, rest: Rest, bound: TypeId) -> Option<TypeId> {
    let Type::Schema(items) = db.ty(bound) else {
        return None;
    };
    let sym = db.intrinsic(Intrinsic::Sym)?;
    let each = |item: &SchemaItem| match (item.multiplicity, &item.element) {
        (Multiplicity::Repeated, Element::Positional(item)) => Some((false, *item)),
        (Multiplicity::Repeated, Element::Keyed { key, value }) if *key == sym => {
            Some((true, *value))
        }
        _ => None,
    };
    let item = match (rest, &items[..]) {
        (Rest::Positional, [item]) => match each(item)? {
            (false, item) => Some(item),
            _ => None,
        },
        (Rest::Keyed, [item]) => match each(item)? {
            (true, item) => Some(item),
            _ => None,
        },
        (Rest::All, [positional, keyed]) => match (each(positional)?, each(keyed)?) {
            ((false, item), (true, value)) if item == value => Some(item),
            _ => None,
        },
        _ => None,
    }?;
    (item != db.top()).then_some(item)
}

/// The tables' names, with a unit's own top-level declarations and its prelude
/// items named bare, as the unit writes them
struct Spelled<'a, 'u> {
    db: &'a Database,
    tables: &'a Tables<'u>,
    unit: UnitId,
}

impl Spelled<'_, '_> {
    fn bare(&self, id: DeclId) -> Option<&str> {
        let tables = self.tables;
        let decl = tables.try_decl(id).filter(|decl| decl.outer.is_none())?;
        let name = self.db.symbol(self.db.declaration(id).source.name?);
        if decl.unit == self.unit {
            return Some(name);
        }
        let module = tables.info(decl.unit).module?;
        tables.info(self.unit).source?.prelude_name(module, name)
    }
}

impl Names for Spelled<'_, '_> {
    fn declaration(&self, id: DeclId) -> Cow<'_, str> {
        match self.bare(id) {
            Some(name) => Cow::Borrowed(name),
            None => self.tables.declaration(id),
        }
    }

    fn collection(&self, id: DeclId) -> Option<Collection> {
        self.tables.collection(id)
    }
}
