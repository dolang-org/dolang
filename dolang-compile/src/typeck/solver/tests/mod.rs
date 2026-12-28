use super::*;
use crate::diag;
use crate::typeck::settings::GRADUAL;
use crate::typeck::types::{
    BinderOrigin, BinderSource, BoundRef, Carried, DeclKind, DeclSource, Declaration, Heirs, Rest,
    SchemaItem, Supertype, UnionMember, UnitSpan,
};
use dolang_util::alias;

mod alternatives;
mod basics;
mod callable;
mod fields;
mod functions;
mod inference;
mod instantiation;
mod lattice;
mod lenient;
mod members;
mod narrow;
mod nesting;
mod nominal;
mod origins;
mod overloads;
mod projections;
mod recursion;
mod rigids;
mod schemas;
mod skolems;
mod unknown;
mod unpack;

fn literal(db: &Database, n: i128) -> TypeId {
    db.intern(Type::Literal(Literal::Int(n)))
}

/// An `Int` literal a term gave
fn fresh(db: &Database, n: i128) -> TypeId {
    db.intern(Type::Fresh(Literal::Int(n)))
}

fn reference(db: &Database, depth: usize, slot: usize) -> TypeId {
    db.intern(Type::Bound {
        reference: BoundRef::new(depth, slot),
        kind: Kind::Type,
    })
}

/// A union of one item projection: `AssignItem` if `meet`, else `IndexItem`
fn selecting(db: &Database, meet: bool, schema: TypeId, key: TypeId) -> TypeId {
    let member = match meet {
        false => UnionMember::IndexItem(schema, key),
        true => UnionMember::AssignItem(schema, key),
    };
    db.intern(Type::Union(vec![member].into()))
}

fn binder(variance: Variance) -> Binder {
    carried_binder(variance, Carried::None)
}

fn carried_binder(variance: Variance, carried: Carried) -> Binder {
    Binder {
        kind: Kind::Type,
        binding: Binding::Positional,
        bound: None,
        default: None,
        variance,
        carried,
    }
}

fn schema_binder(variance: Variance, carried: Carried) -> Binder {
    Binder {
        kind: Kind::Schema,
        binding: Binding::Positional,
        bound: None,
        default: None,
        variance,
        carried,
    }
}

fn schema_reference(db: &Database, depth: usize, slot: usize) -> TypeId {
    db.intern(Type::Bound {
        reference: BoundRef::new(depth, slot),
        kind: Kind::Schema,
    })
}

fn sym(db: &Database, name: &str) -> TypeId {
    let symbol = db.intern_symbol(name);
    db.intern(Type::Literal(Literal::Sym(symbol)))
}

fn quantified(db: &Database, binders: Vec<Binder>, body: TypeId) -> TypeId {
    db.intern(Type::Quantified {
        binders: binders.into(),
        body,
    })
}

fn apply(db: &Database, base: TypeId, args: &[TypeId]) -> TypeId {
    db.intern(Type::Apply {
        base,
        args: args.iter().copied().map(Argument::Positional).collect(),
        kind: Kind::Type,
    })
}

fn schema(db: &Database, params: &[TypeId]) -> TypeId {
    db.intern(Type::Schema(
        params
            .iter()
            .map(|&ty| SchemaItem {
                multiplicity: Multiplicity::Required,
                element: Element::Positional(ty),
            })
            .collect(),
    ))
}

fn function(db: &Database, params: &[TypeId], result: TypeId) -> TypeId {
    db.intern(Type::Function(Function {
        params: schema(db, params),
        result,
        input: None,
        output: None,
        diverges: false,
    }))
}

fn reserve(db: &mut Database, kind: DeclKind, name: &str) -> (DeclId, TypeId, DeclSource) {
    let id = db.allocate();
    let ty = db.intern(Type::Decl(id));
    let source = DeclSource {
        kind,
        result_kind: Kind::Type,
        name: Some(db.intern_symbol(name)),
        span: UnitSpan {
            unit: db.allocate_unit(),
            span: crate::diag::Span::new(0, 0, 1),
        },
        is_abstract: false,
        is_exhaustive: false,
        is_final: false,
        is_mixable: false,
        heirs: Heirs::default(),
        decorated: false,
    };
    (id, ty, source)
}

fn populate(
    db: &mut Database,
    id: DeclId,
    source: DeclSource,
    ty: TypeId,
    supertypes: Vec<TypeId>,
) {
    let binders = match db.ty(ty) {
        Type::Quantified { binders, .. } => (0..binders.len())
            .map(|_| BinderSource {
                name: source.name.unwrap(),
                bound: None,
                default: None,
                origin: BinderOrigin::Written,
            })
            .collect(),
        _ => Default::default(),
    };
    db.populate(
        id,
        Declaration {
            source,
            ty,
            binders,
            supertypes: inherited(supertypes),
            members: Default::default(),
            cases: Default::default(),
        },
    );
}

/// Supertypes the runtime inherits from
fn inherited(supertypes: Vec<TypeId>) -> alias::Box<[Supertype]> {
    supertypes
        .into_iter()
        .map(|ty| Supertype { ty, runtime: true })
        .collect::<Vec<_>>()
        .into()
}

/// A mixable class, so that unrelated ones may share a subclass
fn nominal(db: &mut Database, name: &str, binders: Vec<Binder>, supers: Vec<TypeId>) -> TypeId {
    let (id, ty, mut source) = reserve(db, DeclKind::Class, name);
    source.is_mixable = true;
    let body = quantified(db, binders, ty);
    populate(db, id, source, body, supers);
    ty
}

/// A class that shares a subclass with no class it doesn't reach or isn't
/// reached by
fn disjoint_class(db: &mut Database, name: &str) -> TypeId {
    let (id, ty, source) = reserve(db, DeclKind::Class, name);
    populate(db, id, source, ty, vec![]);
    ty
}

/// A class the runtime forbids subclassing
fn final_class(db: &mut Database, name: &str, supers: Vec<TypeId>) -> TypeId {
    let (id, ty, mut source) = reserve(db, DeclKind::Class, name);
    source.is_final = true;
    populate(db, id, source, ty, supers);
    ty
}

fn alias(db: &mut Database, name: &str, ty: TypeId) -> TypeId {
    let (id, result, source) = reserve(db, DeclKind::Alias, name);
    populate(db, id, source, ty, vec![]);
    result
}

fn check(db: &Database, a: TypeId, b: TypeId) -> Outcome {
    let gas = Gas::default();
    let mut solver = Solver::new(db, &gas);
    solver.constrain(solver.closed(a), solver.closed(b), Provenance::default());
    solver.solve().remove(0)
}

fn has(outcome: &Outcome, issue: Issue) -> bool {
    outcome.diagnostics.iter().any(|d| d.issue == issue)
}

fn variable_id(term: Term) -> InferVarId {
    let Term::Infer(id) = term else {
        panic!("expected inference variable")
    };
    id
}

/// A generic function declaration over `binders`
fn generic(db: &mut Database, binders: Vec<Binder>, body: TypeId) -> DeclId {
    let (id, _, source) = reserve(db, DeclKind::Function, "f");
    let ty = quantified(db, binders, body);
    populate(db, id, source, ty, vec![]);
    id
}

fn bounded(kind: Kind, binding: Binding, bound: Option<TypeId>) -> Binder {
    Binder {
        kind,
        binding,
        bound,
        default: None,
        variance: Variance::Invariant,
        carried: Carried::None,
    }
}

/// Relate two types interpreted in `decl`'s group, while checking `decl`
fn under(db: &Database, decl: DeclId, a: TypeId, b: TypeId) -> Outcome {
    let gas = Gas::default();
    let mut s = Solver::new(db, &gas);
    let env = s.rigid_environment(decl);
    s.constrain(s.view(a, env), s.view(b, env), Provenance::default());
    s.solve().remove(0)
}

fn item(multiplicity: Multiplicity, element: Element) -> SchemaItem {
    SchemaItem {
        multiplicity,
        element,
    }
}

fn items(db: &Database, items: Vec<SchemaItem>) -> TypeId {
    db.intern(Type::Schema(items.into()))
}

/// `Int` with its literal backing registered
fn int(db: &mut Database) -> TypeId {
    let int = nominal(db, "Int", vec![], vec![]);
    db.set_intrinsic(Intrinsic::Int, int);
    int
}

fn positional(multiplicity: Multiplicity, ty: TypeId) -> SchemaItem {
    item(multiplicity, Element::Positional(ty))
}

fn keyed(multiplicity: Multiplicity, key: TypeId, value: TypeId) -> SchemaItem {
    item(multiplicity, Element::Keyed { key, value })
}

fn include(multiplicity: Multiplicity, schema: TypeId) -> SchemaItem {
    item(multiplicity, Element::Include(schema))
}

/// Constrain a call of `callee` with `args`, each passed once, giving `result`
fn constrain_call(
    s: &mut Solver<'_>,
    callee: Term,
    args: &[CallArgument],
    result: Term,
    input: Option<Term>,
) -> ConstraintId {
    let args: Vec<_> = args
        .iter()
        .map(|&arg| (Multiplicity::Required, arg))
        .collect();
    let call = Call {
        callee,
        arguments: s.arguments_schema(&args),
        result,
        input,
        output: None,
    };
    s.constrain_call(call, Provenance::default())
}

/// A function type of terms, `(params) -> result`
fn function_term(s: &Solver<'_>, params: &[Term], result: Term) -> Term {
    let mut group = Vec::new();
    let mut slot = |term| hole(s.db, &mut group, term, Kind::Type);
    let params: Vec<_> = params
        .iter()
        .map(|&term| positional(Multiplicity::Required, slot(term)))
        .collect();
    let function = Function {
        params: s.db.intern(Type::Schema(params.into())),
        result: slot(result),
        input: None,
        output: None,
        diverges: false,
    };
    let ty = s.db.intern(Type::Function(function));
    let environment = s.intern_environment(s.empty_environment(), group);
    s.view(ty, environment)
}

fn contradiction(outcome: &Outcome, contradiction: Contradiction) -> bool {
    outcome.status == Status::Contradicted && has(outcome, Issue::Contradiction(contradiction))
}

/// Default every variable whose lower bounds are solved, repeatedly, solving
/// between rounds, as a flow driver would
fn default_all(s: &mut Solver<'_>) -> Vec<Outcome> {
    loop {
        let unsolved: Vec<_> = s.unresolved().collect();
        let progress = unsolved
            .into_iter()
            .filter(|&id| s.default(id).is_ok())
            .count();
        let outcomes = s.solve();
        if progress == 0 {
            return outcomes;
        }
    }
}
