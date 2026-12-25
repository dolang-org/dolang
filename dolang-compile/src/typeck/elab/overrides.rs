//! Overrides and protocol conformance.
//!
//! Each class and protocol must conform to each supertype it names: every public
//! member the supertype has must be matched by a compatible member of its own,
//! overriding or inherited, and a class must provide each member a protocol
//! declares. The solver states what each member requires (see
//! `solver/conform.rs`); this pass relates the requirements under the
//! declaration's rigids and reports them. A class must also inherit at runtime
//! each class that a supertype it only claims names, with compatible arguments,
//! as a protocol's supertypes are claims too. A generic class reached more than
//! once in its ancestry must be reached first as an instance below every other.
//!
//! Every check is local: it assumes only the declaration's own bounds, and no
//! verdict is cached. Each is solved on its own fork of a solver holding the
//! declaration's rigids, with its own budget, so a class with many members
//! doesn't exhaust one budget for all of them. A check the solver can't decide is
//! returned as unresolved.

use rustc_hash::FxHashMap;

mod explain;
use explain::Matched;

use super::{
    Decl, DeclNode, Designated, Diag, Scoped, Tables, UnitDiag, Unresolved, sig,
    surface::{Class, Decorator, Member},
};
use crate::{
    ast::SpecialMethod,
    diag::Span,
    typeck::{
        solver::{
            Conformance, Gas, Inheritance, Issue, Lookup, Masked, Provenance, Reach, Requirement,
            RequirementKind, Residual, Solver, Status, Supertypes, Term,
        },
        types::{
            Argument, Database, DeclId, DeclKind, Heirs, Intrinsic, Kind, MemberKey, NoAncestor,
            Scope, Style, Type, TypeId, UnitId, UnitSpan,
        },
    },
};

/// Check that every class and protocol of `unit` conforms to its supertypes.
/// Violations are diagnosed; undecided checks are returned.
pub(crate) fn overrides(
    db: &Database,
    tables: &Tables<'_>,
    unit: UnitId,
    diags: &mut Vec<UnitDiag>,
) -> Vec<Unresolved> {
    let mut unresolved = Vec::new();
    for id in tables.unit_decl_ids(unit) {
        let decl = tables.decl(id);
        let Some(DeclNode::Class(class)) = decl.surface() else {
            continue;
        };
        let mut check = Check {
            db,
            tables,
            id,
            unit: decl.unit,
            class,
            diags: &mut *diags,
            unresolved: &mut unresolved,
        };
        check.run();
    }
    unresolved
}

struct Check<'a, 'u> {
    db: &'a Database,
    tables: &'a Tables<'u>,
    id: DeclId,
    unit: UnitId,
    class: &'a Class,
    diags: &'a mut Vec<UnitDiag>,
    unresolved: &'a mut Vec<Unresolved>,
}

/// A check whose judgments are to be solved together and reported
struct Pending {
    span: Span,
    /// The judgments, each actual below its expected, all of which must hold.
    /// A judgment is reversed when it relates the required type below the
    /// provided one.
    pairs: Vec<(Term, Term, bool)>,
    message: String,
    /// The members a requirement matches, whose notes say what of them fails
    matched: Option<Matched>,
}

impl Check<'_, '_> {
    fn run(&mut self) {
        // A type object's members are its class's, so it is called through the
        // class's `(init)` or class-level `(call)`, which the solver relates to a
        // function type directly
        let designated = self.tables.designated.get(&self.id);
        if designated == Some(&Designated::Intrinsic(Intrinsic::Type)) {
            return;
        }
        let db = self.db;
        let runtime = db.declaration(self.id).source.kind == DeclKind::Class;
        let gas = Gas::default();
        let mut solver = super::solver(db, self.tables, &gas);
        let environment = solver.rigid_environment(self.id);
        solver.close();
        let instance = self.instance();
        self.coherent();
        self.inheritable();
        self.trivial();
        self.callable(&solver, instance);
        self.abstracts();
        if runtime && !db.declaration(self.id).source.is_abstract {
            self.inherited_abstracts(&solver, instance);
        }
        let spans = self.member_spans();
        let mut pending = Vec::new();
        for super_ref in &self.class.supers {
            let span = super_ref.head.span;
            let Some(ty) = super_ref.interned.get() else {
                continue;
            };
            let supertype = solver.view(ty, environment);
            let supertypes = match runtime {
                true => Supertypes::Runtime,
                false => Supertypes::All,
            };
            let requirements =
                match solver.conformance(instance, supertype, supertypes, Conformance::Declared) {
                    Ok(requirements) => requirements,
                    Err(issue) => {
                        self.undecided(span, issue);
                        continue;
                    }
                };
            for requirement in requirements {
                // A claimed class's member, as the class inherits it, agrees with
                // itself unless the class is inherited with other arguments, which
                // is reported below
                let claimed = runtime
                    && super_ref.type_only
                    && requirement.provider == Some(requirement.required)
                    && db.declaration(requirement.required).source.kind == DeclKind::Class;
                if !claimed {
                    self.requirement(&mut pending, &spans, span, requirement);
                }
            }
            // A claim doesn't make the runtime inherit what it names
            if runtime && super_ref.type_only {
                let name = &self.tables.quote(self.unit, super_ref.head);
                match solver.claimed_classes(solver.closed(instance), supertype) {
                    Ok(classes) => {
                        for (class, inheritance) in classes {
                            self.inheritance(&mut pending, span, name, class, inheritance);
                        }
                    }
                    Err(issue) => self.undecided(span, issue),
                }
            }
        }
        match solver.masked(solver.closed(instance), runtime) {
            Ok(masked) => {
                for masked in masked {
                    self.masked(&solver, &mut pending, masked);
                }
            }
            Err(issue) => {
                if let Some(span) = self.tables.decl(self.id).name_span() {
                    self.undecided(span, issue);
                }
            }
        }
        if designated != Some(&Designated::Intrinsic(Intrinsic::Value)) {
            self.value(&solver, instance, runtime, &spans, &mut pending);
        }
        for check in pending {
            // Each check has a budget of its own, so a class with many members
            // doesn't exhaust one
            let gas = Gas::default();
            let mut fork = solver.fork(&gas);
            // Each constraint's judgment, by whether it's reversed and its index
            let judgments: FxHashMap<_, _> = check
                .pairs
                .into_iter()
                .enumerate()
                .map(|(index, (actual, expected, reversed))| {
                    let constraint = fork.constrain(actual, expected, Provenance::probe());
                    (constraint, (reversed, index))
                })
                .collect();
            let outcomes = fork.solve();
            if outcomes.iter().any(|o| o.status == Status::Contradicted) {
                let mut explained = Vec::new();
                if let Some(matched) = &check.matched {
                    let contradicted = outcomes
                        .iter()
                        .filter(|outcome| outcome.status == Status::Contradicted);
                    for outcome in contradicted {
                        let (reversed, index) = judgments[&outcome.constraint];
                        // The judgment of one of several overloads names it
                        let (required, overload) = match matched.overloads {
                            true => (
                                format!("overload {} of `{}`", index + 1, matched.required),
                                Some(index),
                            ),
                            false => (format!("`{}`", matched.required), None),
                        };
                        for cause in fork.explain(outcome).iter() {
                            if let Some(cause) =
                                self.cause(matched, &required, overload, cause, reversed)
                                && !explained.iter().any(|(other, _)| *other == cause)
                            {
                                explained.push((cause, required.clone()));
                            }
                        }
                    }
                }
                // Each note is at the part of the provided member it's about,
                // or else at the required member's, if in this unit, and each
                // member's part elsewhere is pointed to beside it. A part in
                // another unit has only a pointer, so the note is the same
                // whether that unit is checked from source or its typelib.
                let (mut labels, mut notes) = (Vec::new(), Vec::new());
                let subject = (check.matched.as_ref()).map_or("", |matched| &matched.subject);
                for (cause, required) in explained {
                    let here = |span: &Option<UnitSpan>| span.filter(|span| span.unit == self.unit);
                    let at = here(&cause.provided).or(here(&cause.required));
                    let mut placed = Vec::new();
                    match at {
                        Some(at) => placed.push((at, cause.note)),
                        None => notes.push(cause.note),
                    }
                    let beside = [
                        (cause.provided, subject),
                        (cause.required, required.as_str()),
                    ];
                    for (span, member) in beside {
                        if let Some(span) = span
                            && Some(span) != at
                        {
                            placed.push((span, format!("as {member} declares it")));
                        }
                    }
                    for label in placed {
                        if !labels.contains(&label) {
                            labels.push(label);
                        }
                    }
                }
                self.nonconforming(check.span, check.message, labels, notes);
            } else if let Some(outcome) = outcomes.iter().find(|o| o.status == Status::Unresolved) {
                self.unresolved.push(Unresolved {
                    span: UnitSpan {
                        unit: self.unit,
                        span: check.span,
                    },
                    residual: outcome.primary_residual(),
                });
            }
        }
    }

    /// Report a class inheriting from two unrelated disjoint classes, which
    /// leaves it no place among them
    fn coherent(&mut self) {
        let Err(NoAncestor::Incoherent(first, second)) = self.db.supertypes_ancestor(self.id)
        else {
            return;
        };
        let Some(span) = self.tables.decl(self.id).name_span() else {
            return;
        };
        let name = |decl: Option<DeclId>| decl.map_or("Value", |decl| self.name(decl)).to_owned();
        let diag = IncoherentClasses {
            span,
            class: self.name(self.id).to_owned(),
            first: name(first),
            second: name(second),
        };
        self.diags.push((self.unit, Diag::new(diag)));
    }

    /// Report each class that the runtime would refuse to let the class inherit from,
    /// and any marks on the class itself that conflict or can't be read
    fn inheritable(&mut self) {
        let (db, tables, class) = (self.db, self.tables, self.class);
        for (span, name) in sig::unsealed_args(tables, class).flatten() {
            if name.is_none() {
                let diag = UnreadableHeir { span: *span };
                self.diags.push((self.unit, Diag::new(diag)));
            }
        }
        let source = &db.declaration(self.id).source;
        if source.is_final
            && source.heirs != Heirs::default()
            && let Some(span) = tables.decl(self.id).name_span()
        {
            let class = self.name(self.id).to_owned();
            self.diags
                .push((self.unit, Diag::new(FinalUnsealed { span, class })));
        }
        // A protocol's supertypes are only claims
        if source.kind != DeclKind::Class {
            return;
        }
        let module = tables.info(self.unit).module;
        for super_ref in &class.supers {
            if super_ref.type_only {
                continue;
            }
            let Some(ty) = super_ref.interned.get() else {
                continue;
            };
            let Ok(Some(supertype)) = db.supertype_decl(ty) else {
                continue;
            };
            let source = &db.declaration(supertype).source;
            if source.kind != DeclKind::Class {
                continue;
            }
            // Code without a module name, such as a script, counts as one module
            let own = tables.info(tables.decl(supertype).unit).module;
            let heirs = match &source.heirs {
                _ if source.is_final => None,
                Heirs::All => continue,
                Heirs::Modules(_) if module == own => continue,
                Heirs::Modules(modules) => {
                    if module.is_some_and(|module| modules.iter().any(|heir| **heir == *module)) {
                        continue;
                    }
                    let modules = modules.iter().map(|module| &**module);
                    Some(own.into_iter().chain(modules).map(str::to_owned).collect())
                }
            };
            let diag = RefusedInheritance {
                span: super_ref.head.span,
                class: self.name(self.id).to_owned(),
                supertype: self.name(supertype).to_owned(),
                heirs,
            };
            self.diags.push((self.unit, Diag::new(diag)));
        }
    }

    /// Report each of the declaration's own abstract methods that can't be: one in a
    /// class that isn't abstract, a static one, or one with a body
    fn abstracts(&mut self) {
        let (db, tables) = (self.db, self.tables);
        let source = &db.declaration(self.id).source;
        let abstract_class = source.kind == DeclKind::Class && source.is_abstract;
        for member in &self.class.members {
            let Member::Method { decl, sig } = *member else {
                continue;
            };
            let method = tables.method(decl, sig);
            let decorator = method
                .decorators
                .iter()
                .find_map(|decorator| match decorator {
                    Decorator::Ident(name) if sig::is_abstract(tables, decorator) => {
                        Some(name.span)
                    }
                    _ => None,
                });
            let Some(decorator) = decorator else {
                continue;
            };
            if method.scope == Scope::Static {
                let diag = AbstractStatic { span: decorator };
                self.diags.push((self.unit, Diag::new(diag)));
            } else if !abstract_class {
                let diag = AbstractInConcrete {
                    span: method.name.span,
                };
                self.diags.push((self.unit, Diag::new(diag)));
            }
            if let Some(span) = method.body {
                self.diags
                    .push((self.unit, Diag::new(AbstractBody { span })));
            }
        }
    }

    /// Report each abstract method a class with instances inherits at runtime
    /// without overriding
    fn inherited_abstracts(&mut self, solver: &Solver<'_>, instance: TypeId) {
        let db = self.db;
        let Some(span) = self.tables.decl(self.id).name_span() else {
            return;
        };
        let instance = solver.closed(instance);
        let lineage = match solver.lineage(instance) {
            Ok(lineage) => lineage,
            Err(issue) => return self.undecided(span, issue),
        };
        let mut seen = Vec::new();
        for decl in lineage {
            for &(key, ref member) in db.declaration(decl).members.iter() {
                let scope = member.scope();
                if scope == Scope::Static
                    || seen.contains(&(key, scope))
                    || !self.is_abstract(decl, key, scope)
                {
                    continue;
                }
                seen.push((key, scope));
                // The runtime finds the member where the nearest class declares it
                let provider = match solver.inherited_member(instance, key, scope, true) {
                    Ok(Lookup::Found(found)) => found.class,
                    Ok(_) => continue,
                    Err(issue) => {
                        self.undecided(span, issue);
                        continue;
                    }
                };
                if provider == self.id || !self.is_abstract(provider, key, scope) {
                    continue;
                }
                let method = format!("{}.{}", self.name(provider), db.member_name(key));
                let diag = AbstractInherited { span, method };
                self.diags.push((self.unit, Diag::new(diag)));
            }
        }
    }

    /// Whether `class`'s member `key` of `scope` is abstract: a method, or either
    /// accessor of a property
    fn is_abstract(&self, class: DeclId, key: MemberKey, scope: Scope) -> bool {
        let (methods, _) = self.methods(class, key, scope);
        (methods.iter()).any(|method| self.db.declaration(method.decl).source.is_abstract)
    }

    /// Warn of an instance `(call)` in a class that doesn't reach `Func`, since
    /// the checker won't pass its instances as functions.
    fn callable(&mut self, solver: &Solver<'_>, instance: TypeId) {
        let (db, tables) = (self.db, self.tables);
        let call = self.class.members.iter().find_map(|member| {
            let Member::Method { decl, sig } = *member else {
                return None;
            };
            let method = tables.method(decl, sig);
            let instance = method.scope == Scope::Instance;
            (instance && matches!(method.special, Some(SpecialMethod::Call)))
                .then_some(method.name.span)
        });
        let Some(span) = call else {
            return;
        };
        let Some(&Type::Decl(func)) = db.intrinsic(Intrinsic::Func).map(|func| db.ty(func)) else {
            return;
        };
        if let Ok(Reach::Unreached) = solver.reach(solver.closed(instance), func) {
            let class = self.name(self.id).to_owned();
            self.diags
                .push((self.unit, Diag::new(Uncallable { span, class })));
        }
    }

    /// Warn of a protocol declaring required members, all of which `Value`
    /// declares. One that declares none is a marker, and one only inheriting
    /// such members is warned of where they're declared.
    fn trivial(&mut self) {
        let db = self.db;
        let declares = db
            .declaration(self.id)
            .members
            .iter()
            .any(|(key, member)| db.required_member(*key, member));
        if !declares || !db.trivial_protocol(self.id) {
            return;
        }
        let Some(span) = self.tables.decl(self.id).name_span() else {
            return;
        };
        let protocol = self.name(self.id).to_owned();
        self.diags
            .push((self.unit, Diag::new(TrivialProtocol { span, protocol })));
    }

    /// Relate the members the declaration declares itself to `Value`'s, which it
    /// has without naming it. One it inherits was related where it's declared.
    fn value(
        &mut self,
        solver: &Solver<'_>,
        instance: TypeId,
        runtime: bool,
        spans: &FxHashMap<(MemberKey, bool), Span>,
        pending: &mut Vec<Pending>,
    ) {
        let db = self.db;
        if db.intrinsic(Intrinsic::Value).is_none() {
            return;
        }
        let Some(name) = self.tables.decl(self.id).name else {
            return;
        };
        let supertypes = match runtime {
            true => Supertypes::Runtime,
            false => Supertypes::All,
        };
        match solver.conformance(
            instance,
            solver.closed(db.top()),
            supertypes,
            Conformance::Declared,
        ) {
            Ok(requirements) => {
                for requirement in requirements {
                    if requirement.provider == Some(self.id) {
                        self.requirement(pending, spans, name.span, requirement);
                    }
                }
            }
            Err(issue) => self.undecided(name.span, issue),
        }
    }

    /// Relate or report what a supertype's member requires
    fn requirement(
        &mut self,
        pending: &mut Vec<Pending>,
        spans: &FxHashMap<(MemberKey, bool), Span>,
        supertype: Span,
        requirement: Requirement,
    ) {
        let member = self.db.member_name(requirement.key);
        let required = format!("{}.{member}", self.name(requirement.required));
        // An override is reported where it's declared
        let declared = requirement.provider == Some(self.id);
        let span = match declared {
            true => spans
                .get(&(requirement.key, requirement.scope == Scope::Instance))
                .copied()
                .unwrap_or(supertype),
            false => supertype,
        };
        let subject = match (declared, requirement.provider) {
            (false, Some(provider)) => format!("`{member}` from `{}`", self.name(provider)),
            _ => format!("`{member}`"),
        };
        match requirement.kind {
            RequirementKind::Relate(pairs) => {
                let (key, scope) = (requirement.key, requirement.scope);
                let provided = requirement
                    .provider
                    .map(|provider| self.methods(provider, key, scope));
                let (provided_methods, provided_method) = provided.unwrap_or_default();
                let (required_methods, required_method) =
                    self.methods(requirement.required, key, scope);
                let matched = Matched {
                    subject: subject.clone(),
                    required: required.clone(),
                    provided_methods,
                    required_methods,
                    overloads: provided_method && required_method && pairs.len() > 1,
                };
                pending.push(Pending {
                    span,
                    pairs,
                    message: format!("{subject} does not match `{required}`"),
                    matched: Some(matched),
                });
            }
            RequirementKind::Missing => {
                let message = format!(
                    "`{}` does not provide `{member}`, which `{}` requires",
                    self.name(self.id),
                    self.name(requirement.required)
                );
                self.report(span, message);
            }
            RequirementKind::Changed {
                provided,
                required: kind,
            } => {
                let message = format!("{subject} is {provided}, but `{required}` is {kind}");
                self.report(span, message);
            }
            RequirementKind::Undecided(issue) => self.undecided(span, issue),
        }
    }

    /// Relate or report how a class inherits a class its claim names
    fn inheritance(
        &mut self,
        pending: &mut Vec<Pending>,
        span: Span,
        claim: &str,
        class: DeclId,
        inheritance: Inheritance,
    ) {
        let own = self.name(self.id);
        let named = self.name(class);
        match inheritance {
            Inheritance::Unreached => {
                let message =
                    format!("`{claim}` requires `{named}`, which `{own}` does not inherit");
                self.report(span, message);
            }
            Inheritance::Relate(actual, expected) => {
                pending.push(Pending {
                    span,
                    pairs: vec![(actual, expected, false)],
                    message: format!(
                        "`{own}` inherits `{named}` with arguments `{claim}` does not allow"
                    ),
                    matched: None,
                });
            }
            Inheritance::Undecided(issue) => self.undecided(span, issue),
        }
    }

    /// Relate the first instance of a generic class in the ancestry to one it
    /// masks, reporting at the supertype that brings the first
    fn masked(&mut self, solver: &Solver<'_>, pending: &mut Vec<Pending>, masked: Masked) {
        let Some((span, through)) = self.supertype(masked.first.supertype) else {
            return;
        };
        let Some((_, other_through)) = self.supertype(masked.other.supertype) else {
            return;
        };
        let names = Scoped {
            db: self.db,
            tables: self.tables,
            unit: self.unit,
            scope: vec![self.id],
        };
        let render = |ty: TypeId, direct: bool, through: &str| {
            let ty = self.db.render(ty, &names, Style::Reader);
            match direct {
                true => format!("`{ty}`"),
                false => format!("`{ty}` from `{through}`"),
            }
        };
        let mut message = format!(
            "{} is not below {}",
            render(masked.first.ty, masked.first.direct, &through),
            render(masked.other.ty, masked.other.direct, &other_through),
        );
        if masked.reorder {
            message.push_str(&format!("; name `{other_through}` before `{through}`"));
        }
        // The class's own rule relates the instances' arguments by its variances
        let pairs = vec![(
            solver.closed(masked.first.ty),
            solver.closed(masked.other.ty),
            false,
        )];
        pending.push(Pending {
            span,
            pairs,
            message,
            matched: None,
        });
    }

    /// Where the declaration names its supertype at `index`, and its name
    fn supertype(&self, index: usize) -> Option<(Span, String)> {
        let ty = self.db.declaration(self.id).supertypes.get(index)?.ty;
        self.class.supers.iter().find_map(|super_ref| {
            let span = super_ref.head.span;
            (super_ref.interned.get() == Some(ty)).then(|| {
                let name = self.tables.quote(self.unit, super_ref.head);
                (span, name)
            })
        })
    }

    /// The declaration's own type, its class applied to its rigids
    fn instance(&self) -> TypeId {
        let db = self.db;
        let decl = db.intern(Type::Decl(self.id));
        let rigids = db.rigids(self.id);
        if rigids.is_empty() {
            return decl;
        }
        db.intern(Type::Apply {
            base: decl,
            args: rigids
                .into_iter()
                .map(Argument::Positional)
                .collect::<Vec<_>>()
                .into(),
            kind: Kind::Type,
        })
    }

    fn name(&self, decl: DeclId) -> &str {
        self.db
            .declaration(decl)
            .source
            .name
            .map_or("", |name| self.db.symbol(name))
    }

    fn report(&mut self, span: Span, message: String) {
        self.nonconforming(span, message, Vec::new(), Vec::new());
    }

    fn nonconforming(
        &mut self,
        span: Span,
        message: String,
        labels: Vec<(UnitSpan, String)>,
        notes: Vec<String>,
    ) {
        let diag = Nonconforming {
            span,
            message,
            labels,
            notes,
        };
        self.diags.push((self.unit, Diag::new(diag)));
    }

    fn undecided(&mut self, span: Span, issue: Issue) {
        let residual = match issue {
            Issue::Residual(residual) => residual,
            Issue::Contradiction(_) => Residual::Unsupported("a contradicted member lookup"),
        };
        self.unresolved.push(Unresolved {
            span: UnitSpan {
                unit: self.unit,
                span,
            },
            residual,
        });
    }
}

use crate::{
    diag::{AnnotationKind, NoteKind, Severity},
    typeck::report::{Annotation, Report},
};
use std::fmt::{self, Write};

/// A member that doesn't conform to a supertype's, or a class a supertype names
/// that isn't inherited
struct Nonconforming {
    span: Span,
    message: String,
    /// What of the member fails to match, each at the part of a signature it
    /// concerns
    labels: Vec<(UnitSpan, String)>,
    /// What of the member fails to match where no part of a signature in the
    /// unit is at fault
    notes: Vec<String>,
}

impl Report for Nonconforming {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        w.write_str(&self.message)
    }

    fn span(&self) -> Span {
        self.span
    }

    fn annotations(&self) -> Vec<Annotation> {
        self.labels
            .iter()
            .map(|(span, message)| Annotation {
                kind: AnnotationKind::Context,
                unit: Some(span.unit),
                span: span.span,
                message: message.clone(),
            })
            .collect()
    }

    fn notes(&self) -> Vec<(NoteKind, String)> {
        self.notes
            .iter()
            .map(|note| (NoteKind::Info, note.clone()))
            .collect()
    }
}

/// A class inheriting from two disjoint classes neither of which reaches the
/// other
struct IncoherentClasses {
    span: Span,
    class: String,
    first: String,
    second: String,
}

impl Report for IncoherentClasses {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(
            w,
            "`{}` inherits from unrelated disjoint classes `{}` and `{}`",
            self.class, self.first, self.second
        )
    }

    fn span(&self) -> Span {
        self.span
    }
}

/// A class inheriting from one that its module may not inherit from
struct RefusedInheritance {
    span: Span,
    class: String,
    supertype: String,
    /// The modules that may inherit from a sealed class; absent for a final one
    heirs: Option<Vec<String>>,
}

impl Report for RefusedInheritance {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        let refusal = match self.heirs {
            Some(_) => "sealed",
            None => "final",
        };
        write!(
            w,
            "`{}` inherits from {refusal} class `{}`",
            self.class, self.supertype
        )
    }

    fn span(&self) -> Span {
        self.span
    }

    fn notes(&self) -> Vec<(NoteKind, String)> {
        let Some((last, rest)) = self.heirs.as_deref().and_then(<[_]>::split_last) else {
            return Vec::new();
        };
        let mut note = "only ".to_owned();
        for (index, module) in rest.iter().enumerate() {
            let separator = if index == 0 { "" } else { ", " };
            note.push_str(&format!("{separator}`{module}`"));
        }
        if !rest.is_empty() {
            note.push_str(" and ");
        }
        note.push_str(&format!("`{last}` may inherit from it"));
        vec![(NoteKind::Info, note)]
    }
}

/// An abstract method in a class that isn't abstract, which could have instances
/// whose method raises
struct AbstractInConcrete {
    span: Span,
}

impl Report for AbstractInConcrete {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(w, "abstract method in a class that isn't abstract")
    }

    fn span(&self) -> Span {
        self.span
    }
}

/// A static method marked `#[abstract]`, which no subclass inherits to override
struct AbstractStatic {
    span: Span,
}

impl Report for AbstractStatic {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(w, "a static method can't be abstract")
    }

    fn span(&self) -> Span {
        self.span
    }
}

/// An abstract method with a body, which never runs
struct AbstractBody {
    span: Span,
}

impl Report for AbstractBody {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(w, "an abstract method's body must be `...`")
    }

    fn span(&self) -> Span {
        self.span
    }
}

/// A class that isn't abstract inheriting an abstract method it doesn't override
struct AbstractInherited {
    span: Span,
    /// The method, qualified by the class declaring it
    method: String,
}

impl Report for AbstractInherited {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(w, "abstract method `{}` isn't overridden", self.method)
    }

    fn span(&self) -> Span {
        self.span
    }

    fn notes(&self) -> Vec<(NoteKind, String)> {
        let note = "override it, or mark the class `#[abstract]`".to_owned();
        vec![(NoteKind::Help, note)]
    }
}

/// A class marked both `#[final]` and `#[unsealed]`
struct FinalUnsealed {
    span: Span,
    class: String,
}

impl Report for FinalUnsealed {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(w, "`{}` is both final and unsealed", self.class)
    }

    fn span(&self) -> Span {
        self.span
    }
}

/// An argument of `#[unsealed]` the checker can't read a module name from
struct UnreadableHeir {
    span: Span,
}

impl Report for UnreadableHeir {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(w, "`unsealed` takes module names as string literals")
    }

    fn span(&self) -> Span {
        self.span
    }
}

/// An instance `(call)` of a class that doesn't reach `Func`, so its instances
/// aren't passed as functions
struct Uncallable {
    span: Span,
    class: String,
}

impl Report for Uncallable {
    fn severity(&self) -> Severity {
        Severity::Warning
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(
            w,
            "`{}` has a `(call)` but not `Func` as a supertype, so it isn't passed as a function",
            self.class
        )
    }

    fn span(&self) -> Span {
        self.span
    }
}

/// A protocol declaring public members, all of which every value has, so that
/// it constrains nothing and is nominal
struct TrivialProtocol {
    span: Span,
    protocol: String,
}

impl Report for TrivialProtocol {
    fn severity(&self) -> Severity {
        Severity::Warning
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(
            w,
            "`{}` asks only for members every value has",
            self.protocol
        )
    }

    fn span(&self) -> Span {
        self.span
    }

    fn notes(&self) -> Vec<(NoteKind, String)> {
        vec![
            (
                NoteKind::Info,
                "a class conforms to it only by naming it".to_owned(),
            ),
            (
                NoteKind::Help,
                "remove its public members to make it a marker, or add a member `Value` lacks"
                    .to_owned(),
            ),
        ]
    }
}
