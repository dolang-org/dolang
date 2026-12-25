//! Core IR, IDs, diagnostics, provenance, layers, and helper enums for the solver.

use std::{
    cell::{Cell, OnceCell, RefCell},
    hash::Hash,
};

use dolang_util::{
    alias,
    mono::{MonoHashMap, MonoHashSet, MonoVec},
};
use rustc_hash::FxBuildHasher;

use crate::{
    diag,
    typeck::{flow::Misfit, types::UnitSpan},
};

use super::super::types::{Binding, DeclId, Intrinsic, Kind, MemberKey, Rest, SymbolId, TypeId};

/// A member of a generic class's object, as it's looked up
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(super) struct GenericMember {
    pub(super) class: DeclId,
    /// The class whose private member it is, if any
    pub(super) private: Option<DeclId>,
    pub(super) key: MemberKey,
    /// Whether it's reached through `impl`
    pub(super) implementation: bool,
    /// Whether only what the runtime inherits is searched
    pub(super) runtime: bool,
}

macro_rules! id {
    ($name:ident) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub(crate) struct $name(pub(super) u32);

        impl $name {
            pub(crate) fn new(index: usize) -> Self {
                Self(u32::try_from(index).expect("an id that fits"))
            }

            pub(crate) fn index(self) -> usize {
                self.0 as usize
            }
        }
    };
}
id!(InferVarId);
id!(EnvironmentId);
id!(ObligationId);
id!(ConstraintId);
id!(SkolemId);
id!(ScopeId);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct TypeView {
    pub(crate) ty: TypeId,
    pub(crate) environment: EnvironmentId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Term {
    View(TypeView),
    Infer(InferVarId),
    /// A binder of a quantified type on the right of a judgment, held abstract
    /// while its body is related. It never enters a canonical type.
    Skolem(SkolemId),
}

impl TypeView {
    pub(super) fn child(self, ty: TypeId) -> Term {
        Term::View(Self { ty, ..self })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct Environment {
    pub(super) parent: EnvironmentId,
    pub(super) group: Vec<Term>,
}

/// What an obligation's inversion of a mapping created: the environment of its
/// item variables, and the view of the mapping it found them for
#[derive(Clone, Copy, Debug)]
pub(super) struct Inversion {
    pub(super) variables: EnvironmentId,
    pub(super) mapping: TypeView,
}

/// What tells apart the item variables of inversions: the packs a mapping is
/// over, the lanes and number of the items it must admit, and the scope the
/// variables are in
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct PackItems {
    pub(super) packs: Box<[Term]>,
    pub(super) lanes: Rest,
    pub(super) count: usize,
    pub(super) scope: ScopeId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Relation {
    /// `actual <: expected`
    Subtype {
        actual: Term,
        expected: Term,
        /// How each side's schemas fill their multiplicities
        fill: Fill,
    },
    /// A call of a callee (see [`super::Solver::constrain_call`])
    Call(Call),
    /// A schema that admits no items, once it's solved: an empty dict's (see
    /// [`super::Solver::constrain_empty`])
    Empty(Term),
    /// `actual` fits case `index` of the schema family `expected` applies: it is
    /// below the case's schema for some choice of the case's binders, and the
    /// application the case builds is below `expected`
    Case {
        actual: Term,
        expected: Term,
        index: usize,
        fill: Fill,
    },
    /// A variable's assignment: no judgment, but the hub that links the
    /// obligations it was drawn from to those it wakes, so that they're linear
    /// in number (see [`super::Solver::assignment_hub`])
    Assigned(InferVarId),
}

/// How the schemas of a subtype relation fill their multiplicities. A parameter
/// list binds by count: each required item takes one, optional items take what
/// is left over from left to right, and a repeated item takes the rest. A rest
/// takes the items left over in its lanes as the values it holds, which fill
/// its schema any way that fits, as other schemas do.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Fill {
    /// Both sides are parameter lists, as when functions relate
    Parameters,
    /// Items passed on the actual side bound to a parameter list on the
    /// expected side, as at a call
    Arguments,
    /// The items values hold on both sides, as in a type argument
    Contents,
}

impl Relation {
    /// What the relation checks: a subtype's actual side, or a call's callee
    pub(crate) fn checked(self) -> Term {
        match self {
            Relation::Subtype { actual, .. } | Relation::Case { actual, .. } => actual,
            Relation::Call(call) => call.callee,
            Relation::Empty(schema) => schema,
            Relation::Assigned(id) => Term::Infer(id),
        }
    }

    /// A subtype's sides, `(actual, expected)`
    pub(crate) fn sides(self) -> Option<(Term, Term)> {
        match self {
            Relation::Subtype {
                actual, expected, ..
            }
            | Relation::Case {
                actual, expected, ..
            } => Some((actual, expected)),
            Relation::Call(_) | Relation::Empty(_) | Relation::Assigned(_) => None,
        }
    }

    /// How schemas under this relation fill their multiplicities
    pub(super) fn fill(self) -> Fill {
        match self {
            Relation::Subtype { fill, .. } | Relation::Case { fill, .. } => fill,
            Relation::Call(_) | Relation::Empty(_) | Relation::Assigned(_) => Fill::Arguments,
        }
    }
}

/// A call: `callee` takes `arguments`, a schema of the items passed, and the
/// ambient channels, and gives `result`. A callee that is a function relates its
/// parameters to the arguments, which fill them any way that fits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Call {
    pub(crate) callee: Term,
    pub(crate) arguments: Term,
    pub(crate) result: Term,
    pub(crate) input: Option<Term>,
    pub(crate) output: Option<Term>,
}

/// An argument of a call, by how it is passed
#[derive(Clone, Copy, Debug)]
pub(crate) enum CallArgument {
    Positional(Term),
    Keyword(SymbolId, Term),
    /// A value by a key of the first type
    Pair(Term, Term),
    /// The schema of a spread value's items
    Spread(Term),
}

/// Where a constraint's actual and expected sides come from in source, each
/// `None` where nothing a reader wrote is to blame for it. One with neither
/// is made by saying why nothing is (see [`Self::infallible`],
/// [`Self::probe`] and [`Self::relayed`]), since a constraint that fails with
/// none is reported nowhere.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(Default))]
pub(crate) struct Provenance {
    pub(crate) actual: Option<Origin>,
    pub(crate) expected: Option<Origin>,
}

impl Provenance {
    pub(super) const NONE: Provenance = Provenance {
        actual: None,
        expected: None,
    };

    /// A constraint that can't fail, as bottom's below anything, the dynamic
    /// type's on either side, or a default its variable's bounds admit
    pub(crate) const fn infallible() -> Self {
        Self::NONE
    }

    /// A constraint of a solver whose outcome is only read as a verdict, as a
    /// probe's or a discarded fork's, which reports nothing
    pub(crate) const fn probe() -> Self {
        Self::NONE
    }

    /// A constraint whose term is checked where it goes, as an item's is when
    /// it joins into a variable that stands for what it's in: what doesn't fit
    /// is reported by the constraint that checks that
    pub(crate) const fn relayed() -> Self {
        Self::NONE
    }
}

/// A side of a constraint as source gives it: what it is, and where
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Origin {
    pub(crate) kind: OriginKind,
    pub(crate) site: Site,
}

impl Origin {
    /// An origin at a site of the unit being checked
    pub(crate) fn local(kind: OriginKind, span: diag::Span) -> Self {
        Origin {
            kind,
            site: Site::Local(span),
        }
    }
}

/// What a constraint's side is in source
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum OriginKind {
    /// A value an expression gives
    Expression,
    /// An argument held back, solved in a sub-rule of its own
    Held,
    /// A call, with each argument's span by its index among the arguments, and
    /// the callee's name, if it has one
    Call {
        arguments: alias::Box<[diag::Span]>,
        callee: Option<alias::Box<str>>,
    },
    /// A call's arguments, with each one's span by its index
    Arguments(alias::Box<[diag::Span]>),
    /// A value that must be something
    Misfit(Misfit),
    /// An empty dict's schema, which must admit no items
    Empty,
    /// What a rule's context expects of its result
    ExpectedResult,
    /// What a `do` block wrote to an item of its output, by the spans of the
    /// calls that wrote it
    Written(alias::Box<[diag::Span]>),
}

/// Where an origin is
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Site {
    /// A site in the unit being checked
    Local(diag::Span),
    /// A declaration, possibly in another unit
    #[cfg_attr(not(test), expect(dead_code, reason = "made by tests"))]
    Declared(UnitSpan),
}

/// A reason a judgment remains unresolved, rather than proven or refuted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Residual {
    /// An inference variable has no committed solution. A limitation: an
    /// annotation supplies one.
    Inference,
    /// No implemented rule handles this combination of exposed type forms. It
    /// names what wasn't handled. A limitation of the rules implemented.
    Unsupported(&'static str),
    /// Generic application has arguments after an expansion, whose binders
    /// aren't known. A limitation: source can write them.
    GenericArguments,
    /// A type form that population never produces: a generic declaration left
    /// unapplied, an application missing defaulted arguments, or one whose
    /// constructor isn't a declaration's type. Internal, as only a typelib
    /// written without being checked, or a checker bug, can supply one.
    Malformed,
    /// An intrinsic subtype rule needs a backing type that the database has not
    /// registered. A cascade: `std` checked from source reports what it lacks
    /// once.
    MissingIntrinsic(Intrinsic),
    /// Exposing declarations, or walking supertypes, revisited a declaration,
    /// or closed proof dependencies cycle without a guard. Internal, as
    /// well-formedness and population recover from recursion of each of these
    /// kinds.
    Recursive,
    /// A candidate contains a recursive substitution, or proof dependencies
    /// cycle through a judgment that is not closed. None establishes a proof. A
    /// limitation of inference: an annotation closes the judgment.
    Cycle,
    /// A structural limit prevented completion: traversal or nesting depth, or
    /// the ways of aligning positional items. A limitation: an annotation may
    /// simplify the judgment.
    Limit,
    /// The work budget ran out, leaving this and every obligation still pending
    /// undecided. A limitation: an annotation may simplify the work.
    Exhausted,
    /// A rigid of a declaration this solver does not check has escaped its own
    /// check. Internal, as each declaration's rigids stay in its own check.
    Escape,
    /// Positional schema items can't be matched up by count: several expected
    /// items repeat, or an opaque schema precedes items of varying count. A
    /// limitation of schema matching.
    Alignment,
    /// Keyed-only opaque schemas pair in a different order on each side. A
    /// limitation: written in the same order, they pair.
    KeyedOrder,
    /// Several alternatives of a judgment that needs one remain possible, so
    /// none is chosen (see [`super::Solver::trial`]). A limitation: an annotation may
    /// pick one.
    Ambiguous,
}

/// What a [`Residual`] says about the code it leaves undecided
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ResidualClass {
    /// The checker can't decide checked code; a reader may work around it.
    Limitation,
    /// It shouldn't arise for checked code: it comes from a typelib that is
    /// inconsistent, or was written without being checked, or otherwise from a
    /// checker bug.
    Internal,
    /// An error reported elsewhere explains it, so it isn't reported.
    Cascade,
}

impl Residual {
    pub(crate) fn class(self) -> ResidualClass {
        match self {
            Self::Recursive | Self::Escape | Self::Malformed => ResidualClass::Internal,
            Self::MissingIntrinsic(_) => ResidualClass::Cascade,
            Self::Inference
            | Self::Unsupported(_)
            | Self::GenericArguments
            | Self::Cycle
            | Self::Limit
            | Self::Exhausted
            | Self::Alignment
            | Self::KeyedOrder
            | Self::Ambiguous => ResidualClass::Limitation,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Contradiction {
    DistinctLiterals,
    UnrelatedNominals,
    /// A rigid or skolem is related to something other than itself, and its bound
    /// can't show it
    Rigid,
    /// The actual schema's item can be more than the expected schema admits
    Excess(usize),
    /// The expected schema's item can be missing from the actual schema
    Missing(usize),
    /// The actual schema's positional packs at these items, in order, stand
    /// for the same rigids as the expected schema's, but in another order
    Reordered(usize, usize),
    /// A literal or concrete class has a value outside every union member
    Outside,
    /// A projection's schema has a key that may be a position's index
    Conflict,
    /// An item projection's key has a member its schema doesn't admit
    Unadmitted(TypeId),
    /// A restricted schema's item admits only one, where the restriction
    /// requires it to admit none, by the key that selects it
    Required(TypeId),
    /// An `InsertItem`'s key selects an item that doesn't admit repetition
    Unrepeatable(TypeId),
    /// A key selects a position whose insertion or removal would shift
    /// positions the schema doesn't let move
    Shifted(TypeId),
    /// A `PushItem`'s schema has no rest position for an appended one
    Unextendable,
    /// A mapping's packs have items that don't correspond, by count,
    /// multiplicity or form
    MappedPacks,
    /// No overload of an overloaded function, or no signature of a callable, fits
    /// the function type it's related to (see [`super::Solver::rejections`] for why)
    NoOverload,
    /// A schema fits no case of a schema family (see [`super::Solver::rejections`] for
    /// why)
    NoCase(DeclId),
    /// A class that doesn't name a trivial protocol is below it, which only a
    /// declared edge makes it (see [`Database::trivial_protocol`])
    Nominal,
    /// A class has no member that a protocol it's judged structurally below
    /// requires
    MissingMember(MemberKey),
    /// A class's member is a different kind than a protocol's, each described
    /// as [`super::RequirementKind::Changed`] describes it
    ChangedMember {
        key: MemberKey,
        provided: &'static str,
        required: &'static str,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Issue {
    Residual(Residual),
    Contradiction(Contradiction),
}

impl From<Residual> for Issue {
    fn from(value: Residual) -> Self {
        Self::Residual(value)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Step {
    /// A type argument by its index, relating the parent's expected argument
    /// below its actual one if `reversed`, as for a contravariant binder
    Argument {
        index: usize,
        reversed: bool,
    },
    /// A function's parameter list, related contravariantly
    Parameters,
    /// A call's arguments below its callee's parameter list
    Arguments,
    Return,
    /// A function's ambient input channel, related contravariantly
    Input,
    /// A function's ambient output channel, related contravariantly
    Output,
    IntrinsicBacking(Intrinsic),
    BoundPropagation,
    Assignment,
    UnionMember(usize),
    /// A rigid reduced to its written bound, or a rest's shape
    RigidBound,
    /// An omitted ambient channel's rigid reduced to a gradual unit's `Unknown`
    ImplicitBound,
    /// A schema item's positional type, keyed value or included schema
    Item(usize),
    /// A schema item's key
    Key(usize),
    /// The items a rest takes at a call, as the values it holds, with the index
    /// of each one's argument
    Rest(alias::Box<[usize]>),
    /// An item that may repeat and what follows it, below a schema family as
    /// it stands before the item, with the index of each one's argument as
    /// for [`Step::Rest`]
    Repeat(alias::Box<[usize]>),
    /// A schema family's application that ends a schema, below the application
    /// a case of the family goes on as after its items
    Follows,
    /// An item an `AssignItem`'s key selects, by its index among them
    Selected(usize),
    /// A quantified type's body under fresh variables for its binders
    Instantiation,
    /// A fresh variable below its binder's bound
    InstantiationBound(usize),
    /// A quantified type's body under skolems for its binders
    Skolemization,
    /// A skolem reduced to its binder's bound
    SkolemBound,
    /// A rigid or skolem reduced to a bound implied by an item projection
    /// selecting by it
    ImpliedBound,
    /// A skolem outside a variable's scope replaced by its bound, as the
    /// variable's lower bound
    Promotion,
    /// A callable value's signature by its index among those it's called with,
    /// below a function type or called in its place, chosen by trials
    Callable(usize),
    /// An overloaded function's signature by its index among its overloads,
    /// chosen by trials
    Overload(usize),
    /// A metatype related as the `Type[C]` it reaches
    Metatype,
    /// A restriction that can't be evaluated reduced to its schema, which it
    /// is if it holds
    Restricted,
    /// A repeated schema with a rigid count widened to any count, `{*T}`
    Repeated,
    /// The empty schema below a schema that must admit it, once it's solved
    Empty,
    /// A schema variable's lower bound below the lanes its items can occupy
    Lanes,
    /// A class's member below the one a protocol it's judged structurally
    /// below requires, or above it if `reversed`, as a field's is too
    Member {
        key: MemberKey,
        reversed: bool,
    },
    /// A class below a class that a protocol it's judged structurally below
    /// names
    Claimed,
    /// A schema family's case by its index, chosen by trials
    Case(usize),
    /// The schema a case of a schema family matches, by the case's index
    CaseBody(usize),
    /// The application of its family a case builds, below the one a schema is
    /// related to
    CaseResult,
}

impl Step {
    /// Whether the child relates what the parent relates, or a part of it that
    /// holds the same value, as a union's member or a call's argument does,
    /// rather than a type the value is built from, such as a type argument, a
    /// member or a function's part. A lenient obligation's children through
    /// such a step are lenient too (see [`Route::lenient`]).
    pub(super) fn keeps_value(&self) -> bool {
        matches!(
            self,
            Step::UnionMember(_)
                | Step::Arguments
                | Step::Item(_)
                | Step::Rest(_)
                | Step::Repeat(_)
                | Step::Selected(_)
                | Step::BoundPropagation
                | Step::Assignment
                | Step::RigidBound
                | Step::ImplicitBound
                | Step::SkolemBound
                | Step::ImpliedBound
                | Step::Promotion
                | Step::Instantiation
                | Step::Skolemization
                | Step::Callable(_)
                | Step::Overload(_)
                | Step::Restricted
                | Step::Repeated
                | Step::Case(_)
                | Step::CaseBody(_)
        )
    }

    /// Whether the child relates the parent's expected side below its actual
    /// side, as a contravariant position does
    pub(crate) fn reverses(&self) -> bool {
        matches!(
            self,
            Step::Argument { reversed: true, .. }
                | Step::Member { reversed: true, .. }
                | Step::Parameters
                | Step::Input
                | Step::Output
        )
    }
}

/// Where an ancestor query ends
#[derive(Clone, Debug)]
pub(crate) enum Reach {
    /// The target, with its arguments
    Reached(Vec<Term>),
    Unreached,
    /// The dynamic type, which reaches anything
    Dynamic,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Dependency {
    pub(crate) obligation: ObligationId,
    pub(crate) step: Step,
    /// For a bound propagation, the obligation that imposed the bound its
    /// parent's is paired with
    pub(crate) partner: Option<Partner>,
}

/// The other parent of a bound propagation `L <: U`, which imposed the bound
/// on the variable `L <: V <: U` pairs with its parent's. Of several that
/// imposed it, it's the earliest recorded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Partner {
    pub(crate) obligation: ObligationId,
    /// Whether it imposed the upper bound, and so gives the child's expected
    /// side, rather than the lower bound and its actual side
    pub(crate) upper: bool,
}

/// How an obligation was reached, which it's interned with
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct Route {
    /// Through a guarded step since the root of the probe it's in (see
    /// [`super::Solver::guards`])
    pub(super) guarded: bool,
    /// From the root of a lenient solver, through steps that keep to the value
    /// it relates (see [`Step::keeps_value`]), so that a union on its actual
    /// side needs only a member that may fit
    pub(super) lenient: bool,
}

/// An edge into an obligation, as [`super::Solver::caller_expects`] carries its
/// parent's sides along it and [`super::Solver::reaching`] walks it back
#[derive(Clone, Copy, Debug)]
pub(super) struct Link {
    pub(super) parent: ObligationId,
    pub(super) carry: Carry,
    /// Whether it's an assignment's, which a diagnostic's path takes only
    /// where no other reaches
    pub(super) assignment: bool,
}

/// Which of an obligation's sides can come from elsewhere than a binder's
/// bound, by its parent's (see [`super::Solver::caller_expects`])
#[derive(Clone, Copy, Debug)]
pub(super) enum Carry {
    /// An instantiated binder's bound gives the expected side, and the actual
    /// side can come from anywhere
    Bound,
    /// The parent's sides
    Same,
    /// The parent's sides, swapped
    Reversed,
    /// A bound propagation's: one side from the parent and the other from the
    /// obligation that imposed the bound it pairs with
    Partner(Partner),
}

impl Link {
    pub(super) fn new(parent: ObligationId, step: &Step, partner: Option<Partner>) -> Self {
        let carry = match (step, partner) {
            (Step::InstantiationBound(_), _) => Carry::Bound,
            (_, Some(partner)) => Carry::Partner(partner),
            (step, None) if step.reverses() => Carry::Reversed,
            _ => Carry::Same,
        };
        Self {
            parent,
            carry,
            assignment: *step == Step::Assignment,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) enum State {
    Pending,
    Reduced,
    Issue(Issue),
}

/// What a walk of [`super::Solver::variances`] is for, which decides where it looks
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Walk {
    /// What raising a term could raise: not a function's inputs, which whatever
    /// supplies the function takes from its expected type, nor an item
    /// projection's key, since a value can't choose the key that selects it
    Raised,
    /// What a literal would lock in: a function's inputs too, and an item
    /// projection's key
    Locked,
}

impl Walk {
    /// Whether a function's parameters and channels are walked, contravariantly
    pub(super) fn inputs(self) -> bool {
        self == Self::Locked
    }

    /// Whether an item projection's key is walked, at its variance
    pub(super) fn keys(self) -> bool {
        self != Self::Raised
    }
}

/// What a solver records of an obligation's processing. The relation is the
/// obligation's identity, kept apart.
pub(super) struct ObligationLayer {
    pub(super) state: Cell<State>,
    pub(super) queued: Cell<bool>,
    // Child obligation IDs and labeled steps used as current proof premises.
    // Replaced on reprocessing; `dependencies` retains historical edges for diagnostics.
    pub(super) active: RefCell<Vec<(ObligationId, Step)>>,
    pub(super) dependencies: MonoVec<Dependency>,
    /// The child and step of each of `dependencies`, once there are
    /// [`INDEXED_EDGES`] of them, and unset until then
    pub(super) edges: OnceCell<Box<MonoHashSet<(ObligationId, Step), FxBuildHasher>>>,
    /// The edges into it, as `dependencies` records them from their parents
    pub(super) parents: MonoVec<Link>,
}

/// How many edges a layer records from an obligation before it indexes them.
/// Most obligations have a few, which a scan finds sooner than a hash does.
const INDEXED_EDGES: usize = 16;

impl ObligationLayer {
    /// Whether it records `edge`, to a child by a step
    pub(super) fn records(&self, edge: &(ObligationId, Step)) -> bool {
        match self.edges.get() {
            Some(edges) => edges.contains(edge),
            None => self
                .dependencies
                .iter()
                .any(|d| d.obligation == edge.0 && d.step == edge.1),
        }
    }

    /// Record `edge`, which it doesn't
    pub(super) fn record(&self, edge: (ObligationId, Step), partner: Option<Partner>) {
        let (obligation, step) = edge.clone();
        self.dependencies.push(Dependency {
            obligation,
            step,
            partner,
        });
        if let Some(edges) = self.edges.get() {
            let _ = edges.try_insert(edge);
        } else if self.dependencies.len() >= INDEXED_EDGES {
            let edges = Box::<MonoHashSet<_, _>>::default();
            for d in self.dependencies.iter() {
                let _ = edges.try_insert((d.obligation, d.step.clone()));
            }
            let _ = self.edges.set(edges);
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Diagnostic {
    pub(crate) issue: Issue,
    /// Root-to-leaf path; each node retains its relation and reduction metadata.
    pub(crate) path: Vec<ObligationId>,
    /// The edge the path takes into each node after the root, as one parent
    /// can reach a child by several
    pub(crate) edges: Vec<Dependency>,
}

/// A contradiction and the derivation path to it, resolved where it was found
#[derive(Clone, Debug)]
pub(crate) struct Contradicted {
    pub(crate) contradiction: Contradiction,
    pub(crate) path: alias::Box<[Node]>,
}

/// An obligation on a contradiction's path, as diagnostics read it
#[derive(Clone, Debug)]
pub(crate) struct Node {
    pub(crate) obligation: ObligationId,
    /// How this node derives from the previous one: `None` at the root, or where
    /// no dependency edge was recorded
    pub(crate) step: Option<Step>,
    /// A subtype's sides, each `None` where it doesn't reify; `None` for a call
    pub(crate) sides: Option<(Option<TypeId>, Option<TypeId>)>,
    /// Its actual side as what's found of it so far, where that doesn't reify
    /// itself: each unsolved variable as the join of its lower bounds
    pub(crate) found: Option<TypeId>,
    /// What a diagnostic shows of each side in place of what it reifies as,
    /// lower then upper, from the step to the next node: of a side that doesn't
    /// reify itself, the bound a bound propagation pairs with it, and of a write
    /// through a key that selects several items, the item it goes on to
    pub(crate) bounds: (Option<TypeId>, Option<TypeId>),
    /// Where its sides come from in source, as the path carries its root's
    /// (see [`super::Solver::carry`])
    pub(crate) origins: Provenance,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Status {
    Proven,
    Contradicted,
    Unresolved,
}

#[derive(Clone, Debug)]
pub(crate) struct Outcome {
    pub(crate) constraint: ConstraintId,
    pub(crate) status: Status,
    pub(crate) diagnostics: Vec<Diagnostic>,
    /// Where its constraint's sides come from
    pub(crate) provenance: Provenance,
}

impl Outcome {
    /// The primary residual explaining why this outcome remained unresolved,
    /// preferring `Residual::Unsupported` when present.
    pub(crate) fn primary_residual(&self) -> Residual {
        let residuals = self
            .diagnostics
            .iter()
            .filter_map(|diagnostic| match diagnostic.issue {
                Issue::Residual(residual) => Some(residual),
                Issue::Contradiction(_) => None,
            });
        residuals
            .clone()
            .find(|residual| matches!(residual, Residual::Unsupported(_)))
            .or_else(|| residuals.clone().next())
            .unwrap_or(Residual::Unsupported("no reason recorded"))
    }
}

#[derive(Debug)]
pub(super) struct Root {
    pub(super) obligation: ObligationId,
    pub(super) provenance: Provenance,
    /// Whether it bounds what a rule's result is expected to be (see
    /// [`super::Solver::expect`])
    pub(super) expectation: bool,
    /// Whether it bounds an argument held back by what it's expected to be
    /// (see [`super::Solver::seed`])
    pub(super) seed: bool,
}

/// Maps each distinct bound term to the obligations that introduced it. Several
/// obligations can impose the same bound; retain each so derived contradictions
/// remain reachable from every contributing constraint's diagnostic root.
/// Both terms and their source sets grow monotonically, independently of the
/// variable's committed assignment.
pub(super) type BoundSet = MonoHashMap<Term, Members<ObligationId>, FxBuildHasher>;

/// How many members a set holds before it indexes them
const INDEXED_MEMBERS: usize = 16;

/// A set that only grows, in the order its members were added. Most hold a
/// few, so it searches them in order, and indexes them once there are
/// [`INDEXED_MEMBERS`].
pub(super) struct Members<T> {
    items: MonoVec<T>,
    index: OnceCell<Box<MonoHashSet<T, FxBuildHasher>>>,
}

impl<T> Default for Members<T> {
    fn default() -> Self {
        Self {
            items: MonoVec::new(),
            index: OnceCell::new(),
        }
    }
}

impl<T: Copy + Eq + Hash> Members<T> {
    pub(super) fn contains(&self, member: &T) -> bool {
        match self.index.get() {
            Some(index) => index.contains(member),
            None => self.items.iter().any(|item| item == member),
        }
    }

    /// Add a member, returning whether it wasn't one
    pub(super) fn insert(&self, member: T) -> bool {
        if self.contains(&member) {
            return false;
        }
        self.items.push(member);
        if let Some(index) = self.index.get() {
            let _ = index.try_insert(member);
        } else if self.items.len() >= INDEXED_MEMBERS {
            let index = Box::<MonoHashSet<_, _>>::default();
            for &item in self.items.iter() {
                let _ = index.try_insert(item);
            }
            let _ = self.index.set(index);
        }
        true
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &T> {
        self.items.iter()
    }
}

/// What role an inference variable plays, fixed when it's created
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum VariableRole {
    /// An ordinary inference variable
    Ordinary,
    /// An empty literal's open part, which only what the literal is in decides
    /// (see [`super::Solver::infer_fresh`])
    Fresh,
    /// A call's result, which what the call reaches gives (see
    /// [`super::Solver::infer_result`])
    Result,
    /// What a split leaves of a variable beside a rigid, which is the least its
    /// bounds allow (see [`super::Solver::split`])
    Remainder,
}

/// What an inference variable is, fixed when it's created
pub(super) struct Variable {
    pub(super) kind: Kind,
    /// For a schema variable, the lanes its items can occupy
    pub(super) lanes: Rest,
    /// The scope it was created in, which bounds the skolems it may take
    pub(super) scope: ScopeId,
    pub(super) role: VariableRole,
}

bitflags::bitflags! {
    /// What a variable's resolution has recorded of it, which only accumulates
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub(super) struct VariableFlags: u8 {
        /// Its assignment is a default rather than forced
        const DEFAULTED = 1 << 0;
        /// A default keeps its literals, as an item projection's key does
        const EXACT = 1 << 1;
        /// It has taken its fallback (see [`super::Solver::fall_back`])
        const FELL_BACK = 1 << 2;
        /// It instantiates a binder of a call or a quantified type (see
        /// [`super::Solver::unconstrained`])
        const BINDER = 1 << 3;
        /// It's inside a structure related to the dynamic type (see
        /// [`super::Solver::dynamic`])
        const DYNAMIC = 1 << 4;
    }
}

/// A variable's resolution, independent of accumulated bounds
#[derive(Clone, Default)]
pub(super) struct VariableState {
    /// The solution: a closed type, or a term holding skolems of the scopes it
    /// sees. Either way it holds no unsolved variable, so assignments can't cycle.
    pub(super) assignment: Cell<Option<Term>>,
    pub(super) flags: Cell<VariableFlags>,
    /// The default of the binder it instantiates, which it takes when nothing
    /// bounds it from below
    pub(super) fallback: Cell<Option<Term>>,
}

impl VariableState {
    pub(super) fn has(&self, flag: VariableFlags) -> bool {
        self.flags.get().contains(flag)
    }

    pub(super) fn mark(&self, flag: VariableFlags) {
        self.flags.set(self.flags.get() | flag);
    }
}

/// What a solver records of a variable: its resolution, and what it adds to
/// the sets that only grow
#[derive(Default)]
pub(super) struct VariableLayer {
    pub(super) state: VariableState,
    pub(super) bounds: BoundSets,
    pub(super) support: Members<ObligationId>,
    pub(super) subscribers: Members<ObligationId>,
    /// The variables whose bounds hold this one
    pub(super) watchers: Members<InferVarId>,
}

/// What reifying a bound gave, and how many unsolved variables it then held
pub(super) type Reification = (usize, Result<TypeId, Residual>);

/// A rigid or skolem, known only by its bounds
#[derive(Clone, Copy)]
pub(super) enum Abstract {
    Rigid(TypeId),
    Skolem(SkolemId),
}

/// A binder of a quantified type on the right, held abstract while its body is
/// related (see [`super::Solver::skolemization`])
pub(super) struct Skolem {
    pub(super) kind: Kind,
    pub(super) binding: Binding,
    /// The binder's bound in the skolemization's environment, or a rest binder's
    /// shape. Set once the environment exists.
    pub(super) bound: Cell<Option<Term>>,
    /// The bounds the quantified body's item projections imply (see
    /// [`Database::implied_bounds`]). Never declared, so they don't affect
    /// variance.
    pub(super) implied: MonoVec<Term>,
    /// Its bound over what stands for it there, if its bound maps over it (see
    /// [`Database::standin`]). Set with its bound.
    pub(super) standin: Cell<Option<Term>>,
    pub(super) scope: ScopeId,
}

/// A skolemization's extent: its skolems are visible to variables of this scope
/// and the scopes inside it. The root scope has no skolems.
pub(super) struct Scope {
    pub(super) parent: ScopeId,
    pub(super) depth: usize,
}

/// Accumulated constraints on one inference variable `V`, as one solver
/// records them
#[derive(Default)]
pub(super) struct BoundSets {
    /// Each key `L` imposes `L <: V`.
    pub(super) lower: BoundSet,
    /// Each key `U` imposes `V <: U`.
    pub(super) upper: BoundSet,
}

impl BoundSets {
    pub(super) fn side(&self, lower: bool) -> &BoundSet {
        if lower { &self.lower } else { &self.upper }
    }
}

/// A variable's bounds, in the order they were first imposed
#[derive(Default)]
pub(crate) struct Bounds {
    pub(super) lower: Vec<Term>,
    pub(super) upper: Vec<Term>,
}

impl Bounds {
    pub(crate) fn lower(&self) -> impl Iterator<Item = Term> + '_ {
        self.lower.iter().copied()
    }

    pub(crate) fn upper(&self) -> impl Iterator<Item = Term> + '_ {
        self.upper.iter().copied()
    }
}

/// Where each table's own entries begin: the IDs below are the parent's
/// (#900). A solver that isn't nested owns them all.
#[derive(Clone, Copy, Default)]
pub(super) struct Bases {
    pub(super) variables: usize,
    pub(super) obligations: usize,
    pub(super) environments: usize,
    pub(super) skolems: usize,
    pub(super) scopes: usize,
}

/// How deeply a solver's traversals may recurse, unless a caller says otherwise
pub(super) const DEPTH: usize = 256;

/// A nominal declaration with interpreted arguments and the environment used
/// to expose its declared supertypes. Declaration identity remains opaque.
#[derive(Clone, Debug)]
pub(super) struct Nominal {
    pub(super) declaration: DeclId,
    pub(super) arguments: Vec<Term>,
    pub(super) environment: EnvironmentId,
}

/// What an MRO walk visits
pub(super) enum Visited<'a> {
    Nominal(&'a Nominal),
    /// A supertype that isn't nominal
    Structural,
}

/// Whether a written or applied metatype constructor is `Meta` or `Impl`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MetaForm {
    Meta,
    Impl,
}

/// Which supertypes a walk or conformance check follows
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Supertypes {
    /// Both runtime-inherited and claimed supertypes (e.g. protocols)
    All,
    /// Only supertypes the runtime inherits from (classes)
    Runtime,
}

impl Supertypes {
    pub(super) fn from_runtime(runtime: bool) -> Self {
        match runtime {
            true => Self::Runtime,
            false => Self::All,
        }
    }

    pub(super) fn runtime_only(self) -> bool {
        self == Self::Runtime
    }
}

/// Whether conformance is checked for a declared supertype or structurally
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Conformance {
    Declared,
    Structural,
}

/// Options controlling an MRO traversal that tracks whether every edge is
/// runtime-inherited
#[derive(Clone, Copy, Debug)]
pub(super) struct MroWalk {
    pub(super) supertypes: Supertypes,
    pub(super) inherited: bool,
}

/// Options controlling how a variable default is chosen
#[derive(Clone, Copy, Debug)]
pub(super) struct DefaultOptions {
    pub(super) decay: bool,
    pub(super) open: bool,
}

/// The outer form of a term after resolving environment references, exposing
/// transparent declarations, and instantiating supported applications. Children
/// remain contextual terms rather than recursively normalized types. Nominal
/// declarations stay opaque; unapplied quantifiers remain structural.
#[derive(Clone, Debug)]
pub(super) enum Head {
    Infer(InferVarId),
    Skolem(SkolemId),
    Structural(TypeView),
    Nominal(Nominal),
    /// A class's metatype, with the class applied to its arguments
    Meta(Nominal),
    /// What `impl` gives for a class's object, with the class applied to its
    /// arguments
    Impl(Nominal),
}
