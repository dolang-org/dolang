//! A deliberately incomplete subtype engine over a sealed declaration database.
//!
//! Views capture immutable substitution environments. Append-only bounds constrain
//! inference variables; separate assignments commit fully resolved solutions,
//! either forced or defaulted at the caller's request. Assignments wake dependent
//! judgments without rewriting stored terms.
//!
//! Subtype judgments assume well-formed inputs. Callers must establish generic
//! argument bounds and validate declaration bodies and supertypes under their
//! binder assumptions. Nested declarations have their captured binders lambda-lifted
//! and are closed outside their own binder groups. Exposure performs substitution
//! without rechecking bounds or scanning declarations for free references.
//!
//! A declaration is checked by assuming it: its binders become rigids, whose bounds
//! are the only binder bounds taken as facts. Those include the bounds its item
//! projections imply (see [`Database::implied_bounds`]), which instantiation
//! establishes as it does declared ones. Any other declaration's rigid has
//! escaped its check.
//!
//! # Terms
//!
//! A term is an inference variable or a [`TypeView`]: a canonical type with an
//! interned environment, a chain of frames each substituting one binder group.
//! A substitution keeps its own environment, so open arguments and nested
//! quantifiers need neither inference IDs in canonical types nor eager
//! rebuilding. Resolving a free reference switches to its replacement's
//! environment. Exposing a declaration resets to its empty defining
//! environment, and instantiating it extends that with the arguments. No
//! solver ID ever enters the canonical database: [`Solver::reify`] rebuilds a
//! fully resolved view, and an unsolved variable leaves a residual.
//!
//! # Quantifiers and scopes
//!
//! A quantifier on the left is instantiated: each binder gets a fresh variable,
//! bounded by its binder's bound, recorded per obligation so reprocessing makes
//! no new ones. A quantifier on the right is skolemized: its body must hold for
//! every choice, so it must hold for fresh skolems, which never leave the
//! solver. Each skolemization opens a scope inside the obligation's innermost
//! one. A variable sees only the skolems of its own scope and those around it.
//! An escaping lower bound that is a whole skolem is promoted to the skolem's
//! bound, and any other escaping bound leaves its judgment residual. A
//! solution holding skolems is chosen only by identity, never joined or
//! probed. At quiescence the solver settles its scopes' variables itself,
//! innermost first; the root scope's are left to the caller unless the solver
//! is closed. A quantified type on the right of a variable or a class instance
//! is residual, since that would need impredicative instantiation.
//!
//! # Fixed point and commitment
//!
//! Obligations are interned by their operands and environments, and can be
//! reduced again. Each has a replaceable current reduction and subscribes to
//! the variables it mentions, which queue it when they're assigned. Reduction
//! and candidate evaluation alternate until neither has work. Adding a
//! constraint resumes the fixed point, and an unchanged solve does nothing.
//!
//! A variable is assigned in one of two ways:
//!
//! - **Forced**: the join of its reifiable lower bounds, `C`, is admitted by
//!   every reifiable upper bound and proved below one of them, so the bounds
//!   force `C`. A bound holding the dynamic type admits `C` but never forces
//!   it, since consistency isn't antisymmetric. So forcing never assigns
//!   `Unknown`.
//! - **Defaulted**, at the caller's request ([`Solver::default`]): the join of
//!   its lower bounds once they are all solved. `Unknown` among them makes it
//!   `Unknown`. A type variable with no lower bound is never defaulted. A
//!   default decays fresh literals unless that would break a bound. Rules
//!   decay only where a literal would lock in ([`Solver::locked`]), and
//!   [`Solver::raised`] helps a caller choose what to default.
//!
//! Defaulted assignments are marked, so a contradiction through one is
//! reported as an inference choice. An occurs check labels judgments that
//! wait on a variable whose candidate would contain itself.
//!
//! # Outcomes and reporting
//!
//! Each root is proven, contradicted or residual; quiescence alone proves
//! nothing. A work budget covers the solver's lifetime, forks and probes
//! included, and exhausting it ([`Residual::Exhausted`]) leaves everything
//! pending undecided. A structural limit ([`Residual::Limit`]) leaves only the
//! judgment that reached it undecided.
//!
//! A root carries origins for its actual and expected sides, and obligations
//! keep historical labeled edges, so a contradiction is explained along a path
//! to every root it reaches. A path without an assignment edge is preferred. A
//! contravariant step swaps which side is which. A root made by
//! [`Solver::expect`] bounds what a rule's result is expected to be, and a
//! contradiction derived from it ([`Solver::derived`]) is left to whatever set
//! the expectation, which reads the result apart from it
//! ([`Solver::reify_apart`]).

use std::{
    cell::{Cell, OnceCell, RefCell},
    hash::Hash,
    ops::ControlFlow::{self, Break, Continue},
    rc::Rc,
    sync::Arc,
};

use dolang_util::{
    alias, intern,
    mono::{MonoHashMap, MonoHashSet, MonoVec},
    sort::SortDyn,
};
use rustc_hash::{FxBuildHasher, FxHashMap, FxHashSet};

use crate::{
    diag,
    typeck::{
        flow::Misfit,
        settings::{STRICT, Settings, Unions},
        r#type::UnitSpan,
    },
};

use super::r#type::{
    Argument, Binder, Binding, BoundRef, Database, DeclId, DeclKind, Element, FieldAccess,
    Function, Intrinsic, Kind, Literal, Mapping, MemberKey, Multiplicity, Promotion, Rest,
    Restriction, SchemaItem, SymbolId, Type, TypeId, UnionMember, Variance,
};

/// A member of a generic class's object, as it's looked up
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct GenericMember {
    class: DeclId,
    /// The class whose private member it is, if any
    private: Option<DeclId>,
    key: MemberKey,
    /// Whether it's reached through `impl`
    implementation: bool,
    /// Whether only what the runtime inherits is searched
    runtime: bool,
}

macro_rules! id {
    ($name:ident) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub(crate) struct $name(u32);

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
    fn child(self, ty: TypeId) -> Term {
        Term::View(Self { ty, ..self })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Environment {
    parent: EnvironmentId,
    group: Vec<Term>,
}

/// What an obligation's inversion of a mapping created: the environment of its
/// item variables, and the view of the mapping it found them for
#[derive(Clone, Copy, Debug)]
struct Inversion {
    variables: EnvironmentId,
    mapping: TypeView,
}

/// What tells apart the item variables of inversions: the packs a mapping is
/// over, the lanes and number of the items it must admit, and the scope the
/// variables are in
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct PackItems {
    packs: Box<[Term]>,
    lanes: Rest,
    count: usize,
    scope: ScopeId,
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
    /// A call of a callee (see [`Solver::constrain_call`])
    Call(Call),
    /// A schema that admits no items, once it's solved: an empty dict's (see
    /// [`Solver::constrain_empty`])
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
    /// in number (see [`Solver::assignment_hub`])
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
    const NONE: Provenance = Provenance {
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
    /// none is chosen (see [`Solver::trial`]). A limitation: an annotation may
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

/// What relating a [`Type::Unsupported`] stand-in is
const UNREPRESENTED: Residual = Residual::Unsupported("a type the checker can't represent yet");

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
    /// the function type it's related to (see [`Solver::rejections`] for why)
    NoOverload,
    /// A schema fits no case of a schema family (see [`Solver::rejections`] for
    /// why)
    NoCase(DeclId),
    /// A class that doesn't name a trivial protocol is below it, which only a
    /// declared edge makes it (see [`Database::trivial_protocol`])
    Nominal,
    /// A class has no member that a protocol it's judged structurally below
    /// requires
    MissingMember(MemberKey),
    /// A class's member is a different kind than a protocol's, each described
    /// as [`RequirementKind::Changed`] describes it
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
    fn keeps_value(&self) -> bool {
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
    /// [`Solver::guards`])
    guarded: bool,
    /// From the root of a lenient solver (see [`Solver::lenient`]), through
    /// steps that keep to the value it relates (see [`Step::keeps_value`]), so
    /// that a union on its actual side needs only a member that may fit (see
    /// [`Solver::projections`])
    lenient: bool,
}

/// An edge into an obligation, as [`Solver::caller_expects`] carries its
/// parent's sides along it and [`Solver::reaching`] walks it back
#[derive(Clone, Copy, Debug)]
struct Link {
    parent: ObligationId,
    carry: Carry,
    /// Whether it's an assignment's, which a diagnostic's path takes only
    /// where no other reaches
    assignment: bool,
}

/// Which of an obligation's sides can come from elsewhere than a binder's
/// bound, by its parent's (see [`Solver::caller_expects`])
#[derive(Clone, Copy, Debug)]
enum Carry {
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
    fn new(parent: ObligationId, step: &Step, partner: Option<Partner>) -> Self {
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
enum State {
    Pending,
    Reduced,
    Issue(Issue),
}

/// What a walk of [`Solver::variances`] is for, which decides where it looks
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Walk {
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
    fn inputs(self) -> bool {
        self == Self::Locked
    }

    /// Whether an item projection's key is walked, at its variance
    fn keys(self) -> bool {
        self != Self::Raised
    }
}

/// What a solver records of an obligation's processing. The relation is the
/// obligation's identity, kept apart.
struct ObligationLayer {
    state: Cell<State>,
    queued: Cell<bool>,
    // Child obligation IDs and labeled steps used as current proof premises.
    // Replaced on reprocessing; `dependencies` retains historical edges for diagnostics.
    active: RefCell<Vec<(ObligationId, Step)>>,
    dependencies: MonoVec<Dependency>,
    /// The child and step of each of `dependencies`, once there are
    /// [`INDEXED_EDGES`] of them, and unset until then
    edges: OnceCell<Box<MonoHashSet<(ObligationId, Step), FxBuildHasher>>>,
    /// The edges into it, as `dependencies` records them from their parents
    parents: MonoVec<Link>,
}

/// How many edges a layer records from an obligation before it indexes them.
/// Most obligations have a few, which a scan finds sooner than a hash does.
const INDEXED_EDGES: usize = 16;

impl ObligationLayer {
    /// Whether it records `edge`, to a child by a step
    fn records(&self, edge: &(ObligationId, Step)) -> bool {
        match self.edges.get() {
            Some(edges) => edges.contains(edge),
            None => self
                .dependencies
                .iter()
                .any(|d| d.obligation == edge.0 && d.step == edge.1),
        }
    }

    /// Record `edge`, which it doesn't
    fn record(&self, edge: (ObligationId, Step), partner: Option<Partner>) {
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
    /// (see [`Solver::carry`])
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

#[derive(Debug)]
struct Root {
    obligation: ObligationId,
    provenance: Provenance,
    /// Whether it bounds what a rule's result is expected to be (see
    /// [`Solver::expect`])
    expectation: bool,
    /// Whether it bounds an argument held back by what it's expected to be
    /// (see [`Solver::seed`])
    seed: bool,
}

/// Maps each distinct bound term to the obligations that introduced it. Several
/// obligations can impose the same bound; retain each so derived contradictions
/// remain reachable from every contributing constraint's diagnostic root.
/// Both terms and their source sets grow monotonically, independently of the
/// variable's committed assignment.
type BoundSet = MonoHashMap<Term, Members<ObligationId>, FxBuildHasher>;

/// How many members a set holds before it indexes them
const INDEXED_MEMBERS: usize = 16;

/// A set that only grows, in the order its members were added. Most hold a
/// few, so it searches them in order, and indexes them once there are
/// [`INDEXED_MEMBERS`].
struct Members<T> {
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
    fn contains(&self, member: &T) -> bool {
        match self.index.get() {
            Some(index) => index.contains(member),
            None => self.items.iter().any(|item| item == member),
        }
    }

    /// Add a member, returning whether it wasn't one
    fn insert(&self, member: T) -> bool {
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

    fn iter(&self) -> impl Iterator<Item = &T> {
        self.items.iter()
    }
}

/// What an inference variable is, fixed when it's created
struct Variable {
    kind: Kind,
    /// For a schema variable, the lanes its items can occupy
    lanes: Rest,
    /// The scope it was created in, which bounds the skolems it may take
    scope: ScopeId,
    /// Whether it's an empty literal's open part, which only what the literal
    /// is in decides (see [`Solver::infer_fresh`])
    fresh: bool,
    /// Whether it's a call's result, which what the call reaches gives (see
    /// [`Solver::infer_result`])
    result: bool,
    /// Whether it's what a split leaves of a variable beside a rigid, which is
    /// the least its bounds allow (see [`Solver::split`])
    remainder: bool,
}

bitflags::bitflags! {
    /// What a variable's resolution has recorded of it, which only accumulates
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    struct VariableFlags: u8 {
        /// Its assignment is a default rather than forced
        const DEFAULTED = 1 << 0;
        /// A default keeps its literals, as an item projection's key does
        const EXACT = 1 << 1;
        /// It has taken its fallback (see [`Solver::fall_back`])
        const FELL_BACK = 1 << 2;
        /// It instantiates a binder of a call or a quantified type (see
        /// [`Solver::unconstrained`])
        const BINDER = 1 << 3;
        /// It's inside a structure related to the dynamic type (see
        /// [`Solver::dynamic`])
        const DYNAMIC = 1 << 4;
    }
}

/// A variable's resolution, independent of accumulated bounds
#[derive(Clone, Default)]
struct VariableState {
    /// The solution: a closed type, or a term holding skolems of the scopes it
    /// sees. Either way it holds no unsolved variable, so assignments can't cycle.
    assignment: Cell<Option<Term>>,
    flags: Cell<VariableFlags>,
    /// The default of the binder it instantiates, which it takes when nothing
    /// bounds it from below
    fallback: Cell<Option<Term>>,
}

impl VariableState {
    fn has(&self, flag: VariableFlags) -> bool {
        self.flags.get().contains(flag)
    }

    fn mark(&self, flag: VariableFlags) {
        self.flags.set(self.flags.get() | flag);
    }
}

/// What a solver records of a variable: its resolution, and what it adds to
/// the sets that only grow
#[derive(Default)]
struct VariableLayer {
    state: VariableState,
    bounds: BoundSets,
    support: Members<ObligationId>,
    subscribers: Members<ObligationId>,
    /// The variables whose bounds hold this one
    watchers: Members<InferVarId>,
}

/// What reifying a bound gave, and how many unsolved variables it then held
type Reification = (usize, Result<TypeId, Residual>);

/// A rigid or skolem, known only by its bounds
#[derive(Clone, Copy)]
enum Abstract {
    Rigid(TypeId),
    Skolem(SkolemId),
}

/// A binder of a quantified type on the right, held abstract while its body is
/// related (see [`Solver::skolemization`])
struct Skolem {
    kind: Kind,
    binding: Binding,
    /// The binder's bound in the skolemization's environment, or a rest binder's
    /// shape. Set once the environment exists.
    bound: Cell<Option<Term>>,
    /// The bounds the quantified body's item projections imply (see
    /// [`Database::implied_bounds`]). Never declared, so they don't affect
    /// variance.
    implied: MonoVec<Term>,
    /// Its bound over what stands for it there, if its bound maps over it (see
    /// [`Database::standin`]). Set with its bound.
    standin: Cell<Option<Term>>,
    scope: ScopeId,
}

/// A skolemization's extent: its skolems are visible to variables of this scope
/// and the scopes inside it. The root scope has no skolems.
struct Scope {
    parent: ScopeId,
    depth: usize,
}

/// Accumulated constraints on one inference variable `V`, as one solver
/// records them
#[derive(Default)]
struct BoundSets {
    /// Each key `L` imposes `L <: V`.
    lower: BoundSet,
    /// Each key `U` imposes `V <: U`.
    upper: BoundSet,
}

impl BoundSets {
    fn side(&self, lower: bool) -> &BoundSet {
        if lower { &self.lower } else { &self.upper }
    }
}

/// A variable's bounds, in the order they were first imposed
#[derive(Default)]
pub(crate) struct Bounds {
    lower: Vec<Term>,
    upper: Vec<Term>,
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
struct Bases {
    variables: usize,
    obligations: usize,
    environments: usize,
    skolems: usize,
    scopes: usize,
}

/// How deeply a solver's traversals may recurse, unless a caller says otherwise
const DEPTH: usize = 256;

/// A nominal declaration with interpreted arguments and the environment used
/// to expose its declared supertypes. Declaration identity remains opaque.
#[derive(Clone, Debug)]
struct Nominal {
    declaration: DeclId,
    arguments: Vec<Term>,
    environment: EnvironmentId,
}

/// What an MRO walk visits
enum Visited<'a> {
    Nominal(&'a Nominal),
    /// A supertype that isn't nominal
    Structural,
}

/// The outer form of a term after resolving environment references, exposing
/// transparent declarations, and instantiating supported applications. Children
/// remain contextual terms rather than recursively normalized types. Nominal
/// declarations stay opaque; unapplied quantifiers remain structural.
#[derive(Clone, Debug)]
enum Head {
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

/// All solver IDs are local to this solver and those nested in it, just as type
/// IDs are database-local. A solver nested in another sees its parent's tables
/// and records its own changes, so nothing solved on it reaches the parent (see
/// [`Solver::trial`]).
pub(crate) struct Solver<'db> {
    db: &'db Database,
    /// Where each table's own entries begin. Every table is reached through
    /// accessors that account for it.
    bases: Bases,
    environments: intern::Table<Environment, EnvironmentId>,
    variables: MonoVec<Variable>,
    layers: MonoVec<VariableLayer>,
    /// What it records of its parent's variables, by ID
    overlays: MonoHashMap<usize, VariableLayer, FxBuildHasher>,
    /// The first variable it sees: a closed solver sees only its own
    first_variable: usize,
    /// For each variable, by ID from the first it sees, whether its bounds may
    /// have changed since solving last tried to assign it, and whether
    /// settling tries a default for it (see [`Self::settle`])
    dirty: RefCell<Vec<nest::Mark>>,
    /// The variables and skolems of each term it has walked (see
    /// [`Self::own_leaves`])
    leaves: RefCell<FxHashMap<Term, Rc<[Term]>>>,
    /// What each bound the assignment pass has reified gave, with how many
    /// unsolved variables it held (see [`Self::reify_bound`])
    reified: RefCell<FxHashMap<Term, Reification>>,
    /// The environment each quantifier instantiation created, by the obligation
    /// that instantiated it, so reprocessing reuses its variables
    instantiations: RefCell<FxHashMap<ObligationId, EnvironmentId>>,
    /// The environment of skolems each skolemization created, by the obligation
    /// that skolemized, so reprocessing reuses its skolems
    skolemizations: RefCell<FxHashMap<ObligationId, EnvironmentId>>,
    /// What each inversion of a mapping created, by the obligation that
    /// inverted it and the mapping's lanes, so reprocessing reuses its
    /// variables and derives the same judgments
    inversions: RefCell<FxHashMap<(ObligationId, Rest), Inversion>>,
    /// The item variables inversions created, by the packs they stand for the
    /// items of, so every mapping over the same packs is inverted into the same
    /// variables (see [`PackItems`])
    pack_items: RefCell<FxHashMap<PackItems, EnvironmentId>>,
    /// The remainder variable each split created, by the obligation that split,
    /// so reprocessing reuses it
    splits: RefCell<FxHashMap<ObligationId, Term>>,
    skolems: MonoVec<Skolem>,
    scopes: MonoVec<Scope>,
    // Intern only the relation and its guard bit; processing state and
    // diagnostic edges do not participate in identity and can grow while
    // existing nodes are borrowed.
    relations: MonoVec<(Relation, Route)>,
    obligations: MonoVec<ObligationLayer>,
    /// What it records of its parent's obligations' processing, by ID
    obligation_overlays: MonoHashMap<usize, ObligationLayer, FxBuildHasher>,
    obligation_index: MonoHashMap<(Relation, Route), ObligationId, FxBuildHasher>,
    queue: MonoVec<ObligationId>,
    roots: Vec<Root>,
    /// The obligations it found contradicted or ambiguous, which a diagnostic
    /// walks to, though reprocessing may since have cleared some
    flagged: MonoVec<ObligationId>,
    /// The work budget, shared with the solvers nested in this one
    gas: &'db Gas,
    /// The verdicts of probes shared by the solvers of a flow run, while this one
    /// makes the run's assumptions (see [`Solver::share`])
    verdicts: Option<&'db Verdicts>,
    /// How deeply traversals may recurse
    depth: usize,
    /// The declarations being checked, whose rigids' bounds are assumptions
    scope: FxHashSet<DeclId>,
    /// The rigids an assumed declaration's group is checked under, where they
    /// aren't its own: a binder lifted from an enclosing declaration is that
    /// declaration's rigid (see [`Solver::assume_group`])
    groups: FxHashMap<DeclId, Arc<[TypeId]>>,
    /// How the unit whose code is checked is checked. Without
    /// [`sound_bodies`](Settings::sound_bodies), its body sees an omitted
    /// channel as `Unknown` rather than `Value`, and the solver makes up
    /// `Unknown` where it would otherwise take a sound type or leave the judgment
    /// unresolved: in widening, `meet` and narrowing.
    settings: &'db Settings,
    /// Whether the roots it judges are lenient (see [`Route::lenient`]): not
    /// with [`Unions::All`], nor in probes,
    /// side queries and trials, which stay strict unless a trial is retried
    /// leniently
    lenient: bool,
    /// Whether failed alternatives re-run their trials to explain why none fit.
    /// Disabled inside non-committing child solvers and non-observing flow
    /// passes where rejections are never read.
    explain_rejections: bool,
    /// Each rigid's bounds, once computed
    rigid_bounds: RefCell<FxHashMap<TypeId, Vec<(TypeId, Step)>>>,
    /// Whether the judgments own the root scope's variables, so solving settles
    /// them as it settles a skolem scope's
    closed: bool,
    /// The judgments that need one of their alternatives to hold, by obligation
    alternatives: RefCell<FxHashMap<ObligationId, Alternatives>>,
    /// How each class's object is called, once found: its exact object, or a
    /// `Type` of the class
    constructors: RefCell<FxHashMap<(DeclId, bool), Constructor>>,
    /// Each class's default construction, once found
    default_constructions: RefCell<FxHashMap<DeclId, Option<Option<Signature>>>>,
    /// Each member of a generic class's object, once found
    generic_members: RefCell<FxHashMap<GenericMember, Result<Lookup, Issue>>>,
    /// Whether each declaration's ancestry reaches each protocol as several
    /// instances, once found. It depends on declarations alone, so only the
    /// outermost solver keeps it (see [`Solver::repeated`]).
    repeated: RefCell<FxHashMap<(DeclId, DeclId), bool>>,
    /// The member schemas being found, whose members' types may mention them
    fields_active: RefCell<Vec<(TypeId, FieldAccess)>>,
    /// Whether it makes the assumptions its parent does, so their caches
    /// hold for it too
    inherits: bool,
    /// Whether it's nested in a probe, so its obligations' guard bits count
    /// (see [`Solver::guarded`])
    tracks: bool,
    /// Counts changes to bounds and assignments, so trials rerun only after
    /// what they saw has grown
    generation: Cell<usize>,
    /// The first obligation whose alternatives a trial's fork judges: the
    /// judgments it was forked with are its parent's to judge
    trials_from: usize,
    /// The first variable a trial's fork owns, if it settles the variables it
    /// creates as a closed solver settles the root scope's: nothing outside the
    /// trial sees them
    owned: Option<usize>,
    /// What trials judge in place of a term, as a `do` block whose result
    /// mustn't choose an alternative (see [`Solver::blind`])
    blinded: FxHashMap<Term, Term>,
    /// The solver this one is nested in, if any (#900)
    parent: Option<Parent<'db>>,
    /// Whether a solver nested in this one is live, which nothing may change
    /// this one under
    child: Cell<bool>,
    /// How traces render a type (see [`Solver::named`])
    #[cfg(feature = "debug")]
    names: Option<(&'db dyn super::r#type::Names, super::r#type::Style)>,
    /// How many trials and side queries the solver is nested in, which indents
    /// its traces
    #[cfg(feature = "debug")]
    indent: usize,
}

/// `Solver` is covariant in its database lifetime, which nested solvers that
/// borrow their parent rely on (#900)
fn _covariant<'a, 'b: 'a>(solver: Solver<'b>) -> Solver<'a> {
    solver
}

/// Trace under `typeck.solver`, indented by how deeply the solver is nested
macro_rules! trace {
    ($solver:expr, $($arg:tt)*) => {
        dolang_util::debug_eprintln!(
            topic: "typeck.solver",
            "{:indent$}{}",
            "",
            format_args!($($arg)*),
            indent = 2 * $solver.indent
        )
    };
}

/// How [`Solver::reify_scoped`] takes an unsolved variable: as the join of its
/// lower bounds, leaving out those that only the obligations in `apart` imposed,
/// and if `open`, as the dynamic type when none is left. A solved variable that
/// one of them bounds from below is found the same way: what it's solved as took
/// that bound in.
#[derive(Clone, Copy)]
struct Reified<'a> {
    apart: &'a FxHashSet<ObligationId>,
    open: bool,
}

impl<'db> Solver<'db> {
    /// A solver whose work is charged to `gas`
    pub(crate) fn new(db: &'db Database, gas: &'db Gas) -> Self {
        Self::with_depth(db, gas, DEPTH)
    }

    /// [`Self::new`], with traversals recursing at most `depth` deep
    pub(crate) fn with_depth(db: &'db Database, gas: &'db Gas, depth: usize) -> Self {
        assert!(db.is_sealed(), "solver requires a sealed database");
        let environments = intern::Table::new();
        environments.id_owned(Environment {
            parent: EnvironmentId::new(0),
            group: vec![],
        });
        let scopes = MonoVec::new();
        scopes.push(Scope {
            parent: ScopeId::new(0),
            depth: 0,
        });
        Self {
            db,
            bases: Bases::default(),
            environments,
            variables: MonoVec::new(),
            layers: MonoVec::new(),
            overlays: MonoHashMap::default(),
            first_variable: 0,
            dirty: RefCell::new(Vec::new()),
            leaves: RefCell::default(),
            reified: RefCell::default(),
            instantiations: RefCell::new(FxHashMap::default()),
            skolemizations: RefCell::new(FxHashMap::default()),
            inversions: RefCell::new(FxHashMap::default()),
            pack_items: RefCell::new(FxHashMap::default()),
            splits: RefCell::new(FxHashMap::default()),
            skolems: MonoVec::new(),
            scopes,
            relations: MonoVec::new(),
            obligations: MonoVec::new(),
            obligation_overlays: MonoHashMap::default(),
            obligation_index: MonoHashMap::default(),
            queue: MonoVec::new(),
            roots: Vec::new(),
            flagged: MonoVec::new(),
            gas,
            verdicts: None,
            depth,
            scope: FxHashSet::default(),
            groups: FxHashMap::default(),
            settings: &STRICT,
            lenient: false,
            explain_rejections: true,
            rigid_bounds: RefCell::new(FxHashMap::default()),
            closed: false,
            alternatives: RefCell::new(FxHashMap::default()),
            constructors: RefCell::new(FxHashMap::default()),
            default_constructions: RefCell::new(FxHashMap::default()),
            generic_members: RefCell::new(FxHashMap::default()),
            repeated: RefCell::default(),
            fields_active: RefCell::default(),
            inherits: true,
            tracks: false,
            generation: Cell::new(0),
            owned: None,
            trials_from: 0,
            blinded: FxHashMap::default(),
            parent: None,
            child: Cell::new(false),
            #[cfg(feature = "debug")]
            names: None,
            #[cfg(feature = "debug")]
            indent: 0,
        }
    }

    /// Render types in traces with `names` in `style`, if `typeck.solver` is traced
    #[cfg(feature = "debug")]
    pub(crate) fn named(
        &mut self,
        names: &'db dyn super::r#type::Names,
        style: super::r#type::Style,
    ) {
        if dolang_util::debug_enabled!("typeck.solver") {
            self.names = Some((names, style));
        }
    }

    /// A term for a trace: its type, if it reifies, and otherwise its type with
    /// its environment's group, `?n` for an unsolved variable, or `!n` for a skolem
    #[cfg(feature = "debug")]
    fn render(&self, term: Term) -> String {
        match term {
            Term::Infer(id) => match self.assignment(id) {
                Some(assigned) => self.render(assigned),
                None => format!("?{}", id.0),
            },
            Term::Skolem(id) => format!("!{}", id.0),
            Term::View(view) => {
                let Some((names, style)) = self.names else {
                    return format!("{view:?}");
                };
                // Rendering mustn't spend the work it limits
                let reified = self.gas.refunded(|| self.reify(term));
                if let Ok(ty) = reified {
                    return self.db.render(ty, names, style);
                }
                let group = self.frame(view.environment).group.clone();
                let group: Vec<String> = group.into_iter().map(|term| self.render(term)).collect();
                let ty = self.db.render(view.ty, names, style);
                format!("{ty} with [{}]", group.join(", "))
            }
        }
    }

    /// A relation for a trace: `actual <: expected`, or a call as
    /// `callee(arguments) -> result`
    #[cfg(feature = "debug")]
    fn render_relation(&self, relation: Relation) -> String {
        match relation {
            Relation::Subtype {
                actual, expected, ..
            } => format!("{} <: {}", self.render(actual), self.render(expected)),
            Relation::Call(call) => {
                let channel = |sigil, term: Option<Term>| {
                    term.map(|term| format!(" {sigil}{}", self.render(term)))
                        .unwrap_or_default()
                };
                format!(
                    "{}({}){}{} -> {}",
                    self.render(call.callee),
                    self.render(call.arguments),
                    channel('<', call.input),
                    channel('>', call.output),
                    self.render(call.result)
                )
            }
            Relation::Empty(schema) => format!("{{}} <: {}", self.render(schema)),
            Relation::Assigned(id) => format!("assignment of {}", self.render(Term::Infer(id))),
            Relation::Case {
                actual,
                expected,
                index,
                ..
            } => format!(
                "{} <: case {index} of {}",
                self.render(actual),
                self.render(expected)
            ),
        }
    }

    /// Declare that no caller will default the root scope's variables, as in a
    /// judgment between two declarations' types. Solving then settles them after
    /// every skolem scope's, as it settles those.
    pub(crate) fn close(&mut self) {
        self.closed = true;
    }

    /// Check `decl`: its rigids' bounds become assumptions. The rigids of any other
    /// declaration have escaped their own check.
    pub(crate) fn assume(&mut self, decl: DeclId) {
        self.scope.insert(decl);
        // A rigid of `decl` no longer escapes
        self.reified.get_mut().clear();
        self.inherits = false;
        self.verdicts = None;
        self.constructors.get_mut().clear();
        self.default_constructions.get_mut().clear();
        self.generic_members.get_mut().clear();
    }

    /// Assume `decl` with its group checked as `rigids`, as a body is: a binder
    /// lifted from an enclosing declaration is that declaration's rigid, so its
    /// own binders' bounds refer to the rigids its body sees
    pub(crate) fn assume_group(&mut self, decl: DeclId, rigids: impl Into<Arc<[TypeId]>>) {
        self.assume(decl);
        self.groups.insert(decl, rigids.into());
        self.rigid_bounds.get_mut().clear();
    }

    /// Skip explaining rejected alternatives whose rejections won't be read
    pub(crate) fn quiet(&mut self) {
        self.explain_rejections = false;
    }

    /// Check the assumed declarations as a unit with `settings` would. Without
    /// sound bodies, an omitted channel's rigid is bounded by `Unknown`, so the
    /// body's use of it is dynamic.
    pub(crate) fn under(&mut self, settings: &'db Settings) {
        self.settings = settings;
        self.lenient = settings.unions() == Unions::Any;
        if !settings.sound_bodies() {
            self.inherits = false;
            self.verdicts = None;
            self.rigid_bounds.get_mut().clear();
        }
    }

    /// Judge the roots constrained from here on strictly, whatever the
    /// settings: a union on the actual side must fit with every member
    pub(crate) fn strictly(&mut self) {
        self.lenient = false;
    }

    /// How the checked unit is checked (see [`Self::under`])
    pub(crate) fn settings(&self) -> &'db Settings {
        self.settings
    }

    /// Share the verdicts of the probes it and the solvers nested in it make
    /// with no probe around them, through `verdicts`, and use those already
    /// there. They hold only while it makes its current assumptions, so
    /// assuming more stops it sharing them.
    pub(crate) fn share(&mut self, verdicts: &'db Verdicts) {
        self.verdicts = Some(verdicts);
    }

    /// A solver nested in this one, whose work is charged to `gas`. Nothing
    /// solved on it reaches this one.
    pub(crate) fn fork<'a>(&'a self, gas: &'a Gas) -> Solver<'a> {
        self.child(Nesting::Fork, gas)
    }

    /// A closed solver for a side query about `class`, its rigids assumed,
    /// spending this one's budget
    pub(super) fn side_query(&self, class: DeclId) -> Solver<'_> {
        let mut solver = self.child(Nesting::Side, self.gas);
        solver.depth = DEPTH;
        solver.assume(class);
        solver
    }

    /// Assume `decl`, and return an environment that interprets its group as its
    /// rigids. Its type, supertypes and members viewed there are what is checked.
    pub(crate) fn rigid_environment(&mut self, decl: DeclId) -> EnvironmentId {
        self.assume(decl);
        let group = self
            .db
            .rigids(decl)
            .into_iter()
            .map(|ty| self.closed(ty))
            .collect();
        self.intern_environment(self.empty_environment(), group)
    }

    /// An environment inside `parent` that interprets the group of `quantified`, a
    /// quantified type viewed there, as skolems bounded by its binders' bounds:
    /// what a type written in its function is checked under. A type that isn't
    /// quantified opens no group.
    pub(crate) fn skolem_environment(
        &mut self,
        parent: EnvironmentId,
        quantified: TypeId,
    ) -> EnvironmentId {
        let Type::Quantified { binders, .. } = self.db.ty(quantified) else {
            return parent;
        };
        let view = TypeView {
            ty: quantified,
            environment: parent,
        };
        let scope = self.enter(self.scope(&[Term::View(view)]).unwrap_or(ScopeId::new(0)));
        self.skolemize(view, binders, scope)
    }

    /// A rigid in scope, and the binder it stands for
    fn rigid(&self, ty: TypeId) -> Result<Option<&Binder>, Residual> {
        let Type::Rigid { decl, slot, .. } = *self.db.ty(ty) else {
            return Ok(None);
        };
        if !self.scope.contains(&decl) {
            return Err(Residual::Escape);
        }
        let Type::Quantified { binders, .. } = self.db.ty(self.db.declaration(decl).ty) else {
            unreachable!("a rigid of a declaration without binders")
        };
        Ok(Some(&binders[usize::from(slot)]))
    }

    /// A rigid's bounds, with the rigids its declaration's group is checked
    /// under for its group (see [`Self::assume_group`]), each with the step
    /// that reduces it to the bound: its binder's bound, then those the item
    /// projections in its declaration's type imply. A rest binder without a
    /// bound is bounded by its rest mode's shape, and an omitted channel by
    /// `Unknown` when checking a gradual unit.
    fn rigid_bounds(&self, ty: TypeId) -> Vec<(TypeId, Step)> {
        if let Some(bounds) = self.cached(|solver| &solver.rigid_bounds, &ty) {
            return bounds;
        }
        let Type::Rigid { decl, slot, .. } = *self.db.ty(ty) else {
            unreachable!()
        };
        let quantified = self.db.declaration(decl).ty;
        let Type::Quantified { binders, .. } = self.db.ty(quantified) else {
            unreachable!("a rigid of a declaration without binders")
        };
        let binder = &binders[usize::from(slot)];
        let owned_rigids;
        let rigids: &[TypeId] = match self.groups.get(&decl) {
            Some(rigids) => rigids,
            None => {
                owned_rigids = self.db.rigids(decl);
                &owned_rigids
            }
        };
        let (declared, step) = match binder.binding {
            Binding::Implicit if !self.settings.sound_bodies() && binder.bound.is_none() => {
                (Some(self.db.unknown()), Step::ImplicitBound)
            }
            Binding::Implicit => (self.db.binder_bound(binder, rigids), Step::ImplicitBound),
            _ => (self.db.binder_bound(binder, rigids), Step::RigidBound),
        };
        let implied = self
            .db
            .implied_bounds(quantified)
            .into_iter()
            .filter(|&(implied, _)| implied == slot)
            .map(|(_, bound)| (self.db.substitute(bound, rigids), Step::ImpliedBound));
        let bounds: Vec<_> = declared
            .map(|bound| (bound, step))
            .into_iter()
            .chain(implied)
            .collect();
        self.rigid_bounds.borrow_mut().insert(ty, bounds.clone());
        bounds
    }

    /// A rigid's or skolem's bounds, each with the step that reduces it to the
    /// bound: its binder's bound, then those its item projections imply
    fn abstract_bounds(&self, of: Abstract) -> Vec<(Term, Step)> {
        match of {
            Abstract::Rigid(ty) => self
                .rigid_bounds(ty)
                .into_iter()
                .map(|(bound, step)| (self.closed(bound), step))
                .collect(),
            Abstract::Skolem(id) => {
                let skolem = self.skolem(id);
                let step = match skolem.binding {
                    Binding::Implicit => Step::ImplicitBound,
                    _ => Step::SkolemBound,
                };
                let declared = skolem.bound.get().map(|bound| (bound, step));
                let implied = skolem
                    .implied
                    .iter()
                    .map(|&bound| (bound, Step::ImpliedBound));
                declared.into_iter().chain(implied).collect()
            }
        }
    }

    /// The first of a rigid's or skolem's bounds, for a rule that reduces it to
    /// just one
    fn abstract_bound(&self, of: Abstract) -> Option<(Term, Step)> {
        self.abstract_bounds(of).into_iter().next()
    }

    /// A rigid's or skolem's bound over what stands for it there, if it is a
    /// schema whose bound maps over it (see [`Database::standin`]). It is below
    /// this, which doesn't refer to it.
    fn standin_bound(&self, of: Abstract) -> Option<Term> {
        match of {
            Abstract::Rigid(ty) => {
                let Type::Rigid { decl, slot, .. } = *self.db.ty(ty) else {
                    unreachable!()
                };
                let Type::Quantified { binders, .. } = self.db.ty(self.db.declaration(decl).ty)
                else {
                    unreachable!("a rigid of a declaration without binders")
                };
                let binder = &binders[usize::from(slot)];
                let standin = self.db.standin(binder, slot)?;
                let mut rigids = self
                    .groups
                    .get(&decl)
                    .map(|rigids| rigids.to_vec())
                    .unwrap_or_else(|| self.db.rigids(decl));
                rigids[usize::from(slot)] = standin;
                Some(self.closed(self.db.substitute(binder.bound?, &rigids)))
            }
            Abstract::Skolem(id) => self.skolem(id).standin.get(),
        }
    }

    /// The bound a rigid or skolem schema is read through where the bound takes
    /// its place: [`Self::standin_bound`]'s if its bound maps over it, and
    /// otherwise its first bound
    fn standing_bound(&self, of: Abstract) -> Option<Term> {
        self.standin_bound(of)
            .or_else(|| self.abstract_bound(of).map(|(bound, _)| bound))
    }

    /// The first bound of a term that is a rigid in scope or a skolem, closed,
    /// with the step that reduces it, or `None` if it's neither or unbounded
    fn closed_abstract_bound(&self, term: Term) -> Result<Option<(TypeId, Step)>, Issue> {
        match self.head(term) {
            Ok(Head::Skolem(id)) => Ok(self
                .abstract_bound(Abstract::Skolem(id))
                .and_then(|(bound, step)| Some((self.reify(bound).ok()?, step)))),
            Ok(Head::Structural(view)) if matches!(self.rigid(view.ty), Ok(Some(_))) => {
                Ok(self.rigid_bounds(view.ty).first().cloned())
            }
            Ok(_) | Err(Issue::Residual(_)) => Ok(None),
            Err(issue) => Err(issue),
        }
    }

    /// Walk a term to the target declaration, carrying substitutions. A rigid in
    /// scope continues through its bound. A protocol reached as several
    /// instances is unreached (see [`Self::repeated`]).
    pub(crate) fn reach(&self, term: Term, target: DeclId) -> Result<Reach, Issue> {
        self.reach_in(term, target, false)
    }

    /// Walk a term to the target declaration as [`Self::reach`] does, but only
    /// through the supertypes the runtime inherits from, so a class claiming a
    /// protocol reaches only what it inherits
    pub(crate) fn inherits(&self, term: Term, target: DeclId) -> Result<Reach, Issue> {
        self.reach_in(term, target, true)
    }

    /// The distinct instances of `class` in `current`'s ancestry, `current`
    /// included, in MRO order. Instances with the same arguments are one.
    fn instances(&self, current: Nominal, class: DeclId) -> Result<Vec<Nominal>, Issue> {
        let mut instances: Vec<(TypeId, Nominal)> = Vec::new();
        self.preorder(current, &mut FxHashSet::default(), 0, &mut |visited| {
            if let Visited::Nominal(found) = visited
                && found.declaration == class
            {
                let ty = self.applied(class, &found.arguments)?;
                if !instances.iter().any(|&(other, _)| other == ty) {
                    instances.push((ty, found.clone()));
                }
            }
            Ok(None::<()>)
        })?;
        Ok(instances.into_iter().map(|(_, found)| found).collect())
    }

    /// Whether `decl`'s ancestry reaches the generic protocol `class` as
    /// several instances, as `Seq[T]` reaches `Index[{*T}]` and
    /// `Index[{(Range[Int]): Seq[T]}]`. Each instance only adds to what its
    /// members require, so such a protocol isn't an ancestor to reach: a
    /// member is found as each instance's merged, and `decl` is judged below
    /// the protocol by its members. Instances that `decl`'s own arguments make
    /// the same are one. A walk that can't decide leaves it reached.
    pub(super) fn repeated(&self, decl: DeclId, class: DeclId) -> bool {
        let db = self.db;
        if decl == class
            || !self.is_protocol(class)
            || !matches!(db.ty(db.declaration(class).ty), Type::Quantified { .. })
        {
            return false;
        }
        let mut root = self;
        while let Some(parent) = root.parent() {
            root = parent;
        }
        if let Some(&repeated) = root.repeated.borrow().get(&(decl, class)) {
            return repeated;
        }
        let several = {
            let solver = self.side_query(decl);
            let group = db
                .rigids(decl)
                .into_iter()
                .map(|ty| solver.closed(ty))
                .collect();
            let environment = solver.intern_environment(solver.empty_environment(), group);
            let instance = solver.view(solver.instance(decl), environment);
            let Ok(Head::Nominal(nominal)) = solver.head(instance) else {
                return false;
            };
            let Ok(instances) = solver.instances(nominal, class) else {
                return false;
            };
            instances.len() > 1
        };
        root.repeated.borrow_mut().insert((decl, class), several);
        several
    }

    fn reach_in(&self, mut term: Term, target: DeclId, runtime: bool) -> Result<Reach, Issue> {
        for depth in 0.. {
            self.depth(depth)?;
            self.spend()?;
            match self.widened_head(term)? {
                Head::Meta(_) | Head::Impl(_) => unreachable!("a metatype is widened"),
                Head::Infer(_) => return Err(Residual::Inference.into()),
                Head::Skolem(id) => match self.abstract_bound(Abstract::Skolem(id)) {
                    Some((bound, _)) => term = bound,
                    None => return Ok(Reach::Unreached),
                },
                Head::Nominal(nominal) => {
                    return Ok(
                        match self.ancestor_in(
                            nominal,
                            target,
                            runtime,
                            &mut FxHashSet::default(),
                            0,
                        )? {
                            Some(found) => Reach::Reached(found.arguments),
                            None => Reach::Unreached,
                        },
                    );
                }
                Head::Structural(view) => match self.db.ty(view.ty) {
                    Type::Unknown(_) => return Ok(Reach::Dynamic),
                    Type::Rigid { .. } => {
                        self.rigid(view.ty)?;
                        match self.abstract_bound(Abstract::Rigid(view.ty)) {
                            Some((bound, _)) => term = bound,
                            None => return Ok(Reach::Unreached),
                        }
                    }
                    _ => return Ok(Reach::Unreached),
                },
            }
        }
        unreachable!()
    }

    pub(crate) fn empty_environment(&self) -> EnvironmentId {
        EnvironmentId::new(0)
    }

    pub(crate) fn environment(&mut self, parent: EnvironmentId, group: Vec<Term>) -> EnvironmentId {
        self.intern_environment(parent, group)
    }

    /// Intern a substitution frame; an empty group introduces no binder depth.
    fn intern_environment(&self, parent: EnvironmentId, group: Vec<Term>) -> EnvironmentId {
        assert!(self.has_environment(parent));
        for &term in &group {
            self.kind(term);
        }
        if group.is_empty() {
            return parent;
        }
        self.intern_frame(Environment { parent, group })
    }

    pub(crate) fn view(&self, ty: TypeId, environment: EnvironmentId) -> Term {
        self.db.ty(ty);
        assert!(self.has_environment(environment));
        Term::View(TypeView { ty, environment })
    }

    pub(crate) fn closed(&self, ty: TypeId) -> Term {
        self.view(ty, self.empty_environment())
    }

    /// The schema of items passed as arguments are
    pub(crate) fn arguments_schema(&self, args: &[(Multiplicity, CallArgument)]) -> Term {
        let mut group = Vec::new();
        let schema = self.arguments(args, &mut group);
        let environment = self.intern_environment(self.empty_environment(), group);
        self.view(schema, environment)
    }

    /// Arguments' schema, with a hole in `group` for each term
    fn arguments(&self, args: &[(Multiplicity, CallArgument)], group: &mut Vec<Term>) -> TypeId {
        let mut slot = |term: Term, kind| hole(self.db, group, term, kind);
        let items: Vec<_> = args
            .iter()
            .map(|&(multiplicity, arg)| SchemaItem {
                multiplicity,
                element: match arg {
                    CallArgument::Positional(term) => Element::Positional(slot(term, Kind::Type)),
                    CallArgument::Keyword(name, term) => Element::Keyed {
                        key: self.db.intern(Type::Literal(Literal::Sym(name))),
                        value: slot(term, Kind::Type),
                    },
                    CallArgument::Pair(key, value) => Element::Keyed {
                        key: slot(key, Kind::Type),
                        value: slot(value, Kind::Type),
                    },
                    CallArgument::Spread(term) => Element::Include(slot(term, Kind::Schema)),
                },
            })
            .collect();
        self.db.intern(Type::Schema(items.into()))
    }

    pub(crate) fn infer(&mut self) -> Term {
        self.fresh(Kind::Type, Rest::All, ScopeId::new(0))
    }

    /// A fresh variable for a call's result. What the signatures the call reaches
    /// give decides it once they're closed, whatever is expected of it: widening
    /// is for what consumes it (see [`Self::assign_results`]).
    pub(crate) fn infer_result(&mut self) -> Term {
        Term::Infer(self.push_variable(Variable {
            kind: Kind::Type,
            lanes: Rest::All,
            scope: ScopeId::new(0),
            fresh: false,
            result: true,
            remainder: false,
        }))
    }

    /// A fresh variable of `kind`. A schema variable's items occupy `lanes`.
    pub(crate) fn infer_kind(&mut self, kind: Kind, lanes: Rest) -> Term {
        self.fresh(kind, lanes, ScopeId::new(0))
    }

    /// A fresh variable for an empty literal's open part: an empty array's
    /// element, or an empty dict's schema. It has no bounds of its own, so
    /// defaulting leaves it to what the literal is in, which takes the least
    /// choice above it (see [`Self::default_with`]).
    pub(crate) fn infer_fresh(&mut self, kind: Kind, lanes: Rest) -> Term {
        let scope = ScopeId::new(0);
        Term::Infer(self.push_variable(Variable {
            kind,
            lanes,
            scope,
            fresh: true,
            result: false,
            remainder: false,
        }))
    }

    fn fresh(&self, kind: Kind, lanes: Rest, scope: ScopeId) -> Term {
        let fresh = false;
        Term::Infer(self.push_variable(Variable {
            kind,
            lanes,
            scope,
            fresh,
            result: false,
            remainder: false,
        }))
    }

    /// A fresh schema variable for what a split leaves (see [`Self::split`])
    fn fresh_remainder(&self, lanes: Rest, scope: ScopeId) -> Term {
        Term::Infer(self.push_variable(Variable {
            kind: Kind::Schema,
            lanes,
            scope,
            fresh: false,
            result: false,
            remainder: true,
        }))
    }

    /// A new scope inside `parent`
    fn enter(&self, parent: ScopeId) -> ScopeId {
        let depth = self.extent(parent).depth + 1;
        self.push_scope(Scope { parent, depth })
    }

    /// The innermost scope of the variables and skolems in `terms`, where what
    /// relating them creates belongs. Scopes that meet are nested, since a
    /// variable never takes a skolem from outside its own.
    fn scope(&self, terms: &[Term]) -> Result<ScopeId, Residual> {
        let mut leaves = FxHashSet::default();
        for &term in terms {
            self.leaves(term, 0, 0, &mut leaves)?;
        }
        let scope = |leaf: &Term| match *leaf {
            Term::Infer(id) => self.variable(id).scope,
            Term::Skolem(id) => self.skolem(id).scope,
            Term::View(_) => unreachable!("a view is not a leaf"),
        };
        Ok(leaves
            .iter()
            .map(scope)
            .max_by_key(|&scope| self.extent(scope).depth)
            .unwrap_or(ScopeId::new(0)))
    }

    /// A committed, fully resolved solution. Bounds remain available independently.
    pub(crate) fn solution(&self, id: InferVarId) -> Option<TypeId> {
        match self.assignment(id)? {
            Term::View(view) if view.environment == self.empty_environment() => Some(view.ty),
            _ => None,
        }
    }

    /// A variable's committed solution as a term, which may hold skolems
    fn assignment(&self, id: InferVarId) -> Option<Term> {
        self.state(id).assignment.get()
    }

    /// Obligations that supported the commitment, retained for diagnostic inspection.
    #[cfg_attr(not(test), expect(dead_code, reason = "used by tests"))]
    pub(crate) fn solution_sources(&self, id: InferVarId) -> impl Iterator<Item = ObligationId> {
        self.support(id).into_iter()
    }

    pub(crate) fn unresolved(&self) -> impl Iterator<Item = InferVarId> + '_ {
        self.variable_ids()
            .filter(|&id| self.assignment(id).is_none())
    }

    /// Whether the work budget has run out
    pub(crate) fn exhausted(&self) -> bool {
        self.gas.is_exhausted()
    }

    /// The alternatives of a union term, flattened, with any transparent
    /// declaration exposed, as a union alias is to its union, and any projection
    /// of one evaluated. `None` if it isn't a union. A projection is no
    /// alternative.
    pub(crate) fn alternatives(&self, term: Term) -> Option<Vec<Term>> {
        let mut alternatives = Vec::new();
        self.collect_alternatives(term, &mut alternatives, false, 0)
            .then(|| alternatives.into_iter().flatten().collect())
    }

    /// [`Self::alternatives`] of a closed type, with `None` among them for a
    /// projection or an alternative that can't be reified
    pub(crate) fn closed_alternatives(&self, ty: TypeId) -> Option<Vec<Option<TypeId>>> {
        self.reified_alternatives(ty, false)
    }

    /// [`Self::closed_alternatives`] of a receiver, a member use of which is made
    /// of each alternative. A projection's use is made of what it evaluates or
    /// widens to (see
    /// [`Self::actual_member`]), as a rigid's is of its bound, so only one
    /// that can't be widened is `None`.
    pub(crate) fn member_alternatives(&self, ty: TypeId) -> Option<Vec<Option<TypeId>>> {
        self.reified_alternatives(ty, true)
    }

    fn reified_alternatives(&self, ty: TypeId, widen: bool) -> Option<Vec<Option<TypeId>>> {
        let mut alternatives = Vec::new();
        if !self.collect_alternatives(self.closed(ty), &mut alternatives, widen, 0) {
            return None;
        }
        let mut closed = Vec::with_capacity(alternatives.len());
        for alternative in alternatives {
            let alternative = alternative.and_then(|term| self.reify(term).ok());
            if !closed.contains(&alternative) {
                closed.push(alternative);
            }
        }
        Some(closed)
    }

    /// Collect a union's alternatives, `None` standing for its projections, or
    /// for those that can't be widened if it `widen`s them. Whether `term` is a
    /// union.
    fn collect_alternatives(
        &self,
        term: Term,
        alternatives: &mut Vec<Option<Term>>,
        widen: bool,
        depth: usize,
    ) -> bool {
        if self.depth(depth).is_err() {
            return false;
        }
        let Ok(Head::Structural(view)) = self.head(term) else {
            return false;
        };
        let Type::Union(members) = self.db.ty(view.ty) else {
            return false;
        };
        if members.is_empty() {
            return false;
        }
        for (index, member) in members.iter().enumerate() {
            let alternative = match *member {
                UnionMember::Type(ty) => Some(view.child(ty)),
                _ if widen => match self.actual_member(view, *member, index) {
                    Ok(Some((taken, _))) => Some(taken),
                    Ok(None) | Err(_) => None,
                },
                _ => None,
            };
            if let Some(term) = alternative
                && self.collect_alternatives(term, alternatives, widen, depth + 1)
            {
                continue;
            }
            if !alternatives.contains(&alternative) {
                alternatives.push(alternative);
            }
        }
        true
    }

    /// The nominal declaration a closed type is, or is an application of, with any
    /// transparent declaration exposed, and its
    /// arguments. `None` if it isn't nominal.
    pub(crate) fn exposed_nominal(&self, ty: TypeId) -> Option<(DeclId, Vec<TypeId>)> {
        let Ok(Head::Nominal(nominal)) = self.head(self.closed(ty)) else {
            return None;
        };
        let arguments = nominal
            .arguments
            .into_iter()
            .map(|argument| self.reify(argument).ok())
            .collect::<Option<_>>()?;
        Some((nominal.declaration, arguments))
    }

    /// What a term is with its unsolved variables left open, when it's an
    /// application whose arguments are closed or unsolved variables, each of
    /// those in a contravariant parameter, as a sink's item is, and, unless
    /// `bounded`, bounded above by nothing but its binder's bound: the
    /// application with a reference at depth 0 to slot `i` for the `i`th
    /// distinct variable, each slot's kind, and the variables. `None` if it
    /// isn't, or no variable is open.
    pub(crate) fn sink_template(
        &self,
        term: Term,
        bounded: bool,
    ) -> Option<(TypeId, Vec<Kind>, Vec<InferVarId>)> {
        let Ok(Term::View(view)) = self.resolve(term) else {
            return None;
        };
        let Type::Apply {
            base,
            ref args,
            kind,
        } = *self.db.ty(view.ty)
        else {
            return None;
        };
        let Type::Decl(decl) = *self.db.ty(base) else {
            return None;
        };
        let Type::Quantified { binders, .. } = self.db.ty(self.db.declaration(decl).ty) else {
            return None;
        };
        if binders.len() != args.len() {
            return None;
        }
        let mut open: Vec<InferVarId> = Vec::new();
        let mut kinds = Vec::new();
        let mut templated = Vec::with_capacity(args.len());
        for (binder, arg) in binders.iter().zip(args.iter()) {
            let ty = match *arg {
                Argument::Positional(ty) => {
                    let child = view.child(ty);
                    match self.resolve(child) {
                        Ok(Term::Infer(id)) => {
                            if binder.variance != Variance::Contravariant {
                                return None;
                            }
                            // What's expected of it says what it is, so
                            // nothing is left for writes to infer
                            if !bounded
                                && (self.bounds(id).upper())
                                    .any(|upper| !self.bound_only(id, upper))
                            {
                                return None;
                            }
                            let slot = match open.iter().position(|&other| other == id) {
                                Some(slot) => slot,
                                None => {
                                    open.push(id);
                                    kinds.push(binder.kind);
                                    open.len() - 1
                                }
                            };
                            self.db.intern(Type::Bound {
                                reference: BoundRef::new(0, slot),
                                kind: binder.kind,
                            })
                        }
                        _ => self.reify(child).ok()?,
                    }
                }
                Argument::Keyword(_, ty) | Argument::Expand(ty) => {
                    self.reify(view.child(ty)).ok()?
                }
            };
            templated.push(match *arg {
                Argument::Positional(_) => Argument::Positional(ty),
                Argument::Keyword(name, _) => Argument::Keyword(name, ty),
                Argument::Expand(_) => Argument::Expand(ty),
            });
        }
        if open.is_empty() {
            return None;
        }
        let body = self.db.intern(Type::Apply {
            base,
            args: templated.into(),
            kind,
        });
        Some((body, kinds, open))
    }

    /// Whether a variable's binder default is bottom, as a family's case gives
    /// a binder nothing constrains
    pub(crate) fn least_fallback(&self, id: InferVarId) -> bool {
        self.fallback(id)
            .is_some_and(|default| self.reify(default) == Ok(self.db.bottom()))
    }

    /// Rebuild a closed canonical type, retaining references owned by local binders.
    pub(crate) fn reify(&self, term: Term) -> Result<TypeId, Residual> {
        self.reify_scoped(term, 0, 0, None)
    }

    /// [`Self::reify`], taking each unsolved variable as the join of its lower
    /// bounds: what's found of it so far, as a diagnostic shows it
    pub(crate) fn reify_found(&self, term: Term) -> Result<TypeId, Residual> {
        let apart = FxHashSet::default();
        self.reify_scoped(
            term,
            0,
            0,
            Some(Reified {
                apart: &apart,
                open: false,
            }),
        )
    }

    /// [`Self::reify_found`], leaving out each lower bound that only the
    /// obligations in `apart` imposed
    pub(crate) fn reify_apart(
        &self,
        term: Term,
        apart: &FxHashSet<ObligationId>,
    ) -> Result<TypeId, Residual> {
        self.reify_scoped(term, 0, 0, Some(Reified { apart, open: false }))
    }

    /// [`Self::reify_apart`], taking an unsolved variable that nothing else bounds
    /// from below as the dynamic type, which says nothing of it
    pub(crate) fn reify_open(
        &self,
        term: Term,
        apart: &FxHashSet<ObligationId>,
    ) -> Result<TypeId, Residual> {
        self.reify_scoped(term, 0, 0, Some(Reified { apart, open: true }))
    }

    /// The obligations that derive from `root`, itself among them, apart from
    /// assignments it makes
    pub(crate) fn derived(&self, root: ObligationId) -> FxHashSet<ObligationId> {
        let mut derived = FxHashSet::default();
        let mut queue = vec![root];
        while let Some(obligation) = queue.pop() {
            if derived.insert(obligation) {
                // A variable's assignment is judged again by what it reaches,
                // which doesn't derive from what assigned it
                let children = self.dependencies(obligation).into_iter();
                let children = children.filter(|dependency| dependency.step != Step::Assignment);
                queue.extend(children.map(|dependency| dependency.obligation));
            }
        }
        derived
    }

    fn reify_scoped(
        &self,
        term: Term,
        local: u32,
        depth: usize,
        // Whether an unsolved variable is the join of its lower bounds (see
        // [`Reified`])
        found: Option<Reified<'_>>,
    ) -> Result<TypeId, Residual> {
        self.depth(depth)?;
        self.spend()?;
        match term {
            Term::Infer(id) => {
                let assignment = self.assignment(id);
                let Some(Reified { apart, open }) = found else {
                    let term = assignment.ok_or(Residual::Inference)?;
                    return self.reify_scoped(term, 0, depth + 1, found);
                };
                let sources = self.bound_sources(id, true);
                let (lower, imposed): (Vec<_>, Vec<_>) = sources
                    .into_iter()
                    .partition(|(_, sources)| sources.iter().any(|source| !apart.contains(source)));
                match assignment {
                    Some(term) if imposed.is_empty() || lower.is_empty() => {
                        self.reify_scoped(term, 0, depth + 1, found)
                    }
                    _ if open && lower.is_empty() => Ok(self.db.unknown_of(self.variable(id).kind)),
                    _ => {
                        let lower = lower
                            .into_iter()
                            .map(|(term, _)| self.reify_scoped(term, 0, depth + 1, found))
                            .collect::<Result<Vec<_>, _>>()?;
                        self.join(self.variable(id).kind, &lower)
                            .ok_or(Residual::Inference)
                    }
                }
            }
            // A skolem has no canonical form; nothing leaves its judgment with one
            Term::Skolem(_) => Err(Residual::Escape),
            Term::View(view) => {
                let ty = self.db.ty(view.ty);
                if let Type::Bound { reference, kind } = *ty {
                    if u32::from(reference.depth) < local {
                        return Ok(view.ty);
                    }
                    let replacement = self.lookup(
                        view.environment,
                        (u32::from(reference.depth) - local) as u16,
                        reference.slot,
                        kind,
                    );
                    // Replacements carry their own context, not the caller's local scope.
                    return self.reify_scoped(replacement, 0, depth + 1, found);
                }
                self.rigid(view.ty)?;
                let mapped = ty.map_children(|child, groups| {
                    self.reify_scoped(view.child(child), local + groups, depth + 1, found)
                })?;
                let reified = self.db.intern(mapped);
                // Item projections and restrictions are evaluated where they're
                // closed
                if local == 0
                    && let Ok(Some(evaluated)) = self.evaluate_items(reified)
                {
                    return Ok(evaluated);
                }
                if local == 0
                    && let Type::Restricted {
                        schema,
                        restriction,
                    } = *self.db.ty(reified)
                    && let Ok(schema) = self.restricted(schema, restriction)
                {
                    return Ok(schema);
                }
                if local == 0
                    && let Type::Fields { target, access } = *self.db.ty(reified)
                    && let Ok(schema) = self.fields(target, access)
                {
                    return Ok(schema);
                }
                Ok(reified)
            }
        }
    }

    /// Collect the variables and skolems a term contains, through its environments
    fn leaves(
        &self,
        term: Term,
        local: u32,
        depth: usize,
        found: &mut FxHashSet<Term>,
    ) -> Result<(), Residual> {
        self.depth(depth)?;
        self.spend()?;
        match term {
            Term::Infer(_) | Term::Skolem(_) => {
                found.insert(term);
            }
            Term::View(view) => {
                let ty = self.db.ty(view.ty);
                if let Type::Bound { reference, kind } = *ty {
                    if u32::from(reference.depth) >= local {
                        let value = self.lookup(
                            view.environment,
                            (u32::from(reference.depth) - local) as u16,
                            reference.slot,
                            kind,
                        );
                        self.leaves(value, 0, depth + 1, found)?;
                    }
                } else {
                    let mut children = Vec::new();
                    ty.visit_children(|child, groups| children.push((child, groups)));
                    for (child, groups) in children {
                        self.leaves(view.child(child), local + groups, depth + 1, found)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn subscribe(&self, obligation: ObligationId) -> Result<(), Residual> {
        let mut leaves = FxHashSet::default();
        match self.relation(obligation) {
            Relation::Subtype {
                actual, expected, ..
            }
            | Relation::Case {
                actual, expected, ..
            } => {
                self.leaves(actual, 0, 0, &mut leaves)?;
                self.leaves(expected, 0, 0, &mut leaves)?;
            }
            // A call waits only on its callee: what it derives waits on the rest
            Relation::Call(call) => self.leaves(call.callee, 0, 0, &mut leaves)?,
            Relation::Empty(schema) => self.leaves(schema, 0, 0, &mut leaves)?,
            Relation::Assigned(_) => {}
        }
        for leaf in leaves {
            let Term::Infer(variable) = leaf else {
                continue;
            };
            self.add_subscriber(variable, obligation);
            if self.assignment(variable).is_some() {
                let hub = self.assignment_hub(variable);
                self.link(hub, obligation, Step::Assignment, None);
            }
        }
        Ok(())
    }

    /// The obligation that stands for an assigned variable's assignment,
    /// linked from each that supported it. What the assignment wakes is linked
    /// from it, rather than from each of those, which would make their number
    /// the product of the two. It's judged as soon as it's made, as it judges
    /// nothing.
    fn assignment_hub(&self, variable: InferVarId) -> ObligationId {
        let key = (
            Relation::Assigned(variable),
            Route {
                guarded: false,
                lenient: false,
            },
        );
        if let Some(hub) = self.interned(&key) {
            return hub;
        }
        let hub = self.push_obligation(key);
        self.progress_mut(hub).state.set(State::Reduced);
        for source in self.support(variable) {
            self.link(source, hub, Step::Assignment, None);
        }
        hub
    }

    fn schedule(&self, id: ObligationId) {
        if !self.progress_mut(id).queued.replace(true) {
            self.queue.push(id);
        }
    }

    /// A closed solver nested in this one, with its scope, spending its budget
    fn nested(&self, nesting: Nesting) -> Result<Solver<'_>, Residual> {
        self.spend()?;
        if self.depth <= 1 {
            return Err(Residual::Limit);
        }
        let mut nested = self.child(nesting, self.gas);
        nested.depth = self.depth - 1;
        Ok(nested)
    }

    /// Closed proof queries cannot create inference bounds or leak alternative
    /// edges. The answer is a query's (see [`Nesting::Probe`]). Only its status
    /// is wanted, so a probe stops at the first contradiction (see
    /// [`Self::quiesce_until`]).
    fn probe(&self, actual: TypeId, expected: TypeId) -> Result<Status, Residual> {
        Ok(self.probe_cycle(actual, expected, None)?.0)
    }

    /// Whether `actual <: expected` holds, for a caller that needs only the
    /// status: a probe, so it stops at the first contradiction. A judgment that
    /// runs out of budget is unresolved, as a solve reports it.
    pub(crate) fn holds(&self, actual: TypeId, expected: TypeId) -> Status {
        self.probe(actual, expected).unwrap_or(Status::Unresolved)
    }

    /// [`Self::probe`], as a premise of `from` if given, and whether an
    /// unresolved result rests on a cycle: a probe of a judgment an enclosing
    /// probe is proving that it may not assume (see [`Self::revisit`]), or a
    /// nested [`Residual::Recursive`] or [`Residual::Cycle`]. Such a cycle is
    /// left unresolved rather than unfolded until the work budget runs out.
    fn probe_cycle(
        &self,
        actual: TypeId,
        expected: TypeId,
        from: Option<ObligationId>,
    ) -> Result<(Status, bool), Residual> {
        let premise = from.map(|obligation| self.guarded(obligation));
        match self.revisit(actual, expected, premise) {
            Revisit::Fresh => {}
            Revisit::Cycle => {
                trace!(self, "probe revisits an enclosing judgment");
                return Ok((Status::Unresolved, true));
            }
            Revisit::Assumed => {
                trace!(self, "probe assumes an enclosing judgment");
                return Ok((Status::Proven, false));
            }
        }
        if let Some(status) = self.verdicts.and_then(|v| v.get(actual, expected)) {
            trace!(self, "probe answered from the cache");
            return Ok((status, false));
        }
        let (status, cycle) = self.prove(actual, expected, premise)?;
        // A probe nested in another may assume or revisit the judgments of
        // those around it (see [`Self::revisit`]), so only an outermost one's
        // verdict holds elsewhere
        if let Some(verdicts) = self.verdicts
            && !self.tracks
            && status != Status::Unresolved
        {
            verdicts.insert(actual, expected, status);
        }
        Ok((status, cycle))
    }

    /// Solve a probe of `actual <: expected` on a nested solver (see
    /// [`Self::probe_cycle`])
    fn prove(
        &self,
        actual: TypeId,
        expected: TypeId,
        premise: Option<bool>,
    ) -> Result<(Status, bool), Residual> {
        let mut proof = self.nested(Nesting::Probe {
            actual,
            expected,
            premise,
        })?;
        proof.constrain(
            proof.closed(actual),
            proof.closed(expected),
            Provenance::probe(),
        );
        if proof.quiesce_until(true).is_some() && !self.gas.is_exhausted() {
            return Ok((Status::Contradicted, false));
        }
        let result = proof.report().remove(0);
        if self.gas.is_exhausted() {
            return Err(Residual::Exhausted);
        }
        if result
            .diagnostics
            .iter()
            .any(|d| d.issue == Residual::Limit.into())
        {
            return Err(Residual::Limit);
        }
        let cycle = result.status == Status::Unresolved
            && result.diagnostics.iter().any(|d| {
                matches!(
                    d.issue,
                    Issue::Residual(Residual::Recursive | Residual::Cycle)
                )
            });
        Ok((result.status, cycle))
    }

    /// The obligations that imposed a bound on a variable whose solution would
    /// refer to itself: a type that's both a lower and an upper bound of it
    /// holds the variable, or one that its bounds make the same, inside it.
    /// Solving doesn't need to know, since a candidate holds no unsolved
    /// variable, so this is found only for a report, once per state.
    ///
    /// Bounds between unsolved variables are kept as imposed (see
    /// [`Self::add_bound`]), so the variables that are the same as one are
    /// those on a cycle with it: its strongly connected component. Every other
    /// bound of one reaches the rest of its component.
    fn cyclic(&self) -> Result<FxHashSet<ObligationId>, Residual> {
        let mut found = FxHashSet::default();
        let mut starts = Vec::new();
        for id in self.variable_ids() {
            if self.assignment(id).is_some() {
                continue;
            }
            let exact = self.exact_bounds(id)?;
            if !exact.is_empty() {
                starts.push((id, exact));
            }
        }
        if starts.is_empty() {
            return Ok(found);
        }
        let components = self.components()?;
        for (id, exact) in starts {
            let mut visiting = FxHashSet::default();
            for term in exact {
                if !self.occurs(
                    components[&id],
                    &components,
                    term,
                    0,
                    false,
                    &mut visiting,
                    0,
                )? {
                    continue;
                }
                let bounds = self.bound_sources(id, true);
                let bounds = bounds.into_iter().chain(self.bound_sources(id, false));
                found.extend(bounds.flat_map(|(_, sources)| sources));
                break;
            }
        }
        Ok(found)
    }

    /// The types that are both a lower and an upper bound of an unsolved
    /// variable and hold an unsolved variable
    fn exact_bounds(&self, id: InferVarId) -> Result<Vec<Term>, Residual> {
        let bounds = self.bounds(id);
        // Only a view in an environment can hold a variable, and most
        // variables lack one on a side, which is found without any work
        let empty = self.empty_environment();
        let may = |terms: &[Term]| {
            let mut terms = terms.iter();
            terms.any(|term| matches!(term, Term::View(view) if view.environment != empty))
        };
        if !may(&bounds.lower) || !may(&bounds.upper) {
            return Ok(Vec::new());
        }
        let open = |terms: &[Term]| -> Result<Vec<Term>, Residual> {
            let mut open = Vec::new();
            for &term in terms {
                let term = self.resolve(term)?;
                let holds = |leaf| match leaf {
                    Term::Infer(_) => Break(()),
                    _ => Continue(()),
                };
                if matches!(term, Term::View(_))
                    && !open.contains(&term)
                    && self.solved_leaves(term, &mut { holds })?.is_break()
                {
                    open.push(term);
                }
            }
            Ok(open)
        };
        let lower = open(&bounds.lower)?;
        if lower.is_empty() {
            return Ok(lower);
        }
        let upper = open(&bounds.upper)?;
        let mut exact = Vec::new();
        for lower in lower {
            for &upper in &upper {
                if self.same(lower, upper)? {
                    exact.push(lower);
                    break;
                }
            }
        }
        Ok(exact)
    }

    /// The strongly connected component of each unsolved variable among the
    /// bounds between them, by Tarjan's algorithm: a number that the variables
    /// on a cycle with it share
    fn components(&self) -> Result<FxHashMap<InferVarId, usize>, Residual> {
        let above = |id: InferVarId| -> Result<std::vec::IntoIter<InferVarId>, Residual> {
            let mut above = Vec::new();
            for upper in self.bounds(id).upper() {
                if let Term::Infer(other) = self.resolve(upper)? {
                    above.push(other);
                }
            }
            Ok(above.into_iter())
        };
        // When each variable was first reached, and the earliest reached of
        // those still open that it leads to
        let mut order: FxHashMap<InferVarId, usize> = FxHashMap::default();
        let mut least: FxHashMap<InferVarId, usize> = FxHashMap::default();
        let mut components = FxHashMap::default();
        let mut open = Vec::new();
        let mut walk = Vec::new();
        for root in self.variable_ids() {
            if self.assignment(root).is_some() || order.contains_key(&root) {
                continue;
            }
            let at = order.len();
            order.insert(root, at);
            least.insert(root, at);
            open.push(root);
            walk.push((root, above(root)?));
            while let Some((id, rest)) = walk.last_mut() {
                let id = *id;
                let Some(next) = rest.next() else {
                    walk.pop();
                    let reached = least[&id];
                    if let Some(&(parent, _)) = walk.last() {
                        let least = least.get_mut(&parent).expect("it was reached");
                        *least = reached.min(*least);
                    }
                    if reached == order[&id] {
                        while let Some(member) = open.pop() {
                            components.insert(member, reached);
                            if member == id {
                                break;
                            }
                        }
                    }
                    continue;
                };
                match order.get(&next) {
                    // One whose component is found leads back to nothing open
                    Some(_) if components.contains_key(&next) => {}
                    Some(&seen) => {
                        let least = least.get_mut(&id).expect("it was reached");
                        *least = seen.min(*least);
                    }
                    None => {
                        let at = order.len();
                        order.insert(next, at);
                        least.insert(next, at);
                        open.push(next);
                        walk.push((next, above(next)?));
                    }
                }
            }
        }
        Ok(components)
    }

    /// Whether a term holds, inside a type, a variable of the component
    /// `target` (see [`Self::components`]), following each other unsolved
    /// variable to the types that are both bounds of it, without unfolding
    /// declaration bodies. A cycle of variables alone is not a recursive type.
    #[allow(clippy::too_many_arguments)]
    fn occurs(
        &self,
        target: usize,
        components: &FxHashMap<InferVarId, usize>,
        term: Term,
        local: u32,
        nested: bool,
        visiting: &mut FxHashSet<InferVarId>,
        depth: usize,
    ) -> Result<bool, Residual> {
        self.depth(depth)?;
        self.spend()?;
        match term {
            Term::Infer(id) => {
                if self.assignment(id).is_some() {
                    return Ok(false);
                }
                if components.get(&id) == Some(&target) {
                    return Ok(nested);
                }
                if !visiting.insert(id) {
                    return Ok(false);
                }
                for exact in self.exact_bounds(id)? {
                    if self.occurs(target, components, exact, 0, nested, visiting, depth + 1)? {
                        visiting.remove(&id);
                        return Ok(true);
                    }
                }
                visiting.remove(&id);
                Ok(false)
            }
            Term::Skolem(_) => Ok(false),
            Term::View(view) => {
                let ty = self.db.ty(view.ty);
                if let Type::Bound { reference, kind } = *ty {
                    if u32::from(reference.depth) < local {
                        return Ok(false);
                    }
                    let value = self.lookup(
                        view.environment,
                        (u32::from(reference.depth) - local) as u16,
                        reference.slot,
                        kind,
                    );
                    return self.occurs(target, components, value, 0, nested, visiting, depth + 1);
                }
                let mut children = Vec::new();
                ty.visit_children(|ty, groups| children.push((ty, groups)));
                for (ty, groups) in children {
                    let child = view.child(ty);
                    let local = local + groups;
                    if self.occurs(target, components, child, local, true, visiting, depth + 1)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
        }
    }

    /// The unsolved variables that raising the given terms could raise: those at
    /// an output position of theirs, covariant or invariant, including through
    /// the upper bounds of a variable raised. A function's parameters and channels
    /// are inputs, which whatever supplies the function takes from its expected
    /// type and never raises. An item projection's key selects its items, and
    /// raising them doesn't choose another. A form the walk can't see into counts
    /// as an output.
    pub(crate) fn raised(&self, terms: &[Term]) -> Result<FxHashSet<InferVarId>, Residual> {
        let mut raised = FxHashSet::default();
        let mut visit = |id: InferVarId, variance: Variance| {
            if variance == Variance::Contravariant || !raised.insert(id) {
                return Vec::new();
            }
            self.bounds(id).upper().collect()
        };
        let roots = terms.iter().map(|&term| (term, Variance::Covariant));
        self.variances(roots, Walk::Raised, &mut visit)?;
        Ok(raised)
    }

    /// The unsolved variables the given terms mention, at any position, and
    /// those that the bounds of each one mentioned do
    pub(crate) fn reached(&self, terms: &[Term]) -> Result<FxHashSet<InferVarId>, Residual> {
        let mut reached = FxHashSet::default();
        let mut visit = |id: InferVarId, _| {
            if !reached.insert(id) {
                return Vec::new();
            }
            let bounds = self.bounds(id);
            bounds.lower().chain(bounds.upper()).collect()
        };
        let roots = terms.iter().map(|&term| (term, Variance::Covariant));
        self.variances(roots, Walk::Locked, &mut visit)?;
        Ok(reached)
    }

    /// The unsolved variables the given terms mention, at any position, without
    /// those their bounds do
    pub(crate) fn mentioned(&self, terms: &[Term]) -> Result<FxHashSet<InferVarId>, Residual> {
        let mut mentioned = FxHashSet::default();
        let mut visit = |id: InferVarId, _| {
            mentioned.insert(id);
            Vec::new()
        };
        let roots = terms.iter().map(|&term| (term, Variance::Covariant));
        self.variances(roots, Walk::Locked, &mut visit)?;
        Ok(mentioned)
    }

    /// The unsolved variables a default would lock in by choosing a literal: those
    /// that the given terms, at the given variances, reach at a position that
    /// isn't covariant, where a later value can't widen them. A variable's bounds
    /// are walked at its own position, since its default is the join of its lower
    /// bounds; its upper bounds are walked too, which can only lock more. A form
    /// the walk can't see into counts as invariant. With `own`, the bounds of a
    /// variable that isn't this solver's own (see [`Self::owns`]) aren't walked:
    /// what locks it is for the solver it belongs to, which knows where it ends
    /// up, so a variable here that only it reaches isn't locked by it.
    ///
    /// The sides of the alternatives an ambiguous judgment leaves possible are
    /// walked too, as bounds are: a literal that one of them holds where it
    /// can't widen, as `A` in `Marked[Str] <: Marked[A]` with `Marked`
    /// invariant, would rule that alternative out.
    pub(crate) fn locked(
        &self,
        roots: &[(Term, Variance)],
        own: bool,
    ) -> Result<FxHashSet<InferVarId>, Residual> {
        let mut locked = FxHashSet::default();
        let mut seen = FxHashSet::default();
        let mut visit = |id: InferVarId, variance: Variance| {
            if !seen.insert((id, variance)) {
                return Vec::new();
            }
            if own && !self.owns(id) {
                return Vec::new();
            }
            if variance != Variance::Covariant {
                locked.insert(id);
            }
            let bounds = self.bounds(id);
            bounds.lower().chain(bounds.upper()).collect()
        };
        let undecided = self.undecided_sides();
        let roots = roots.iter().copied().chain(
            undecided
                .into_iter()
                .map(|term| (term, Variance::Covariant)),
        );
        self.variances(roots, Walk::Locked, &mut visit)?;
        Ok(locked)
    }

    /// Walk the unsolved variables of terms, each given with a variance, with
    /// the variance of each position they occur at, composed from the term's.
    /// `visit` gives the terms to walk next, at the same variance. What
    /// `purpose` is decides whether a function's parameters and channels, and
    /// an item projection's key, are walked. Only a term's own nesting is
    /// limited in depth: variables may bound each other in a chain of any
    /// length.
    fn variances(
        &self,
        roots: impl IntoIterator<Item = (Term, Variance)>,
        purpose: Walk,
        visit: &mut impl FnMut(InferVarId, Variance) -> Vec<Term>,
    ) -> Result<(), Residual> {
        let mut pending: Vec<(Term, Variance)> = roots.into_iter().collect();
        while let Some((term, variance)) = pending.pop() {
            let mut next = |id, variance| {
                let terms = visit(id, variance);
                pending.extend(terms.into_iter().map(|term| (term, variance)));
            };
            self.variances_in(term, variance, purpose, &mut next, 0, 0)?;
        }
        Ok(())
    }

    /// [`Self::variances`] within one term, passing each unsolved variable it
    /// reaches to `visit`
    fn variances_in(
        &self,
        term: Term,
        variance: Variance,
        purpose: Walk,
        visit: &mut impl FnMut(InferVarId, Variance),
        local: u32,
        depth: usize,
    ) -> Result<(), Residual> {
        self.depth(depth)?;
        let view = match term {
            Term::Infer(id) => {
                if self.assignment(id).is_none() {
                    visit(id, variance);
                }
                return Ok(());
            }
            Term::Skolem(_) => return Ok(()),
            Term::View(view) => view,
        };
        let mut walk = |ty: TypeId, variance: Variance, groups: u32| {
            let child = view.child(ty);
            self.variances_in(child, variance, purpose, visit, local + groups, depth + 1)
        };
        match *self.db.ty(view.ty) {
            Type::Bound { reference, kind } => {
                if u32::from(reference.depth) < local {
                    return Ok(());
                }
                let value = self.lookup(
                    view.environment,
                    (u32::from(reference.depth) - local) as u16,
                    reference.slot,
                    kind,
                );
                self.variances_in(value, variance, purpose, visit, 0, depth + 1)
            }
            Type::Top
            | Type::Unknown(_)
            | Type::Unsupported { .. }
            | Type::Literal(_)
            | Type::Fresh(_)
            | Type::Decl(_)
            | Type::Meta(_)
            | Type::Impl(_)
            | Type::Star(_)
            | Type::Rigid { .. } => Ok(()),
            // A metatype's arguments are invariant, as any whose binders aren't
            // known. What raising a term could raise sees through an alias or
            // family by its binders' variances.
            Type::Apply { base, ref args, .. } => {
                let binders = match *self.db.ty(base) {
                    Type::Decl(id)
                        if purpose == Walk::Raised
                            || self.db.declaration(id).source.kind.nominal() =>
                    {
                        match self.db.ty(self.db.declaration(id).ty) {
                            Type::Quantified { binders, .. } if binders.len() == args.len() => {
                                Some(binders)
                            }
                            _ => None,
                        }
                    }
                    _ => None,
                };
                for (index, arg) in args.iter().enumerate() {
                    let (Argument::Positional(ty)
                    | Argument::Keyword(_, ty)
                    | Argument::Expand(ty)) = *arg;
                    let binder = match (binders, arg) {
                        (Some(binders), Argument::Positional(_)) => binders[index].variance,
                        _ => Variance::Invariant,
                    };
                    walk(ty, variance.compose(binder), 0)?;
                }
                Ok(())
            }
            Type::Function(ref function) => {
                if purpose.inputs() {
                    let flipped = variance.compose(Function::PARAMS_VARIANCE);
                    walk(function.params, flipped, 0)?;
                    for channel in [function.input, function.output].into_iter().flatten() {
                        walk(channel, flipped, 0)?;
                    }
                }
                walk(
                    function.result,
                    variance.compose(Function::RESULT_VARIANCE),
                    0,
                )
            }
            Type::Schema(ref items) => {
                for item in items.iter() {
                    match item.element {
                        Element::Positional(ty) | Element::Include(ty) => walk(ty, variance, 0)?,
                        Element::Keyed { key, value } => {
                            walk(key, variance, 0)?;
                            walk(value, variance, 0)?;
                        }
                        // Each pack is where its pattern places its items, and
                        // its count only adds items
                        Element::Map(ref mapping) => {
                            for (index, &pack) in mapping.packs.iter().enumerate() {
                                let index =
                                    u16::try_from(index).expect("a mapping's packs fit a group");
                                let inner = self.db.pattern_variance(mapping, index);
                                walk(
                                    pack,
                                    variance.compose(inner.unwrap_or(Variance::Covariant)),
                                    0,
                                )?;
                            }
                            for &ty in mapping.key.iter().chain([&mapping.value]) {
                                walk(ty, variance, 1)?;
                            }
                        }
                    }
                }
                Ok(())
            }
            Type::Overloaded { ref overloads, .. } => {
                for &ty in overloads.iter() {
                    walk(ty, variance, 0)?;
                }
                Ok(())
            }
            Type::Union(ref members) => {
                for member in members.iter() {
                    match *member {
                        UnionMember::Type(ty) => walk(ty, variance, 0)?,
                        // `IndexItem` joins the values its key selects, which a
                        // wider key raises. `AssignItem` and `InsertItem` meet
                        // them, which a wider key lowers, and their schema is
                        // invariant: wider values raise the meet, but more items
                        // lower it.
                        UnionMember::IndexItem(schema, key)
                        | UnionMember::AssignItem(schema, key)
                        | UnionMember::InsertItem(schema, key) => {
                            let (inner, by_key) = match member {
                                UnionMember::IndexItem(..) => {
                                    (Variance::Covariant, Variance::Covariant)
                                }
                                _ => (Variance::Invariant, Variance::Contravariant),
                            };
                            walk(schema, variance.compose(inner), 0)?;
                            if purpose.keys() {
                                walk(key, variance.compose(by_key), 0)?;
                            }
                        }
                        _ => {
                            walk(member.id(), variance.compose(Variance::Invariant), 0)?;
                        }
                    }
                }
                Ok(())
            }
            // A restricted schema is its schema where every item its key
            // removes admits zero, which a wider key removes more of
            Type::Restricted {
                schema,
                restriction,
            } => {
                walk(schema, variance.compose(Variance::Invariant), 0)?;
                if let Some(key) = restriction.key()
                    && purpose.keys()
                {
                    walk(key, variance.compose(Variance::Contravariant), 0)?;
                }
                Ok(())
            }
            // A subclass reads more members, and sets the same ones
            Type::Fields { target, access } => {
                let used = match access {
                    FieldAccess::Read => Variance::Covariant,
                    FieldAccess::Write => Variance::Contravariant,
                };
                walk(target, variance.compose(used), 0)
            }
            // Repeated schemas relate only at the same count
            Type::Repeat { item, count } => {
                walk(item, variance, 0)?;
                walk(count, variance.compose(Variance::Invariant), 0)
            }
            Type::Quantified { .. } => {
                let mut children = Vec::new();
                self.db
                    .ty(view.ty)
                    .visit_children(|ty, groups| children.push((ty, groups)));
                for (ty, groups) in children {
                    walk(ty, variance.compose(Variance::Invariant), groups)?;
                }
                Ok(())
            }
        }
    }

    fn try_assign(&self, id: InferVarId) -> Result<bool, Residual> {
        let bounds = self.bounds(id);
        // A bound holding a skolem has no closed form. Only identity forces one.
        if bounds
            .lower()
            .chain(bounds.upper())
            .map(|term| self.skolemic(term))
            .collect::<Result<Vec<_>, _>>()?
            .contains(&true)
        {
            let Some(candidate) = self.open_candidate(id)? else {
                return Ok(false);
            };
            for upper in bounds.upper() {
                if self.same(candidate, upper)? {
                    self.assign(id, candidate);
                    return Ok(true);
                }
            }
            return Ok(false);
        }
        let mut lower = Vec::new();
        let mut upper = Vec::new();
        for (set, values) in [(&bounds.lower, &mut lower), (&bounds.upper, &mut upper)] {
            for &term in set {
                match self.reify_bound(term) {
                    Ok(ty) => values.push(ty),
                    Err(Residual::Inference) => {}
                    Err(issue) => return Err(issue),
                }
            }
        }
        // Consistency with the dynamic type is not antisymmetric, so a bound containing
        // it never builds a candidate or forces one. It must still admit the candidate.
        lower.retain(|&ty| !self.db.contains_unknown(ty));
        if lower.is_empty() || upper.is_empty() {
            return Ok(false);
        }
        // A lower bound that's also an upper bound, as an invariant expectation
        // gives, is joined first: whatever is below it is then compared only
        // with it, rather than pairwise, as many literals would be
        lower.sort_by_key(|ty| !upper.contains(ty));
        let Some(candidate) = self.join(self.variable(id).kind, &lower) else {
            return Ok(false);
        };
        let mut forced = false;
        for &ty in &upper {
            if self.probe(candidate, ty)? != Status::Proven {
                return Ok(false);
            }
            forced = forced
                || (!self.db.contains_unknown(ty) && self.probe(ty, candidate)? == Status::Proven);
        }
        if !forced {
            return Ok(false);
        }
        self.assign(id, self.closed(candidate));
        Ok(true)
    }

    /// [`Self::reify`], for a bound in the assignment pass, which reifies each
    /// bound of a variable every time it tries the variable. What a bound gives
    /// follows from the assignments of the variables it holds, so it's the
    /// same until one more of them is solved: an assignment holds no unsolved
    /// variable, so their number then drops. Reifying also follows the
    /// declarations assumed, so [`Self::assume`] forgets what's remembered, and
    /// the projection being evaluated, so only that pass uses it, outside any.
    fn reify_bound(&self, term: Term) -> Result<TypeId, Residual> {
        let mut unsolved = 0;
        let _ = self.solved_leaves(term, &mut |leaf| {
            unsolved += usize::from(matches!(leaf, Term::Infer(_)));
            Continue(())
        })?;
        if let Some(&(held, result)) = self.reified.borrow().get(&term)
            && held == unsolved
        {
            return result;
        }
        let result = self.reify(term);
        if result != Err(Residual::Exhausted) {
            self.reified.borrow_mut().insert(term, (unsolved, result));
        }
        result
    }

    /// The candidate of a variable with a lower bound holding a skolem: the one
    /// term every lower bound is, if it holds no unsolved variable. Skolems
    /// aren't joined, since a join would need their canonical forms.
    fn open_candidate(&self, id: InferVarId) -> Result<Option<Term>, Residual> {
        let lower = self.seen_lower(id)?;
        let mut lower = lower.into_iter();
        let Some(candidate) = lower.next() else {
            return Ok(None);
        };
        for other in lower {
            if !self.same(candidate, other)? {
                return Ok(None);
            }
        }
        let open = self.solved_leaves(candidate, &mut |leaf| match leaf {
            Term::Infer(_) => Break(()),
            _ => Continue(()),
        })?;
        Ok(open.is_continue().then_some(candidate))
    }

    /// A variable's lower bounds, apart from those holding a skolem it can't
    /// see. Such a bound was recorded before a variable in it was solved to the
    /// skolem, and its judgment relates it to the variable's solution instead.
    fn seen_lower(&self, id: InferVarId) -> Result<Vec<Term>, Residual> {
        let mut seen = Vec::new();
        for term in self.bounds(id).lower() {
            if !self.escapes(id, term)? {
                seen.push(term);
            }
        }
        Ok(seen)
    }

    /// Whether a term holds a skolem, through assignments, that a variable's
    /// scope can't see
    fn escapes(&self, id: InferVarId, term: Term) -> Result<bool, Residual> {
        let scope = self.variable(id).scope;
        let escapes = self.solved_leaves(term, &mut |leaf| match leaf {
            Term::Skolem(skolem) if !self.visible(scope, self.skolem(skolem).scope) => Break(()),
            _ => Continue(()),
        })?;
        Ok(escapes.is_break())
    }

    /// Whether a term holds a skolem, through assignments
    fn skolemic(&self, term: Term) -> Result<bool, Residual> {
        let skolemic = self.solved_leaves(term, &mut |leaf| match leaf {
            Term::Skolem(_) => Break(()),
            _ => Continue(()),
        })?;
        Ok(skolemic.is_break())
    }

    /// Visit the skolems and unsolved variables a term holds, through
    /// assignments, until `visit` breaks. One that's reached more than one way
    /// is visited each time.
    fn solved_leaves(
        &self,
        term: Term,
        visit: &mut dyn FnMut(Term) -> ControlFlow<()>,
    ) -> Result<ControlFlow<()>, Residual> {
        self.spend()?;
        let leaves = match term {
            Term::Infer(id) => {
                return match self.assignment(id) {
                    Some(assigned) => self.solved_leaves(assigned, visit),
                    None => Ok(visit(term)),
                };
            }
            Term::Skolem(_) => return Ok(visit(term)),
            Term::View(view) => self.own_leaves(view)?,
        };
        for &leaf in leaves.iter() {
            if self.solved_leaves(leaf, visit)?.is_break() {
                return Ok(Break(()));
            }
        }
        Ok(Continue(()))
    }

    /// The variables and skolems a view contains (see [`Self::leaves`]),
    /// walked once: they follow from the view and its environments, which
    /// never change, so no assignment makes what's remembered stale. A view in
    /// the empty environment reaches none. A solver remembers what it walks
    /// itself, and reads what the solvers it's nested in remember of a view in
    /// one of their environments.
    fn own_leaves(&self, view: TypeView) -> Result<Rc<[Term]>, Residual> {
        thread_local! {
            static NONE: Rc<[Term]> = Rc::from([]);
        }
        if view.environment == self.empty_environment() {
            return Ok(NONE.with(Rc::clone));
        }
        let term = Term::View(view);
        let mut solver = Some(self);
        while let Some(known) = solver {
            if let Some(leaves) = known.leaves.borrow().get(&term) {
                return Ok(leaves.clone());
            }
            solver = known
                .parent()
                .filter(|_| view.environment.index() < known.bases.environments);
        }
        let mut found = FxHashSet::default();
        self.leaves(term, 0, 0, &mut found)?;
        let leaves: Rc<[Term]> = found.into_iter().collect();
        self.leaves.borrow_mut().insert(term, leaves.clone());
        Ok(leaves)
    }

    /// Assign a candidate and wake what depends on it. A candidate holds no
    /// unsolved variable, so substitution cycles cannot be introduced.
    fn assign(&self, id: InferVarId, candidate: Term) {
        debug_assert!(!self.escapes(id, candidate).unwrap_or(false));
        for (_, sources) in self
            .bound_sources(id, true)
            .into_iter()
            .chain(self.bound_sources(id, false))
        {
            for source in sources {
                self.add_support(id, source);
            }
        }
        let state = self.state_mut(id);
        state.assignment.set(Some(candidate));
        let defaulted = usize::from(state.has(VariableFlags::DEFAULTED));
        self.gas.count(|counts| {
            counts.assigned += 1;
            counts.defaulted += defaulted;
        });
        trace!(
            self,
            "?{} := {}{}",
            id.0,
            self.render(candidate),
            if state.has(VariableFlags::DEFAULTED) {
                " (default)"
            } else {
                ""
            }
        );
        self.generation.set(self.generation.get() + 1);
        for obligation in self.subscribers(id) {
            self.schedule(obligation);
        }
        // Whether a variable can be assigned follows what its bounds reify to,
        // and so the variables they hold. Not those variables' bounds in turn:
        // a bound holding one that's still unsolved doesn't reify. A skolem
        // may hide a bound from a watcher (see [`Self::seen_lower`]), and with
        // it the variable its default waits on.
        let mut released = None;
        for other in self.watchers(id) {
            if self.assignment(other).is_none() {
                self.dirty(other, Some(id), || {
                    *released.get_or_insert_with(|| self.skolemic(candidate).unwrap_or(true))
                });
            }
        }
    }

    /// Default an unsolved variable to the join of its lower bounds: the least
    /// choice, not one its constraints force. The caller decides which variables
    /// to default and in what order, defaulting a variable's lower bounds first,
    /// then solves again. `Unknown` among the lower bounds makes the default
    /// `Unknown`.
    ///
    /// The join's literals decay to their classes, so `1` and `2` give `Int`,
    /// unless the decayed join can't be shown to lie above every lower bound and
    /// below every solved upper bound. Then the join stays precise: an upper
    /// bound may require the literal, and a lower bound such as `Array[1 | 2]`
    /// can't widen, since its argument is invariant. A forced assignment keeps
    /// its literals, since its bounds require them.
    ///
    /// A lower bound that isn't yet solved leaves the variable unsolved. So does
    /// a type variable without lower bounds, rather than inventing a type. A
    /// schema variable may take a closed shape from its upper bounds, with its
    /// item types constrained by the other bounds. An upper
    /// bound that isn't yet solved is checked once the default is, through the
    /// obligations that pair it with the lower bounds. Any other upper bound the
    /// default can't be shown to satisfy leaves the variable unsolved; if the
    /// bounds contradict each other, those obligations report it.
    pub(crate) fn default(&mut self, id: InferVarId) -> Result<TypeId, Residual> {
        self.default_with(id, true)
    }

    /// [`Self::default`], keeping the precise join unless `decay`: a caller
    /// decays only the variables whose choice a literal would lock in (see
    /// [`Self::locked`]). A variable standing for the key of an item projection
    /// never decays (see [`Database::item_keys`]).
    pub(crate) fn default_with(&mut self, id: InferVarId, decay: bool) -> Result<TypeId, Residual> {
        self.default_reified(id, decay, false)
    }

    /// [`Self::default_with`], leaving out each lower bound that's an unsolved
    /// variable: that variable is then below the default in turn. It breaks a
    /// cycle of variables that bound each other, as an invariant argument's do,
    /// which [`Self::default_with`] leaves unsolved, waiting on each other.
    pub(crate) fn default_open(&mut self, id: InferVarId, decay: bool) -> Result<TypeId, Residual> {
        self.default_reified(id, decay, true)
    }

    fn default_reified(
        &mut self,
        id: InferVarId,
        decay: bool,
        open: bool,
    ) -> Result<TypeId, Residual> {
        let defaulted = self
            .default_term(id, decay, open)
            .and_then(|term| self.reify(term));
        let defaulted = match defaulted {
            Err(Residual::Inference) => self.default_least(id).ok_or(Residual::Inference),
            defaulted => defaulted,
        };
        #[cfg(feature = "debug")]
        if let Err(residual) = defaulted {
            trace!(self, "?{} not defaulted: {residual:?}", id.0);
        }
        defaulted
    }

    /// [`Self::default_with`], committing a term, and with `open`, as
    /// [`Self::default_open`] does. A variable with a lower bound holding a
    /// skolem takes it if it's the only one, and its upper bounds are left to
    /// the obligations pairing them with it; a skolem can't be probed.
    fn default_term(&self, id: InferVarId, decay: bool, open: bool) -> Result<Term, Residual> {
        if let Some(term) = self.assignment(id) {
            return Ok(term);
        }
        let bounds = self.bounds(id);
        let seen = self.seen_lower(id)?;
        if seen
            .iter()
            .map(|&term| self.skolemic(term))
            .collect::<Result<Vec<_>, _>>()?
            .contains(&true)
        {
            let candidate = self
                .open_candidate(id)?
                .ok_or(Residual::Unsupported("joining a variable's lower bounds"))?;
            self.state_mut(id).mark(VariableFlags::DEFAULTED);
            self.assign(id, candidate);
            return Ok(candidate);
        }
        // A split's remainder is the least its solved bounds allow, which is
        // nothing where it has none
        let remainder = self.variable(id).remainder;
        let open = open || remainder;
        let unsolved = |term: Term| open && matches!(self.resolve(term), Ok(Term::Infer(_)));
        let lower = seen
            .into_iter()
            .filter(|&term| !unsolved(term))
            .map(|term| self.reify(term))
            .collect::<Result<Vec<_>, _>>()?;
        let kind = self.variable(id).kind;
        if lower.is_empty() && remainder {
            let empty = self.db.intern(Type::Schema(Vec::new().into()));
            if !self.below_upper(id, empty)? {
                return Err(Residual::Inference);
            }
            self.state_mut(id).mark(VariableFlags::DEFAULTED);
            self.assign(id, self.closed(empty));
            return Ok(self.closed(empty));
        }
        if lower.is_empty() {
            // An empty dict's schema is left to what the dict is in
            if kind != Kind::Schema || self.variable(id).fresh {
                return Err(Residual::Inference);
            }
            let upper = bounds
                .upper()
                .map(|term| self.reify(term))
                .collect::<Result<Vec<_>, _>>()?;
            // A refuted candidate is what any solution would be: its bounds'
            // obligations fail against it, each where it comes from
            let (UpperSchema::Solved(candidate) | UpperSchema::Refuted(candidate)) =
                self.upper_schema(&upper)?;
            self.state_mut(id).mark(VariableFlags::DEFAULTED);
            self.assign(id, self.closed(candidate));
            return Ok(self.closed(candidate));
        }
        let unknown = self.db.unknown_of(kind);
        let candidate = if lower.contains(&unknown) {
            unknown
        } else {
            let precise = self
                .join(kind, &lower)
                .ok_or(Residual::Unsupported("joining a variable's lower bounds"))?;
            let decayed = self.db.decay(precise);
            let admitted = || -> Result<bool, Residual> {
                for &ty in &lower {
                    if self.probe(ty, decayed)? != Status::Proven {
                        return Ok(false);
                    }
                }
                self.below_upper(id, decayed)
            };
            let decay = decay && !self.state(id).has(VariableFlags::EXACT);
            if decay && decayed != precise && admitted().unwrap_or(false) {
                decayed
            } else {
                precise
            }
        };
        // A schema included whole is its items, as a solved remainder is
        let candidate = match kind {
            Kind::Schema => self.splice(candidate),
            Kind::Type => candidate,
        };
        if !self.below_upper(id, candidate)? {
            return Err(Residual::Unsupported(
                "a default above a variable's upper bounds",
            ));
        }
        self.state_mut(id).mark(VariableFlags::DEFAULTED);
        self.assign(id, self.closed(candidate));
        Ok(self.closed(candidate))
    }

    /// Default a variable whose unsolved lower bounds wait only on fresh
    /// variables (see [`Self::infer_fresh`]) to the join of its other lower
    /// bounds, if the fresh variables are then solved below it without
    /// contradicting anything more: the least choice, which an empty literal
    /// takes from what it's in. A fresh variable is constrained only against
    /// the choice and by its literal's own check, so this unifies it with the
    /// choice rather than searching. The fresh variables may be below others
    /// that only they and solved types are below, as a held literal's are,
    /// which are solved once they are.
    fn default_least(&mut self, id: InferVarId) -> Option<TypeId> {
        if self.assignment(id).is_some() {
            return None;
        }
        let (mut closed, mut open) = (Vec::new(), Vec::new());
        for term in self.bounds(id).lower() {
            match self.reify(term) {
                Ok(ty) => closed.push(ty),
                Err(_) => open.push(term),
            }
        }
        let kind = self.variable(id).kind;
        if closed.is_empty() || open.is_empty() || closed.contains(&self.db.unknown_of(kind)) {
            return None;
        }
        // The fresh leaves, and the variables between them and `id`
        let mut below = Vec::new();
        let mut seen = FxHashSet::default();
        let mut pending = open.clone();
        while let Some(term) = pending.pop() {
            let mut leaves = FxHashSet::default();
            let _ = self
                .solved_leaves(term, &mut |leaf| {
                    leaves.insert(leaf);
                    Continue(())
                })
                .ok()?;
            for leaf in leaves {
                let Term::Infer(leaf) = leaf else {
                    return None;
                };
                if leaf == id || !seen.insert(leaf) {
                    continue;
                }
                // One between waits on fresh variables too, or it isn't left
                // to this choice
                if !self.variable(leaf).fresh {
                    let lower: Vec<_> = self
                        .bounds(leaf)
                        .lower()
                        .filter(|&term| self.reify(term).is_err())
                        .collect();
                    if lower.is_empty() {
                        return None;
                    }
                    pending.extend(lower);
                }
                below.push(leaf);
            }
        }
        let candidate = self.join(kind, &closed)?;
        if !self.below_upper(id, candidate).unwrap_or(false) {
            return None;
        }
        let contradicted = |outcomes: Vec<Outcome>| -> Vec<ConstraintId> {
            outcomes
                .into_iter()
                .filter(|outcome| outcome.status == Status::Contradicted)
                .map(|outcome| outcome.constraint)
                .collect()
        };
        let before = contradicted(self.solve());
        let gas = self.gas;
        self.nest(gas, |fork| {
            fork.state_mut(id).mark(VariableFlags::DEFAULTED);
            fork.assign(id, fork.closed(candidate));
            let mut outcomes = fork.solve();
            // Each round solves at least one
            for _ in 0..below.len() {
                let mut progress = false;
                for &leaf in &below {
                    if fork.assignment(leaf).is_none() {
                        progress |= fork.default_with(leaf, true).is_ok();
                    }
                }
                if !progress {
                    break;
                }
                outcomes = fork.solve();
            }
            let kept = open.iter().all(|&term| fork.reify(term).is_ok())
                && contradicted(outcomes)
                    .iter()
                    .all(|constraint| before.contains(constraint));
            trace!(
                fork,
                "?{} least above fresh lower bounds := {}: {}",
                id.0,
                fork.render(fork.closed(candidate)),
                if kept { "kept" } else { "dropped" }
            );
            (kept.then_some(candidate), kept)
        })
    }

    /// Whether a term holds an empty literal's open part (see
    /// [`Self::infer_fresh`]), through assignments and lower bounds: a type
    /// that's found from it rests on what the literal is in
    pub(crate) fn holds_fresh(&self, term: Term) -> bool {
        let mut seen = FxHashSet::default();
        let mut pending = vec![term];
        while let Some(term) = pending.pop() {
            let mut leaves = FxHashSet::default();
            if self.leaves(term, 0, 0, &mut leaves).is_err() {
                continue;
            }
            for leaf in leaves {
                let Term::Infer(id) = leaf else {
                    continue;
                };
                if !seen.insert(id) {
                    continue;
                }
                if self.variable(id).fresh {
                    return true;
                }
                pending.extend(self.bounds(id).lower);
                pending.extend(self.state(id).assignment.get());
            }
        }
        false
    }

    /// Whether nothing gives a variable a lower bound: below it are only
    /// unsolved variables, through any number of them. Only its own default
    /// could bound those in turn. A variable below itself isn't one.
    pub(crate) fn ungrounded(&self, id: InferVarId) -> bool {
        let mut seen = FxHashSet::default();
        let mut pending = vec![id];
        while let Some(variable) = pending.pop() {
            for term in self.bounds(variable).lower() {
                match self.resolve(term) {
                    Ok(Term::Infer(other)) if other != id => {
                        if seen.insert(other) {
                            pending.push(other);
                        }
                    }
                    _ => return false,
                }
            }
        }
        true
    }

    /// Whether a variable is inside a structure that was related to the dynamic
    /// type, which is consistent with it whatever it is
    pub(crate) fn dynamic(&self, id: InferVarId) -> bool {
        self.state(id).has(VariableFlags::DYNAMIC)
    }

    /// Whether a variable instantiates a binder that nothing bounds either way,
    /// so that no choice for it can matter where it's solved. An empty literal's
    /// open part is left to what the literal is in.
    pub(crate) fn unconstrained(&self, id: InferVarId) -> bool {
        let bounds = self.bounds(id);
        self.state(id).has(VariableFlags::BINDER)
            && !self.variable(id).fresh
            && bounds.lower().next().is_none()
            && bounds.upper().next().is_none()
    }

    /// Default an [ungrounded](Self::ungrounded) variable to the meet of its upper bounds,
    /// as the greatest type they show to fit them: for an instantiated binder
    /// nothing else bounds, its bound. A variable with other lower bounds, without
    /// upper bounds, or with an upper bound that isn't yet solved is left
    /// unsolved, for its caller to default otherwise. A schema variable's upper
    /// bounds must be ordered, since schemas have no general meet. Only a caller
    /// that has given up waiting for lower bounds uses this: [`Self::default`]
    /// never invents a type from no lower bounds.
    pub(crate) fn default_upper(&mut self, id: InferVarId) -> Result<TypeId, Residual> {
        if self.assignment(id).is_some() || !self.ungrounded(id) {
            return Err(Residual::Inference);
        }
        let bounds = self.bounds(id);
        let upper = bounds
            .upper()
            .map(|term| self.reify(term))
            .collect::<Result<Vec<_>, _>>()?;
        let mut upper = upper.into_iter();
        let first = upper.next().ok_or(Residual::Inference)?;
        let candidate = upper.try_fold(first, |met, ty| match self.variable(id).kind {
            Kind::Type => self.meet(met, ty).map_err(|issue| match issue {
                Issue::Residual(residual) => residual,
                Issue::Contradiction(_) => Residual::Unsupported("meeting upper bounds"),
            }),
            Kind::Schema => {
                if met == ty || self.probe(met, ty)? == Status::Proven {
                    Ok(met)
                } else if self.probe(ty, met)? == Status::Proven {
                    Ok(ty)
                } else {
                    Err(Residual::Unsupported("meeting unordered schema bounds"))
                }
            }
        })?;
        self.state_mut(id).mark(VariableFlags::DEFAULTED);
        self.assign(id, self.closed(candidate));
        #[cfg(feature = "debug")]
        trace!(self, "?{} defaulted from its upper bounds", id.0);
        Ok(candidate)
    }

    /// Bound a variable below by its binder default, if it has one that may be its
    /// default: one that can be shown to satisfy each of its solved upper bounds
    /// (see [`Self::below_upper`]). A default stands in for what nothing else
    /// gives, so it mustn't override a bound, as `Value` would any upper bound. A
    /// default that isn't solved yet is admitted; the obligations pairing it with
    /// the bounds check it. Only an [ungrounded](Self::ungrounded) variable
    /// takes it. Returns whether it was taken.
    pub(crate) fn fall_back(&mut self, id: InferVarId) -> bool {
        if self.assignment(id).is_some() || !self.ungrounded(id) {
            return false;
        }
        let Some(default) = self.fallback(id) else {
            return false;
        };
        let admitted = self
            .reify(default)
            .and_then(|default| self.below_upper(id, default))
            .unwrap_or(true);
        if admitted {
            self.state_mut(id).mark(VariableFlags::FELL_BACK);
            self.constrain(default, Term::Infer(id), Provenance::infallible());
        }
        admitted
    }

    /// Whether a term's solution rests on a choice that defaulting made without
    /// a lower bound to make it from: a binder's default, or a variable without
    /// lower bounds defaulted to the meet of its upper bounds or to bottom. A
    /// bottom that's chosen only picks the least type, rather than saying that
    /// nothing has it.
    pub(crate) fn chosen(&self, term: Term) -> Result<bool, Residual> {
        let mut seen = FxHashSet::default();
        let mut pending = vec![term];
        while let Some(term) = pending.pop() {
            let mut leaves = FxHashSet::default();
            self.leaves(term, 0, 0, &mut leaves)?;
            for leaf in leaves {
                let Term::Infer(id) = leaf else {
                    continue;
                };
                if !seen.insert(id) {
                    continue;
                }
                let state = self.state(id);
                let lower = self.bounds(id).lower;
                if state.has(VariableFlags::FELL_BACK)
                    || state.has(VariableFlags::DEFAULTED) && lower.is_empty()
                {
                    return Ok(true);
                }
                pending.extend(lower);
                pending.extend(state.assignment.get());
            }
        }
        Ok(false)
    }

    /// Whether a candidate can be shown to satisfy each of a variable's solved
    /// upper bounds
    fn below_upper(&self, id: InferVarId, candidate: TypeId) -> Result<bool, Residual> {
        for upper in self.bounds(id).upper() {
            // An upper bound holding a skolem is checked by the obligations
            // pairing it with the lower bounds
            let upper = match self.reify(upper) {
                Ok(upper) => upper,
                Err(Residual::Inference | Residual::Escape) => continue,
                Err(issue) => return Err(issue),
            };
            if self.probe(candidate, upper)? != Status::Proven {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Whether a variable's solution was chosen by [`Self::default`], not forced
    #[cfg_attr(not(test), expect(dead_code, reason = "used by tests"))]
    pub(crate) fn defaulted(&self, id: InferVarId) -> bool {
        self.state(id).has(VariableFlags::DEFAULTED)
    }

    /// A variable's kind
    pub(crate) fn variable_kind(&self, id: InferVarId) -> Kind {
        self.variable(id).kind
    }

    /// The default of the binder a variable instantiates, if it has one
    fn fallback(&self, id: InferVarId) -> Option<Term> {
        self.state(id).fallback.get()
    }

    /// The least candidate above nonempty lower bounds: their join, or for a
    /// schema the one the others lie below, since there are no schema unions
    fn join(&self, kind: Kind, lower: &[TypeId]) -> Option<TypeId> {
        match kind {
            Kind::Type => self.join_all(lower.iter().copied()),
            Kind::Schema => lower.iter().copied().find(|&top| {
                lower
                    .iter()
                    .all(|&ty| ty == top || self.probe(ty, top) == Ok(Status::Proven))
            }),
        }
    }

    /// A contradicted outcome's contradictions, each with its path from the root
    /// resolved as diagnostics read it. Members of a union that don't fit are the
    /// union's misfit when there are several, which is all the union's relation
    /// says.
    pub(crate) fn explain(&self, outcome: &Outcome) -> alias::Box<[Contradicted]> {
        // The path to the union a member's path steps into its member from
        let member = |path: &[ObligationId], edges: &[Dependency]| match edges.last() {
            Some(Dependency {
                step: Step::UnionMember(_),
                ..
            }) => Some((
                path[..path.len() - 1].to_vec(),
                edges[..edges.len() - 1].to_vec(),
            )),
            _ => None,
        };
        let contradictions: Vec<_> = outcome
            .diagnostics
            .iter()
            .filter_map(|diagnostic| match diagnostic.issue {
                Issue::Contradiction(contradiction) => Some((
                    (diagnostic.path.clone(), diagnostic.edges.clone()),
                    contradiction,
                )),
                Issue::Residual(_) => None,
            })
            .collect();
        let mut members: FxHashMap<(Vec<ObligationId>, Vec<Dependency>), usize> =
            FxHashMap::default();
        for ((path, edges), _) in &contradictions {
            if let Some(union) = member(path, edges) {
                *members.entry(union).or_default() += 1;
            }
        }
        let mut causes = Vec::new();
        for ((path, edges), contradiction) in contradictions {
            let cause = match member(&path, &edges) {
                Some(union) if members[&union] > 1 => (union, Contradiction::Outside),
                _ => ((path, edges), contradiction),
            };
            if !causes.contains(&cause) {
                causes.push(cause);
            }
        }
        let mut found = FxHashMap::default();
        causes
            .into_iter()
            .map(|((path, edges), contradiction)| Contradicted {
                contradiction,
                path: self.trace(outcome, &path, &edges, &mut found),
            })
            .collect()
    }

    /// A path of an outcome's diagnostic from its root, by the edges it takes
    /// into each node after the root, resolved as diagnostics read it,
    /// carrying what's found of each node's sides in `found`. An assignment's
    /// hub is left out: the node after it is reached by the assignment.
    pub(crate) fn trace(
        &self,
        outcome: &Outcome,
        path: &[ObligationId],
        edges: &[Dependency],
        found: &mut FxHashMap<ObligationId, Option<Provenance>>,
    ) -> alias::Box<[Node]> {
        // The edge into the node after `index`
        let edge = |index: usize| edges.get(index);
        // A value is shown apart from the bounds an argument held back takes
        // from what's expected of it
        let seeded = self.seeded();
        let actual = |term| {
            let solved = self.reify(term).ok()?;
            Some(self.reify_apart(term, &seeded).unwrap_or(solved))
        };
        // What's found of a term that doesn't reify itself
        let found_of = |term| {
            self.reify_apart(term, &seeded)
                .or_else(|_| self.reify_found(term))
                .ok()
        };
        // The bound an unsolved side is paired with on the way to the next
        // node: an upper bound gives the next node's expected side, and a
        // lower bound, as what's found of it, its actual side. A write's
        // expected side is the meet of the items its key selects, and the next
        // node's is the one it goes on to.
        let bounds = |index: usize| {
            let bound = || {
                let (actual_side, expected_side) = self.relation(path[index]).sides()?;
                let next = *path.get(index + 1)?;
                let dependency = edge(index)?;
                if let Step::Selected(_) = dependency.step {
                    let (_, item) = self.relation(next).sides()?;
                    return Some((self.reify(item).ok()?, true));
                }
                if dependency.step != Step::BoundPropagation {
                    return None;
                }
                let partner = dependency.partner?;
                let (lower, upper) = self.relation(partner.obligation).sides()?;
                match partner.upper {
                    false if self.reify(actual_side).is_err() => {
                        Some((actual(lower).or_else(|| found_of(lower))?, false))
                    }
                    true if self.reify(expected_side).is_err() => {
                        Some((self.reify(upper).ok()?, true))
                    }
                    _ => None,
                }
            };
            match bound() {
                Some((lower, false)) => (Some(lower), None),
                Some((upper, true)) => (None, Some(upper)),
                None => (None, None),
            }
        };
        path.iter()
            .zip(self.carry(outcome.provenance.clone(), edges, found))
            .enumerate()
            .filter(|&(_, (&obligation, _))| {
                !matches!(self.relation(obligation), Relation::Assigned(_))
            })
            .map(|(index, (&obligation, origins))| Node {
                obligation,
                step: index
                    .checked_sub(1)
                    .and_then(edge)
                    .map(|dependency| dependency.step.clone()),
                sides: self
                    .relation(obligation)
                    .sides()
                    .map(|(term, expected)| (actual(term), self.reify(expected).ok())),
                found: self
                    .relation(obligation)
                    .sides()
                    .filter(|&(actual, _)| self.reify(actual).is_err())
                    .and_then(|(actual, _)| found_of(actual)),
                bounds: bounds(index),
                origins,
            })
            .collect()
    }

    /// The obligation a constraint judges. Unlike the constraint's ID, it
    /// keeps its ID when a fork is absorbed.
    pub(crate) fn obligation(&self, id: ConstraintId) -> ObligationId {
        self.roots[id.index()].obligation
    }

    /// Check the term IDs and return their kind
    fn kind(&self, term: Term) -> Kind {
        match term {
            Term::Infer(id) => self.variable(id).kind,
            Term::Skolem(id) => self.skolem(id).kind,
            Term::View(view) => {
                assert!(self.has_environment(view.environment));
                self.db.kind(view.ty)
            }
        }
    }

    /// Register a diagnostic root and enqueue its relation, sharing any existing obligation.
    pub(crate) fn constrain(
        &mut self,
        actual: Term,
        expected: Term,
        provenance: Provenance,
    ) -> ConstraintId {
        assert_eq!(
            self.kind(actual),
            self.kind(expected),
            "constraint kind mismatch"
        );
        trace!(
            self,
            "#{}: {} <: {}",
            self.roots.len(),
            self.render(actual),
            self.render(expected)
        );
        let relation = Relation::Subtype {
            actual,
            expected,
            fill: Fill::Arguments,
        };
        let obligation = self.enqueue(relation, self.root_route());
        self.root(obligation, provenance)
    }

    /// Register a diagnostic root bounding what a rule's result is expected to
    /// be, as [`Self::constrain`] does. What derives from it alone doesn't
    /// reject an alternative, so what's expected of a result doesn't choose
    /// how it's made (see [`Self::expected`]).
    pub(crate) fn expect(
        &mut self,
        actual: Term,
        expected: Term,
        provenance: Provenance,
    ) -> ConstraintId {
        let id = self.constrain(actual, expected, provenance);
        self.roots[id.index()].expectation = true;
        id
    }

    /// [`Self::constrain`], as the bound an argument held back takes from
    /// what's expected of it, as a fresh array does from the type that gives
    /// it. What the argument is found as leaves that out (see
    /// [`Self::seeded`]).
    pub(crate) fn seed(
        &mut self,
        actual: Term,
        expected: Term,
        provenance: Provenance,
    ) -> ConstraintId {
        let id = self.constrain(actual, expected, provenance);
        self.roots[id.index()].seed = true;
        id
    }

    /// The obligations its own constraints judge, apart from those of the
    /// solvers it's nested in
    pub(crate) fn root_obligations(&self) -> impl Iterator<Item = ObligationId> {
        self.roots.iter().map(|root| root.obligation)
    }

    /// The obligations that derive from the bounds arguments held back take
    /// from what's expected of them (see [`Self::seed`])
    pub(crate) fn seeded(&self) -> FxHashSet<ObligationId> {
        let mut derived = FxHashSet::default();
        for root in self.every_root() {
            if root.seed {
                derived.extend(self.derived(root.obligation));
            }
        }
        derived
    }

    /// The obligations that derive from what's expected of a rule's result, of
    /// this solver or one it's nested in (see [`Self::expect`])
    pub(super) fn expected(&self) -> FxHashSet<ObligationId> {
        let mut derived = FxHashSet::default();
        for root in self.every_root() {
            if root.expectation {
                derived.extend(self.derived(root.obligation));
            }
        }
        derived
    }

    /// Whether any of `sources` has an expected side that can come from
    /// something other than an instantiated binder's bound (see
    /// [`Step::InstantiationBound`]), as the roots of this solver or one it's
    /// nested in reach it. A bound propagation takes each side from the bound
    /// that gives it, and a step that reverses swaps its parent's sides. An
    /// obligation with several parents can take a side from elsewhere if any
    /// of them gives it one. What decides it are the sources' ancestors, and
    /// the ancestors of the partners of propagations among them.
    fn caller_expects(&self, sources: &[ObligationId]) -> bool {
        // The ancestors, with the edges into each
        let mut incoming: FxHashMap<ObligationId, Vec<Link>> = FxHashMap::default();
        let mut pending = sources.to_vec();
        while let Some(id) = pending.pop() {
            if incoming.contains_key(&id) {
                continue;
            }
            let links = self.parents(id);
            for link in &links {
                pending.push(link.parent);
                if let Carry::Partner(partner) = link.carry {
                    pending.push(partner.obligation);
                }
            }
            incoming.insert(id, links);
        }
        // Those a root reaches, as only their edges carry sides. Each
        // obligation on a path from a root to an ancestor is one too.
        let mut children: FxHashMap<ObligationId, Vec<ObligationId>> = FxHashMap::default();
        for (&child, links) in &incoming {
            for link in links {
                children.entry(link.parent).or_default().push(child);
            }
        }
        // Whether each side, actual then expected, can come from elsewhere
        let mut sides: FxHashMap<ObligationId, (bool, bool)> = FxHashMap::default();
        let mut pending: Vec<ObligationId> = self
            .every_root()
            .into_iter()
            .map(|root| root.obligation)
            .filter(|id| incoming.contains_key(id))
            .collect();
        for &root in &pending {
            sides.insert(root, (true, true));
        }
        let mut reached: FxHashSet<ObligationId> = pending.iter().copied().collect();
        while let Some(id) = pending.pop() {
            for &child in children.get(&id).into_iter().flatten() {
                if reached.insert(child) {
                    pending.push(child);
                }
            }
        }
        // A propagation's partner may gain a side after its child is judged,
        // so the edges are judged again until nothing changes
        let mut changed = true;
        while changed {
            changed = false;
            for (&child, links) in &incoming {
                for link in links.iter().filter(|link| reached.contains(&link.parent)) {
                    let side = |id| sides.get(&id).copied().unwrap_or_default();
                    let (actual, expected) = side(link.parent);
                    let carried = match link.carry {
                        Carry::Bound => (true, false),
                        Carry::Partner(partner) if partner.upper => {
                            (actual, side(partner.obligation).1)
                        }
                        Carry::Partner(partner) => (side(partner.obligation).0, expected),
                        Carry::Reversed => (expected, actual),
                        Carry::Same => (actual, expected),
                    };
                    let entry = sides.entry(child).or_default();
                    let merged = (entry.0 || carried.0, entry.1 || carried.1);
                    if merged != *entry {
                        *entry = merged;
                        changed = true;
                    }
                }
            }
        }
        sources
            .iter()
            .any(|source| sides.get(source).is_some_and(|&(_, expected)| expected))
    }

    /// Whether `upper` bounds a variable only as a binder's bound gives it:
    /// no obligation that imposed it has an expected side from elsewhere (see
    /// [`Self::caller_expects`])
    pub(crate) fn bound_only(&self, id: InferVarId, upper: Term) -> bool {
        let sources = self.term_sources(id, false, upper);
        !sources.is_empty() && !self.caller_expects(&sources)
    }

    /// Register as a diagnostic root that `schema` admits no items, as an empty
    /// dict's must. It's judged once `schema` is solved, and bounds nothing
    /// before then, so it doesn't choose `schema` itself.
    pub(crate) fn constrain_empty(&mut self, schema: Term, provenance: Provenance) -> ConstraintId {
        assert_eq!(self.kind(schema), Kind::Schema, "empty kind mismatch");
        let relation = Relation::Empty(schema);
        trace!(
            self,
            "#{}: {}",
            self.roots.len(),
            self.render_relation(relation)
        );
        let obligation = self.enqueue(relation, self.root_route());
        self.root(obligation, provenance)
    }

    /// Register a call of `callee` as a diagnostic root (see [`Call`]).
    /// `arguments` is a schema, as [`Self::arguments_schema`] builds.
    /// Contradictions and derivations under [`Step::Arguments`] name an argument
    /// by its index among the arguments, through [`Step::Item`] and [`Step::Key`].
    /// An overloaded callee's overloads are tried against the arguments' twin
    /// (see [`Self::blind`]), with the result `Value`.
    pub(crate) fn constrain_call(&mut self, call: Call, provenance: Provenance) -> ConstraintId {
        assert_eq!(self.kind(call.callee), Kind::Type, "call kind mismatch");
        assert_eq!(
            self.kind(call.arguments),
            Kind::Schema,
            "call kind mismatch"
        );
        trace!(
            self,
            "#{}: {}",
            self.roots.len(),
            self.render_relation(Relation::Call(call))
        );
        let obligation = self.enqueue(Relation::Call(call), self.root_route());
        self.root(obligation, provenance)
    }

    fn root(&mut self, obligation: ObligationId, provenance: Provenance) -> ConstraintId {
        let id = ConstraintId::new(self.roots.len());
        self.roots.push(Root {
            obligation,
            provenance,
            expectation: false,
            seed: false,
        });
        id
    }

    /// Intern a relation, reached guarded or not, and queue it only on first
    /// insertion.
    fn enqueue(&self, relation: Relation, route: Route) -> ObligationId {
        let key = (relation, route);
        if let Some(id) = self.interned(&key) {
            return id;
        }
        let id = self.push_obligation(key);
        self.schedule(id);
        id
    }

    /// Add a child subtype obligation and a labeled dependency from its parent.
    fn derive(&self, parent: ObligationId, actual: Term, expected: Term, step: Step) {
        assert_eq!(
            self.kind(actual),
            self.kind(expected),
            "derived constraint kind mismatch"
        );
        // A type argument's schema is the items a value holds, and functions
        // relate parameter lists. Bounds settle with the actual side filling
        // freely, the stricter reading.
        let fill = match (&step, self.relation(parent)) {
            (Step::Argument { .. } | Step::Rest(_) | Step::Repeat(_), _) => Fill::Contents,
            (Step::Parameters, _) => Fill::Parameters,
            (Step::Arguments | Step::BoundPropagation | Step::Assignment, _) => Fill::Arguments,
            (_, Relation::Subtype { fill, .. } | Relation::Case { fill, .. }) => fill,
            (_, Relation::Call(_) | Relation::Empty(_) | Relation::Assigned(_)) => Fill::Arguments,
        };
        let relation = Relation::Subtype {
            actual,
            expected,
            fill,
        };
        self.derive_relation(parent, relation, step, None);
    }

    /// Add the child `actual <: expected` of a bound propagation, from a
    /// parent that imposed one bound and its partner that imposed the other
    fn propagate(&self, parent: ObligationId, actual: Term, expected: Term, partner: Partner) {
        assert_eq!(
            self.kind(actual),
            self.kind(expected),
            "derived constraint kind mismatch"
        );
        let relation = Relation::Subtype {
            actual,
            expected,
            fill: Fill::Arguments,
        };
        self.derive_relation(parent, relation, Step::BoundPropagation, Some(partner));
    }

    /// Add a child call obligation and a labeled dependency from its parent, a
    /// call whose callee it calls in its place
    fn derive_call(&self, parent: ObligationId, call: Call, step: Step) {
        assert_eq!(
            self.kind(call.callee),
            Kind::Type,
            "derived call kind mismatch"
        );
        self.derive_relation(parent, Relation::Call(call), step, None);
    }

    /// Add a child obligation and a labeled dependency from its parent
    fn derive_relation(
        &self,
        parent: ObligationId,
        relation: Relation,
        step: Step,
        partner: Option<Partner>,
    ) {
        // Recursion through variables is the occurs check's (see
        // [`Self::cyclic`]), so a step through one starts unguarded
        let guarded = self.tracks
            && !matches!(step, Step::BoundPropagation | Step::Assignment)
            && (self.guarded(parent) || self.guards(&step, self.relation(parent), relation));
        // A propagated bound is lenient only if both that imposed it are
        let lenient = self.lenient_at(parent)
            && step.keeps_value()
            && partner.is_none_or(|partner| self.lenient_at(partner.obligation));
        let child = self.enqueue(relation, Route { guarded, lenient });
        if step != Step::BoundPropagation && step != Step::Assignment {
            self.progress_mut(parent)
                .active
                .borrow_mut()
                .push((child, step.clone()));
        }
        self.link(parent, child, step, partner);
    }

    /// Whether `step` from `parent` to `child` takes a value apart, as a
    /// recursive alias must on each cycle (see `elab::wellformed`): a class's
    /// type argument, a function type's part, a schema item's type or key, but
    /// not an included schema, whose items are the schema's own, or a member a
    /// protocol requires of a class judged by its structure
    fn guards(&self, step: &Step, parent: Relation, child: Relation) -> bool {
        match step {
            Step::Argument { .. } | Step::Member { .. } => true,
            Step::Parameters | Step::Return | Step::Input | Step::Output => {
                matches!(parent, Relation::Subtype { .. })
            }
            Step::Item(_) | Step::Key(_) => match child {
                Relation::Subtype { actual, .. } => self.kind(actual) == Kind::Type,
                Relation::Call(_)
                | Relation::Empty(_)
                | Relation::Case { .. }
                | Relation::Assigned(_) => false,
            },
            _ => false,
        }
    }

    fn link(
        &self,
        parent: ObligationId,
        child: ObligationId,
        step: Step,
        partner: Option<Partner>,
    ) {
        self.add_dependency(parent, child, step, partner);
    }

    /// Charge the work budget, permanently marking exhaustion on failure.
    fn spend(&self) -> Result<(), Residual> {
        self.gas.spend()
    }

    /// Reject a traversal that reaches the configured recursion limit.
    fn depth(&self, depth: usize) -> Result<(), Residual> {
        if depth >= self.depth {
            Err(Residual::Limit)
        } else {
            Ok(())
        }
    }

    /// Interpret a binder coordinate in its environment, checking the replacement kind.
    fn lookup(&self, mut environment: EnvironmentId, depth: u16, slot: u16, kind: Kind) -> Term {
        for _ in 0..depth {
            assert_ne!(environment.0, 0, "unbound reference");
            environment = self.frame(environment).parent;
        }
        assert_ne!(environment.0, 0, "unbound reference");
        let value = self.frame(environment).group[usize::from(slot)];
        assert_eq!(self.kind(value), kind, "substitution kind mismatch");
        value
    }

    /// Follow root environment substitutions and committed assignments without exposing declarations.
    pub(crate) fn resolve(&self, mut term: Term) -> Result<Term, Residual> {
        for depth in 0.. {
            self.depth(depth)?;
            self.spend()?;
            if let Term::Infer(id) = term {
                if let Some(assigned) = self.assignment(id) {
                    term = assigned;
                    continue;
                }
                return Ok(term);
            }
            let Term::View(view) = term else {
                return Ok(term);
            };
            let Type::Bound { reference, kind } = *self.db.ty(view.ty) else {
                return Ok(term);
            };
            term = self.lookup(view.environment, reference.depth, reference.slot, kind);
        }
        unreachable!()
    }

    /// Whether a term is an erased argument, `*`
    fn is_star(&self, term: Term) -> Result<bool, Issue> {
        Ok(matches!(self.resolve(term)?, Term::View(view) if self.db.is_star(view.ty)))
    }

    /// The generic class's object a metatype is, `Meta(C)[*, …]` with every
    /// argument erased, as its class's instantiable object `[T…] Meta(C)[T…]`
    fn erased_object(&self, nominal: &Nominal) -> Result<Option<Term>, Issue> {
        if nominal.arguments.is_empty() {
            return Ok(None);
        }
        for &argument in &nominal.arguments {
            if !self.is_star(argument)? {
                return Ok(None);
            }
        }
        Ok(self
            .db
            .generic_object(nominal.declaration)
            .map(|object| self.closed(object)))
    }

    /// Whether any of a class's arguments is erased
    fn partly_erased(&self, nominal: &Nominal) -> Result<bool, Issue> {
        for &argument in &nominal.arguments {
            if self.is_star(argument)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether an exposed head is the dynamic type or schema
    fn is_unknown(&self, head: &Head) -> bool {
        matches!(head, Head::Structural(view) if matches!(self.db.ty(view.ty), Type::Unknown(_)))
    }

    /// Compare structure without substituting into the canonical database. Local
    /// quantifier references stay local; only free references consult a telescope.
    fn same(&self, a: Term, b: Term) -> Result<bool, Residual> {
        self.same_scoped(a, 0, b, 0, 0)
    }

    /// Compare contextual structure while tracking locally bound groups on each side.
    fn same_scoped(
        &self,
        a: Term,
        ad: u32,
        b: Term,
        bd: u32,
        depth: usize,
    ) -> Result<bool, Residual> {
        self.depth(depth)?;
        self.spend()?;
        // An assignment carries its own context, not the caller's local scope
        if let Term::Infer(id) = a
            && let Some(assigned) = self.assignment(id)
        {
            return self.same_scoped(assigned, 0, b, bd, depth + 1);
        }
        if let Term::Infer(id) = b
            && let Some(assigned) = self.assignment(id)
        {
            return self.same_scoped(a, ad, assigned, 0, depth + 1);
        }
        // A fresh literal is the same as its regular twin
        let regular = |term: Term| match term {
            Term::View(view) if matches!(self.db.ty(view.ty), Type::Fresh(_)) => {
                self.closed(self.db.regular(view.ty))
            }
            _ => term,
        };
        let (a, b) = (regular(a), regular(b));
        for (term, local, other, other_local, left) in [(a, ad, b, bd, true), (b, bd, a, ad, false)]
        {
            if let Term::View(view) = term
                && let Type::Bound { reference, kind } = *self.db.ty(view.ty)
                && u32::from(reference.depth) >= local
            {
                let value = self.lookup(
                    view.environment,
                    (u32::from(reference.depth) - local) as u16,
                    reference.slot,
                    kind,
                );
                return if left {
                    self.same_scoped(value, 0, other, other_local, depth + 1)
                } else {
                    self.same_scoped(other, other_local, value, 0, depth + 1)
                };
            }
        }
        if let (Term::Skolem(_), _) | (_, Term::Skolem(_)) = (a, b) {
            return Ok(a == b);
        }
        if a == b && ad == bd {
            return Ok(true);
        }
        let (Term::View(a), Term::View(b)) = (a, b) else {
            return Ok(false);
        };
        let at = self.db.ty(a.ty);
        let bt = self.db.ty(b.ty);
        if !at.same_shape(bt) {
            return Ok(false);
        }
        let mut ac = vec![];
        let mut bc = vec![];
        at.visit_children(|ty, groups| ac.push((ty, groups)));
        bt.visit_children(|ty, groups| bc.push((ty, groups)));
        for ((at, ag), (bt, bg)) in ac.into_iter().zip(bc) {
            if !self.same_scoped(a.child(at), ad + ag, b.child(bt), bd + bg, depth + 1)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Substitute fixed arguments whose binder bounds the caller has established.
    /// Population places every argument in its binder's slot, whatever the
    /// binder's kind or binding; only arguments after an expansion of unknown
    /// reach stay as written.
    fn instantiate(
        &self,
        binders: &[Binder],
        arguments: &[Argument],
        view: TypeView,
        parent: EnvironmentId,
    ) -> Result<(Vec<Term>, EnvironmentId), Issue> {
        assert!(
            binders.iter().all(|b| b.binding != Binding::Implicit),
            "implicit binder applied"
        );
        if arguments
            .iter()
            .any(|a| !matches!(a, Argument::Positional(_)))
        {
            return Err(Residual::GenericArguments.into());
        }
        // Every application has been checked by its producer, whether source
        // elaboration or a solver operation, so its arity must already match.
        if arguments.len() < binders.len()
            && binders[arguments.len()..]
                .iter()
                .any(|b| b.default.is_some())
        {
            return Err(Residual::Malformed.into());
        }
        assert_eq!(
            binders.len(),
            arguments.len(),
            "generic argument arity mismatch"
        );
        let args: Vec<_> = arguments
            .iter()
            .zip(binders)
            .map(|(arg, binder)| {
                let Argument::Positional(ty) = *arg else {
                    unreachable!()
                };
                // Resolving keeps environments from nesting through forwarded
                // binders, and a closed argument means the same in any, so a
                // recursive application unfolds to the same terms each time
                let term = match self.resolve(view.child(ty))? {
                    Term::View(view) if self.db.open_groups(view.ty) == 0 => self.closed(view.ty),
                    term => term,
                };
                assert_eq!(self.kind(term), binder.kind, "argument kind mismatch");
                Ok(term)
            })
            .collect::<Result<_, Residual>>()?;
        let environment = self.intern_environment(parent, args.clone());
        Ok((args, environment))
    }

    /// Expose the head form of a solver term. Well-formedness rejects cycles of
    /// transparent declarations, but this doesn't rely on it: exposing the same
    /// declaration or application twice is recursive.
    fn head(&self, mut term: Term) -> Result<Head, Issue> {
        let mut exposed = FxHashSet::default();
        for depth in 0.. {
            self.depth(depth)?;
            term = self.resolve(term)?;
            let view = match term {
                Term::View(view) => view,
                Term::Infer(id) => return Ok(Head::Infer(id)),
                Term::Skolem(id) => return Ok(Head::Skolem(id)),
            };
            match *self.db.ty(view.ty) {
                Type::Decl(id) => {
                    let decl = self.db.declaration(id);
                    if decl.source.kind.nominal() {
                        if matches!(self.db.ty(decl.ty), Type::Quantified { .. }) {
                            return Err(Residual::Malformed.into());
                        }
                        return Ok(Head::Nominal(Nominal {
                            declaration: id,
                            arguments: vec![],
                            environment: EnvironmentId::new(0),
                        }));
                    }
                    // An overloaded function is its overloads, which its
                    // implementation doesn't describe
                    if decl.source.kind == DeclKind::Function && !self.db.overloads(id).is_empty() {
                        let signature = |id: DeclId| self.db.declaration(id).ty;
                        let overloaded = self.db.intern(Type::Overloaded {
                            overloads: self
                                .db
                                .overloads(id)
                                .iter()
                                .map(|&id| signature(id))
                                .collect(),
                            function: Some(id),
                        });
                        return Ok(Head::Structural(TypeView {
                            ty: overloaded,
                            environment: EnvironmentId::new(0),
                        }));
                    }
                    // Declarations are closed, so their environment is irrelevant.
                    if !exposed.insert(self.closed(view.ty)) {
                        return Err(Residual::Recursive.into());
                    }
                    term = self.closed(decl.ty);
                }
                Type::Meta(id) | Type::Impl(id) => {
                    if matches!(
                        self.db.ty(self.db.declaration(id).ty),
                        Type::Quantified { .. }
                    ) {
                        return Err(Residual::Malformed.into());
                    }
                    let nominal = Nominal {
                        declaration: id,
                        arguments: vec![],
                        environment: EnvironmentId::new(0),
                    };
                    return Ok(match self.db.ty(view.ty) {
                        Type::Meta(_) => Head::Meta(nominal),
                        _ => Head::Impl(nominal),
                    });
                }
                Type::Apply { base, ref args, .. } => {
                    if !exposed.insert(term) {
                        return Err(Residual::Recursive.into());
                    }
                    // Scoped to this application: applications with different
                    // arguments can legitimately expose the same constructor.
                    let mut constructors = FxHashSet::default();
                    let mut base = view.child(base);
                    let (nominal, form, constructor) = loop {
                        self.spend()?;
                        base = self.resolve(base)?;
                        let Term::View(base_view) = base else {
                            return Err(Residual::Malformed.into());
                        };
                        // A metatype or implementation is applied as its class is
                        let (id, form) = match *self.db.ty(base_view.ty) {
                            Type::Decl(id) => (id, None),
                            Type::Meta(id) => (id, Some(true)),
                            Type::Impl(id) => (id, Some(false)),
                            _ => break (None, None, base_view),
                        };
                        let decl = self.db.declaration(id);
                        let constructor = TypeView {
                            ty: decl.ty,
                            environment: EnvironmentId::new(0),
                        };
                        if form.is_some() || decl.source.kind.nominal() {
                            break (Some(id), form, constructor);
                        }
                        if !constructors.insert(id) {
                            return Err(Residual::Recursive.into());
                        }
                        base = Term::View(constructor);
                    };
                    let Type::Quantified { binders, body } = self.db.ty(constructor.ty) else {
                        panic!("generic argument arity mismatch");
                    };
                    let (arguments, environment) =
                        self.instantiate(binders, args, view, constructor.environment)?;
                    if let Some(declaration) = nominal {
                        // A written `Meta[C[A]]` or `Impl[C[A]]` of a class known
                        // only here, such as a binder's, is the class's metatype or
                        // implementation. Of anything else, it's as written.
                        if let Some(meta) = self.written_metatype(declaration)
                            && let [argument] = arguments[..]
                            && let Head::Nominal(class) = self.head(argument)?
                            && self.db.declaration(class.declaration).source.kind == DeclKind::Class
                        {
                            return Ok(match meta {
                                true => Head::Meta(class),
                                false => Head::Impl(class),
                            });
                        }
                        let nominal = Nominal {
                            declaration,
                            arguments,
                            environment,
                        };
                        return Ok(match form {
                            Some(true) => Head::Meta(nominal),
                            Some(false) => Head::Impl(nominal),
                            None => Head::Nominal(nominal),
                        });
                    }
                    term = self.view(*body, environment);
                }
                // A fresh literal relates as its regular twin
                Type::Fresh(_) => term = self.closed(self.db.regular(view.ty)),
                // A projection, restriction or member schema is evaluated as
                // far as it can be; one that can't relates only as itself
                _ if self.projective(view.ty) => match self.evaluate(view, Approximation::Exact)? {
                    Evaluation::Exact(evaluated) => term = evaluated,
                    Evaluation::Stuck { waiting: true } => return Err(Residual::Inference.into()),
                    Evaluation::Stuck { waiting: false }
                    | Evaluation::Upper(..)
                    | Evaluation::Lower(..)
                    | Evaluation::Sufficient(_) => return Ok(Head::Structural(view)),
                },
                _ => return Ok(Head::Structural(view)),
            }
        }
        unreachable!()
    }

    /// A closed schema with each transparent declaration and restriction it is
    /// or includes replaced by what it stands for, or `None` if it has none. A
    /// restriction that doesn't hold is its issue. A schema
    /// included along its own path of inclusions is recursive, which
    /// well-formedness rejects, but this doesn't rely on it.
    ///
    /// `variance` is how the schema is used, which permits approximating it:
    /// where it's covariant, a repeated schema interning hasn't reduced is
    /// widened to any count of its positions, `{*T}`, which every count's is
    /// below. Elsewhere it stays as itself.
    pub(super) fn exposed_schema(
        &self,
        schema: TypeId,
        variance: Variance,
    ) -> Result<Option<TypeId>, Issue> {
        self.expose_schema(schema, variance, &mut Vec::new())
    }

    fn expose_schema(
        &self,
        schema: TypeId,
        variance: Variance,
        path: &mut Vec<TypeId>,
    ) -> Result<Option<TypeId>, Issue> {
        self.spend()?;
        self.depth(path.len())?;
        if path.contains(&schema) {
            return Err(Residual::Recursive.into());
        }
        // A restriction that holds is its schema
        if let Type::Restricted {
            schema: restricted,
            restriction,
        } = *self.db.ty(schema)
        {
            let held = self.restricted(restricted, restriction)?;
            path.push(schema);
            let exposed = self.expose_schema(held, variance, path);
            path.pop();
            return Ok(Some(exposed?.unwrap_or(held)));
        }
        // A member schema is the schema it lists
        if let Type::Fields { target, access } = *self.db.ty(schema) {
            return self.fields(target, access).map(Some);
        }
        if let Type::Repeat { item, .. } = *self.db.ty(schema) {
            return Ok((variance == Variance::Covariant).then(|| self.any_count(item)));
        }
        let mut exposed = None;
        let mut current = schema;
        let transparent = match *self.db.ty(schema) {
            Type::Decl(id) => !self.db.declaration(id).source.kind.nominal(),
            Type::Apply { .. } => true,
            _ => false,
        };
        if transparent {
            let Head::Structural(view) = self.head(self.closed(schema))? else {
                return Ok(None);
            };
            current = self.reify(Term::View(view))?;
            exposed = Some(current);
        }
        let Type::Schema(items) = self.db.ty(current) else {
            return Ok(exposed);
        };
        path.push(schema);
        let mut changed = false;
        let mut rebuilt = Vec::with_capacity(items.len());
        for item in items.iter() {
            let element = match item.element {
                Element::Include(inner) => match self.expose_schema(inner, variance, path) {
                    Ok(Some(inner)) => {
                        changed = true;
                        Element::Include(inner)
                    }
                    Ok(None) => item.element.clone(),
                    Err(issue) => {
                        path.pop();
                        return Err(issue);
                    }
                },
                ref element => element.clone(),
            };
            rebuilt.push(SchemaItem {
                multiplicity: item.multiplicity,
                element,
            });
        }
        path.pop();
        Ok(match changed {
            true => Some(self.db.intern(Type::Schema(rebuilt.into()))),
            false => exposed,
        })
    }

    /// `{*item}`, which a repeated schema of any count is below
    pub(super) fn any_count(&self, item: TypeId) -> TypeId {
        let position = SchemaItem {
            multiplicity: Multiplicity::Repeated,
            element: Element::Positional(item),
        };
        self.db.intern(Type::Schema(vec![position].into()))
    }

    /// The variance a projecting intrinsic's declaration gives the schema it
    /// takes first, which bounds how far evaluating it may approximate the
    /// schema (see [`Self::exposed_schema`]). Invariant if `std` doesn't
    /// declare it.
    pub(super) fn schema_variance(&self, intrinsic: Intrinsic) -> Variance {
        let binders = self
            .db
            .intrinsic(intrinsic)
            .and_then(|ty| match *self.db.ty(ty) {
                Type::Decl(decl) => Some(self.db.declaration(decl).ty),
                _ => None,
            })
            .and_then(|ty| match self.db.ty(ty) {
                Type::Quantified { binders, .. } => binders.first().map(|binder| binder.variance),
                _ => None,
            });
        binders.unwrap_or(Variance::Invariant)
    }

    /// A term's head, with a metatype's widened to `Type[C[A]]`'s, as it
    /// relates to anything but a metatype
    fn widened_head(&self, term: Term) -> Result<Head, Issue> {
        let head = self.head(term)?;
        self.widened(head)
    }

    /// What a metatype's head reaches: `Type[C[A]]`'s, `Meta[X]`'s of what isn't
    /// a class: `Type[X]`'s, and an implementation's: `Value`'s. Any other is
    /// itself.
    fn widened(&self, head: Head) -> Result<Head, Issue> {
        match head {
            Head::Meta(nominal) => self.head(self.metatype_reach(&nominal)?),
            Head::Impl(_) => self.head(self.implementation_reach()?),
            Head::Nominal(nominal) if self.written_metatype(nominal.declaration) == Some(true) => {
                self.head(self.written_meta_reach(&nominal)?)
            }
            head => Ok(head),
        }
    }

    /// What an implementation reaches besides its class's methods: `std.Impl`'s
    /// superclass, `Value`, since `std.Impl` itself is applied to the class
    fn implementation_reach(&self) -> Result<Term, Issue> {
        let class = self
            .db
            .intrinsic(Intrinsic::Value)
            .ok_or(Residual::MissingIntrinsic(Intrinsic::Value))?;
        Ok(self.closed(class))
    }

    /// What `Meta[X]` reaches when `X` isn't a class: `Type[X]`
    fn written_meta_reach(&self, nominal: &Nominal) -> Result<Term, Issue> {
        let class_type = self
            .db
            .intrinsic(Intrinsic::Type)
            .ok_or(Residual::MissingIntrinsic(Intrinsic::Type))?;
        let [argument] = nominal.arguments[..] else {
            return Err(Residual::Malformed.into());
        };
        let bound = self.db.intern(Type::Bound {
            reference: BoundRef::new(0, 0),
            kind: self.kind(argument),
        });
        let widened = self.db.intern(Type::Apply {
            base: class_type,
            args: vec![Argument::Positional(bound)].into(),
            kind: Kind::Type,
        });
        Ok(self.view(widened, nominal.environment))
    }

    /// Whether a declaration is the intrinsic `Meta` (`true`) or `Impl`
    /// (`false`), whose application to a class is its metatype or
    /// implementation
    fn written_metatype(&self, declaration: DeclId) -> Option<bool> {
        let decl = self.db.intern(Type::Decl(declaration));
        match Some(decl) {
            ty if ty == self.db.intrinsic(Intrinsic::Meta) => Some(true),
            ty if ty == self.db.intrinsic(Intrinsic::Impl) => Some(false),
            _ => None,
        }
    }

    /// The instance a metatype's or implementation's nominal is of, `C[A]`
    fn instance_of(&self, nominal: &Nominal) -> Term {
        // The class's arguments are the environment's, in order
        let args: Vec<_> = nominal
            .arguments
            .iter()
            .enumerate()
            .map(|(slot, &argument)| {
                Argument::Positional(self.db.intern(Type::Bound {
                    reference: BoundRef::new(0, slot),
                    kind: self.kind(argument),
                }))
            })
            .collect();
        let base = self.db.intern(Type::Decl(nominal.declaration));
        let instance = match args.is_empty() {
            true => base,
            false => self.db.intern(Type::Apply {
                base,
                args: args.into(),
                kind: Kind::Type,
            }),
        };
        self.view(instance, nominal.environment)
    }

    /// What a metatype reaches, `Type[C[A]]`, given its class applied to its
    /// arguments
    fn metatype_reach(&self, nominal: &Nominal) -> Result<Term, Issue> {
        // The class's arguments are the environment's, in order
        let args = nominal
            .arguments
            .iter()
            .enumerate()
            .map(|(slot, &argument)| {
                Argument::Positional(self.db.intern(Type::Bound {
                    reference: BoundRef::new(0, slot),
                    kind: self.kind(argument),
                }))
            })
            .collect();
        let meta = self.db.meta(nominal.declaration, args);
        let widened = self
            .db
            .widen_meta(meta)
            .ok_or(Residual::MissingIntrinsic(Intrinsic::Type))?;
        Ok(self.view(widened, nominal.environment))
    }

    /// Walk supertypes in MRO order, carrying substitutions through each edge.
    /// A failed first match is final. Earlier incomplete branches also stop the
    /// search: skipping one could choose an ancestor out of MRO order. A
    /// protocol reached as several instances isn't found (see
    /// [`Self::repeated`]).
    fn ancestor(
        &self,
        current: Nominal,
        target: DeclId,
        path: &mut FxHashSet<DeclId>,
        depth: usize,
    ) -> Result<Option<Nominal>, Issue> {
        self.ancestor_in(current, target, false, path, depth)
    }

    /// [`Self::ancestor`], following only the supertypes the runtime inherits
    /// from when `runtime`
    fn ancestor_in(
        &self,
        current: Nominal,
        target: DeclId,
        runtime: bool,
        path: &mut FxHashSet<DeclId>,
        depth: usize,
    ) -> Result<Option<Nominal>, Issue> {
        if self.repeated(current.declaration, target) {
            return Ok(None);
        }
        self.mro(
            current,
            runtime,
            path,
            depth,
            &mut |visited| match visited {
                Visited::Nominal(nominal) if nominal.declaration == target => {
                    Ok(Some(nominal.clone()))
                }
                Visited::Nominal(_) => Ok(None),
                Visited::Structural => Err(Residual::Unsupported(
                    "an ancestor search through a structural supertype",
                )
                .into()),
            },
        )
    }

    /// Visit `current` and its ancestors in MRO order, left to right and depth
    /// first, until `visit` finds something. A supertype that isn't nominal is
    /// visited as structural, and its ancestors are unknown.
    fn preorder<T>(
        &self,
        current: Nominal,
        path: &mut FxHashSet<DeclId>,
        depth: usize,
        visit: &mut impl FnMut(Visited<'_>) -> Result<Option<T>, Issue>,
    ) -> Result<Option<T>, Issue> {
        self.mro(current, false, path, depth, visit)
    }

    /// [`Self::preorder`], following only the supertypes the runtime inherits
    /// from when `runtime`
    fn mro<T>(
        &self,
        current: Nominal,
        runtime: bool,
        path: &mut FxHashSet<DeclId>,
        depth: usize,
        visit: &mut impl FnMut(Visited<'_>) -> Result<Option<T>, Issue>,
    ) -> Result<Option<T>, Issue> {
        self.mro_flagged(current, runtime, true, path, depth, &mut |visited, _| {
            visit(visited)
        })
    }

    /// [`Self::mro`], also telling `visit` whether every edge on the path to what
    /// it visits is one the runtime inherits, starting from `inherited`
    fn mro_flagged<T>(
        &self,
        current: Nominal,
        runtime: bool,
        inherited: bool,
        path: &mut FxHashSet<DeclId>,
        depth: usize,
        visit: &mut impl FnMut(Visited<'_>, bool) -> Result<Option<T>, Issue>,
    ) -> Result<Option<T>, Issue> {
        let mut found = None;
        self.mro_each(
            current,
            runtime,
            inherited,
            path,
            depth,
            &mut |visited, inherited| {
                found = visit(visited, inherited)?;
                Ok(found.is_some())
            },
        )?;
        Ok(found)
    }

    /// [`Self::mro_flagged`], not monomorphized for each visitor: `visit` says
    /// whether it found what it looks for, which stops the walk
    fn mro_each(
        &self,
        current: Nominal,
        runtime: bool,
        inherited: bool,
        path: &mut FxHashSet<DeclId>,
        depth: usize,
        visit: &mut dyn FnMut(Visited<'_>, bool) -> Result<bool, Issue>,
    ) -> Result<bool, Issue> {
        self.depth(depth)?;
        self.spend()?;
        if visit(Visited::Nominal(&current), inherited)? {
            return Ok(true);
        }
        if !path.insert(current.declaration) {
            return Err(Residual::Recursive.into());
        }
        let supers = &self.db.declaration(current.declaration).supertypes;
        for supertype in supers
            .iter()
            .filter(|supertype| supertype.runtime || !runtime)
        {
            let head = self.head(self.view(supertype.ty, current.environment))?;
            let inherited = inherited && supertype.runtime;
            let found = match head {
                Head::Nominal(next) => {
                    self.mro_each(next, runtime, inherited, path, depth + 1, visit)?
                }
                _ => visit(Visited::Structural, inherited)?,
            };
            if found {
                return Ok(true);
            }
        }
        path.remove(&current.declaration);
        Ok(false)
    }

    /// Whether a skolem of `skolem`'s scope is visible in `scope`: `skolem` is it
    /// or a scope it's inside
    fn visible(&self, mut scope: ScopeId, skolem: ScopeId) -> bool {
        loop {
            if scope == skolem {
                return true;
            }
            if scope == ScopeId::new(0) {
                return false;
            }
            scope = self.extent(scope).parent;
        }
    }

    /// Process queued obligations to quiescence or exhaustion and report each submitted root.
    pub(crate) fn solve(&mut self) -> Vec<Outcome> {
        self.quiesce();
        self.report()
    }

    /// Report each submitted root, once solving is quiescent
    pub(crate) fn report(&self) -> Vec<Outcome> {
        let culprits = Culprits::default();
        let outcomes: Vec<Outcome> = (0..self.roots.len())
            .map(|index| self.outcome_among(ConstraintId::new(index), &culprits))
            .collect();
        #[cfg(feature = "debug")]
        for (index, outcome) in outcomes.iter().enumerate() {
            // The first diagnostic that explains the status
            let issue = outcome.diagnostics.iter().find_map(|diagnostic| {
                match (outcome.status, diagnostic.issue) {
                    (Status::Contradicted, Issue::Contradiction(contradiction)) => {
                        Some(format!(" ({contradiction:?})"))
                    }
                    (Status::Unresolved, Issue::Residual(residual)) => {
                        Some(format!(" ({residual:?})"))
                    }
                    _ => None,
                }
            });
            let issue = issue.unwrap_or_default();
            trace!(self, "#{index}: {:?}{issue}", outcome.status);
        }
        outcomes
    }

    /// Process queued obligations to quiescence or exhaustion. Trials then judge
    /// alternatives, and settling a scope's variables commits choices, so solving
    /// resumes after each one that changes something. Nothing is reported: a
    /// caller that wants each root's outcome uses [`Self::solve`].
    pub(crate) fn quiesce(&mut self) {
        self.quiesce_until(false);
    }

    /// [`Self::quiesce`], stopping at the first contradiction if `contradicted`.
    /// A solver's own derivations are conjunctive and contradictions are final,
    /// since bounds only grow, so in a closed solver with one root that
    /// contradiction decides the root. Alternatives are rejected on forks and
    /// contradict the judgment only once none is left. The contradiction
    /// stopped at, if any.
    fn quiesce_until(&mut self, contradicted: bool) -> Option<Contradiction> {
        loop {
            loop {
                while !self.gas.is_exhausted() && !self.queue.is_empty() {
                    let mut batch = std::mem::take(&mut self.queue);
                    for id in batch.drain() {
                        let node = self.progress_mut(id);
                        node.queued.set(false);
                        node.active.borrow_mut().clear();
                        let result = self
                            .spend()
                            .map_err(Issue::from)
                            .and_then(|()| self.subscribe(id).map_err(Issue::from))
                            .and_then(|()| self.reduce(id));
                        node.state.set(match result {
                            Ok(()) => State::Reduced,
                            Err(issue) => State::Issue(issue),
                        });
                        if let Err(Issue::Contradiction(_) | Issue::Residual(Residual::Ambiguous)) =
                            result
                        {
                            self.flagged.push(id);
                        }
                        if contradicted && let Err(Issue::Contradiction(found)) = result {
                            trace!(self, "#0: Contradicted ({found:?}), stopping");
                            return Some(found);
                        }
                        if self.gas.is_exhausted() {
                            break;
                        }
                    }
                }
                if self.gas.is_exhausted() {
                    break;
                }
                let mut assigned = false;
                for id in self.variable_ids() {
                    if self.clean(id) && self.assignment(id).is_none() {
                        match self.try_assign(id) {
                            Ok(changed) => assigned |= changed,
                            // Spending marked the budget exhausted. A structural
                            // limit only leaves this variable unassigned.
                            Err(Residual::Exhausted) => break,
                            Err(_) => {}
                        }
                    }
                }
                if !assigned && self.queue.is_empty() {
                    break;
                }
            }
            if self.gas.is_exhausted() {
                break;
            }
            if !self.try_alternatives() && !self.assign_results() && !self.settle() {
                break;
            }
        }
        None
    }

    /// Assign each call result what the signatures its call reached give, once
    /// trials have chosen among them and they're closed. Whether one was assigned.
    fn assign_results(&self) -> bool {
        let mut assigned = false;
        for id in self.variable_ids() {
            if !self.variable(id).result || self.assignment(id).is_some() {
                continue;
            }
            let lower: Result<Vec<TypeId>, _> = self
                .bounds(id)
                .lower()
                .map(|term| self.reify(term))
                .collect();
            let Ok(lower) = lower else {
                continue;
            };
            if lower.is_empty() {
                continue;
            }
            if let Some(ty) = self.join(Kind::Type, &lower) {
                self.assign(id, self.closed(ty));
                assigned = true;
            }
        }
        assigned
    }

    /// Commit a choice for a variable of a skolem scope, which nothing outside
    /// its judgment sees, or of the root scope in a closed solver: a default
    /// for one, innermost scope first and in creation order, so each follows
    /// what an earlier one forces. A default that fails for an unsolved
    /// variable in the lower bounds isn't tried again until that one is solved
    /// (see [`Self::blocker`]). Without a default, every variable of the
    /// innermost scope that nothing is below takes bottom, the least choice:
    /// each would whichever went first. Whether any was committed.
    fn settle(&self) -> bool {
        let mut pending: Vec<InferVarId> = self
            .variable_ids()
            .filter(|&id| {
                (self.closed
                    || self.variable(id).scope != ScopeId::new(0)
                    || self.owned.is_some_and(|owned| id.index() >= owned))
                    && self.assignment(id).is_none()
            })
            .collect();
        pending.sort_by_key_dyn(&mut |&id| {
            std::cmp::Reverse(self.extent(self.variable(id).scope).depth)
        });
        for &id in &pending {
            // A default follows the variable's bounds and what they hold, so
            // one that failed fails again until those change
            if !self.unsettled(id) {
                continue;
            }
            self.gas.count(|counts| counts.tried += 1);
            match self.default_term(id, false, false) {
                Ok(_) => {
                    self.gas.count(|counts| counts.settles += 1);
                    return true;
                }
                Err(Residual::Exhausted) => break,
                Err(Residual::Inference) => match self.blocker(id) {
                    Ok(blocker) => self.settled(id, blocker),
                    Err(_) => break,
                },
                Err(_) => self.settled(id, None),
            }
        }
        // Assigning one only schedules what waits on it, so none gains a bound
        // from another before all of them are committed
        let mut depth = None;
        for &id in &pending {
            if self.variable(id).kind != Kind::Type || self.bounds(id).lower().next().is_some() {
                continue;
            }
            let own = self.extent(self.variable(id).scope).depth;
            if *depth.get_or_insert(own) != own {
                break;
            }
            self.state_mut(id).mark(VariableFlags::DEFAULTED);
            self.assign(id, self.closed(self.db.bottom()));
        }
        if depth.is_some() {
            self.gas.count(|counts| counts.settles += 1);
        }
        depth.is_some()
    }

    /// The first unsolved variable in the lower bounds a variable's default
    /// reads (see [`Self::default_term`]), which fails until that one is solved
    fn blocker(&self, id: InferVarId) -> Result<Option<InferVarId>, Residual> {
        let remainder = self.variable(id).remainder;
        for term in self.seen_lower(id)? {
            // A remainder's default leaves these out
            if remainder && matches!(self.resolve(term)?, Term::Infer(_)) {
                continue;
            }
            let mut blocker = None;
            let _ = self.solved_leaves(term, &mut |leaf| match leaf {
                Term::Infer(leaf) => {
                    blocker = Some(leaf);
                    Break(())
                }
                _ => Continue(()),
            })?;
            if blocker.is_some() {
                return Ok(blocker);
            }
        }
        Ok(None)
    }

    /// Whether a cycle of premises proves its judgments coinductively: the
    /// obligations on it in order, each reached by the step before it from the
    /// one before, and the last back to the first by `back`. A subtype judgment
    /// is assumed while it's proven, so one revisited past a guarded step (see
    /// [`Self::guards`]) holds. It needn't be closed: an obligation is interned
    /// by its terms, so the one revisited constrains the same variables and
    /// rigids, as a protocol's quantified method does between unfoldings.
    /// Recursion through variables runs along bound propagation, which is no
    /// premise, and is the occurs check's (see [`Self::cyclic`]).
    fn coinductive(
        &self,
        cycle: &[ObligationId],
        steps: &[Option<Step>],
        back: Option<&Step>,
    ) -> bool {
        let edges = cycle
            .iter()
            .zip(cycle.iter().skip(1).chain(cycle.first()))
            .zip(steps.iter().map(Option::as_ref).chain([back]));
        cycle
            .iter()
            .all(|&id| matches!(self.relation(id), Relation::Subtype { .. }))
            && edges.into_iter().any(|((&from, &to), step)| {
                step.is_some_and(|step| self.guards(step, self.relation(from), self.relation(to)))
            })
    }

    /// Whether an obligation relates closed types, so that a cycle through it
    /// without a guard is ill-formed rather than awaiting inference
    fn closed_relation(&self, id: ObligationId) -> bool {
        match self.relation(id) {
            Relation::Subtype {
                actual, expected, ..
            }
            | Relation::Case {
                actual, expected, ..
            } => self.reify(actual).is_ok() && self.reify(expected).is_ok(),
            Relation::Call(_) | Relation::Empty(_) | Relation::Assigned(_) => false,
        }
    }

    /// Trace a root through its dependencies to collect issues and determine its status.
    fn outcome(&self, constraint: ConstraintId) -> Outcome {
        self.outcome_among(constraint, &Culprits::default())
    }

    /// [`Self::outcome`], sharing what reaches a contradiction with other roots
    /// judged in the same state
    fn outcome_among(&self, constraint: ConstraintId, culprits: &Culprits) -> Outcome {
        let root = &self.roots[constraint.index()];
        let (status, diagnostics) = self.trace_root(root, culprits);
        Outcome {
            constraint,
            status,
            diagnostics,
            provenance: root.provenance.clone(),
        }
    }

    /// The status of a root obligation, and the issues that decide it
    fn trace_root(&self, root: &Root, culprits: &Culprits) -> (Status, Vec<Diagnostic>) {
        let Root {
            obligation: root,
            ref provenance,
            ..
        } = *root;
        let mut diagnostics = vec![];
        // Iterative DFS keeps reporting safe even when the obligation graph is
        // deep. Each entry carries the edge that reached it, and the origins
        // carried along it. An obligation is interned by its terms, so one may
        // be a premise for several places in source, as arguments that don't
        // fit alike are: it's visited once for each place its actual side
        // comes from.
        let mut found = FxHashMap::default();
        let site = |origins: &Provenance| origins.actual.as_ref().map(|origin| origin.site);
        let mut stack: Vec<(ObligationId, bool, Option<Dependency>, Provenance)> =
            vec![(root, false, None, provenance.clone())];
        let mut active = FxHashSet::default();
        let mut visited = FxHashSet::default();
        let mut path = vec![];
        // The step into each obligation on the path, and the edge into each
        // after the root
        let mut steps = vec![];
        let mut edges = vec![];
        while let Some((id, exit, edge, origins)) = stack.pop() {
            if exit {
                active.remove(&id);
                path.pop();
                steps.pop();
                edges.truncate(path.len().saturating_sub(1));
                continue;
            }
            let step = edge.as_ref().map(|edge| edge.step.clone());
            if active.contains(&id) {
                let start = path.iter().rposition(|&on| on == id).unwrap();
                if !self.coinductive(&path[start..], &steps[start + 1..], step.as_ref()) {
                    // A rigid or skolem is below only what its bound is. Its
                    // bound's being so can't rest on that again without a
                    // guard, as it would where the bound maps over it.
                    let bound = |step: &Option<Step>| {
                        matches!(step, Some(Step::RigidBound | Step::SkolemBound))
                    };
                    let after = steps[start + 1..].iter().chain([&step]);
                    if let Some(from) = after.into_iter().position(bound) {
                        diagnostics.push(Diagnostic {
                            issue: Issue::Contradiction(Contradiction::Rigid),
                            path: path[..=start + from].to_vec(),
                            edges: edges[..start + from].to_vec(),
                        });
                        continue;
                    }
                    // A closed cycle needs a guard that well-formedness
                    // ensures; one through an open judgment rests on inference
                    let residual = match path[start..].iter().all(|&on| self.closed_relation(on)) {
                        true => Residual::Recursive,
                        false => Residual::Cycle,
                    };
                    let mut cycle = path.clone();
                    cycle.push(id);
                    let mut back = edges.clone();
                    back.extend(edge);
                    diagnostics.push(Diagnostic {
                        issue: residual.into(),
                        path: cycle,
                        edges: back,
                    });
                }
                continue;
            }
            if !visited.insert((id, site(&origins))) {
                continue;
            }
            active.insert(id);
            path.push(id);
            steps.push(step);
            edges.extend(edge);
            match self.progress(id).state.get() {
                State::Pending => diagnostics.push(Diagnostic {
                    issue: Residual::Exhausted.into(),
                    path: path.clone(),
                    edges: edges.clone(),
                }),
                State::Issue(issue) => diagnostics.push(Diagnostic {
                    issue,
                    path: path.clone(),
                    edges: edges.clone(),
                }),
                State::Reduced => {}
            }
            stack.push((id, true, None, Provenance::NONE));
            let premises = self.progress(id).active.borrow();
            for dependency in self
                .dependencies(id)
                .into_iter()
                .filter(|d| premises.contains(&(d.obligation, d.step.clone())))
            {
                let carried = self.carry_edge(origins.clone(), &dependency, &mut found);
                stack.push((dependency.obligation, false, Some(dependency), carried));
            }
        }
        // A judgment that waits on a variable whose solution would refer to
        // itself says so
        let inference = Issue::Residual(Residual::Inference);
        if diagnostics.iter().any(|d| d.issue == inference) {
            let cyclic = culprits
                .cyclic
                .get_or_init(|| self.cyclic().unwrap_or_default());
            for diagnostic in &mut diagnostics {
                if diagnostic.issue == inference
                    && diagnostic.path.last().is_some_and(|id| cyclic.contains(id))
                {
                    diagnostic.issue = Residual::Cycle.into();
                }
            }
        }
        // Historical edges explain contradictions, but are not current proof
        // premises. A path through an assignment explains a contradiction only by
        // what the assignment was drawn from, so one is taken only where no other
        // reaches it.
        for assignments in [false, true] {
            let within = culprits.contradicted[usize::from(assignments)].get_or_init(|| {
                self.reaching(assignments, |id| {
                    matches!(
                        self.progress(id).state.get(),
                        State::Issue(Issue::Contradiction(_))
                    )
                })
            });
            let _ = self.history(root, assignments, Some(within), |id, path| {
                if let State::Issue(issue @ Issue::Contradiction(_)) = self.progress(id).state.get()
                    && !diagnostics
                        .iter()
                        .any(|d| d.path.last() == Some(&id) && d.issue == issue)
                {
                    diagnostics.push(Diagnostic {
                        issue,
                        path: path.to_vec(),
                        edges: path.edges(),
                    });
                }
                Continue(())
            });
        }
        // A variable that can't settle leaves its judgments waiting on
        // inference, though what keeps it unsettled may be a trial its bounds
        // reached, left ambiguous. Propagated bounds aren't premises, so that
        // reason is found the way contradictions are, and replaces the wait.
        if !diagnostics.is_empty() && diagnostics.iter().all(|d| d.issue == inference) {
            let ambiguous = Issue::Residual(Residual::Ambiguous);
            let mut found = Vec::new();
            let within = culprits.ambiguous.get_or_init(|| {
                self.reaching(false, |id| {
                    matches!(self.progress(id).state.get(), State::Issue(issue) if issue == ambiguous)
                })
            });
            let _ = self.history(root, false, Some(within), |id, path| {
                if let State::Issue(issue) = self.progress(id).state.get()
                    && issue == ambiguous
                {
                    found.push(Diagnostic {
                        issue: ambiguous,
                        path: path.to_vec(),
                        edges: path.edges(),
                    });
                }
                Continue(())
            });
            if !found.is_empty() {
                diagnostics = found;
            }
        }
        // What the budget left undone explains the rest, so it's reported first
        if self.gas.is_exhausted() {
            diagnostics.insert(
                0,
                Diagnostic {
                    issue: Residual::Exhausted.into(),
                    path: vec![root],
                    edges: vec![],
                },
            );
        }
        let status = if diagnostics
            .iter()
            .any(|d| matches!(d.issue, Issue::Contradiction(_)))
        {
            Status::Contradicted
        } else if diagnostics.is_empty() {
            Status::Proven
        } else {
            Status::Unresolved
        };
        (status, diagnostics)
    }
}

/// What's found once for the roots judged in one state: the obligations that
/// reach a contradiction, with and without assignments, and those that reach
/// an ambiguous trial (see [`Solver::reaching`])
#[derive(Default)]
struct Culprits {
    contradicted: [OnceCell<FxHashSet<ObligationId>>; 2],
    ambiguous: OnceCell<FxHashSet<ObligationId>>,
    /// Those that bound a variable whose solution would refer to itself (see
    /// [`Solver::cyclic`])
    cyclic: OnceCell<FxHashSet<ObligationId>>,
}

/// The path [`Solver::history`] reached an obligation by
#[derive(Clone, Copy)]
struct Trail<'a> {
    /// Each obligation reached, with the index of the one it was reached from
    /// and the edge from it
    steps: &'a [(ObligationId, Option<(usize, Dependency)>)],
    at: usize,
}

impl Trail<'_> {
    /// The obligations on the path, from the root
    fn to_vec(self) -> Vec<ObligationId> {
        let mut path = Vec::new();
        let mut at = Some(self.at);
        while let Some(index) = at {
            let (id, ref parent) = self.steps[index];
            path.push(id);
            at = parent.as_ref().map(|&(parent, _)| parent);
        }
        path.reverse();
        path
    }

    /// The edges the path takes, from the root
    fn edges(self) -> Vec<Dependency> {
        let mut edges = Vec::new();
        let mut at = self.at;
        while let (_, Some((parent, edge))) = &self.steps[at] {
            edges.push(edge.clone());
            at = *parent;
        }
        edges.reverse();
        edges
    }
}

impl Solver<'_> {
    /// Walk the edges recorded from `root`, depth first, visiting each
    /// obligation reached once, with the path through the first edge found to
    /// it. Without `assignments`, it doesn't take assignments. A diagnostic
    /// reads a path through one only where no other reaches its obligation, as
    /// [`Self::trace_root`] does, and as [`Self::path_to`] does. With `within`,
    /// it visits only those obligations, which must include every one on a
    /// path to one the visit looks for (see [`Self::reaching`]).
    fn history(
        &self,
        root: ObligationId,
        assignments: bool,
        within: Option<&FxHashSet<ObligationId>>,
        mut visit: impl FnMut(ObligationId, Trail<'_>) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        let inside = |id| within.is_none_or(|within| within.contains(&id));
        if !inside(root) {
            return Continue(());
        }
        let mut steps = vec![(root, None)];
        let mut history = vec![0];
        let mut seen = FxHashSet::from_iter([root]);
        while let Some(at) = history.pop() {
            let id = steps[at].0;
            visit(id, Trail { steps: &steps, at })?;
            for dependency in self.dependencies(id) {
                if !assignments && dependency.step == Step::Assignment
                    || !inside(dependency.obligation)
                    || !seen.insert(dependency.obligation)
                {
                    continue;
                }
                history.push(steps.len());
                steps.push((dependency.obligation, Some((at, dependency))));
            }
        }
        Continue(())
    }

    /// The obligations that reach a contradicted or ambiguous one `target`
    /// accepts, by the edges [`Self::history`] walks
    fn reaching(
        &self,
        assignments: bool,
        target: impl Fn(ObligationId) -> bool,
    ) -> FxHashSet<ObligationId> {
        let mut pending: Vec<ObligationId> = self
            .every_flagged()
            .into_iter()
            .filter(|&id| target(id))
            .collect();
        let mut reaching: FxHashSet<ObligationId> = pending.iter().copied().collect();
        while let Some(id) = pending.pop() {
            for link in self.parents(id) {
                if (assignments || !link.assignment) && reaching.insert(link.parent) {
                    pending.push(link.parent);
                }
            }
        }
        reaching
    }

    /// The edges of the path a diagnostic would read from a root to `target`,
    /// with the root's provenance: from the first root, in the order they're
    /// registered, that reaches it as [`Self::history`] walks, preferring one
    /// that doesn't take an assignment. The roots of solvers this one is
    /// nested in come first, as a fork's follow its parent's once absorbed.
    fn path_to(&self, target: ObligationId) -> Option<(Provenance, Vec<Dependency>)> {
        let roots = self.every_root();
        for assignments in [false, true] {
            for root in &roots {
                let mut found = None;
                let _ = self.history(root.obligation, assignments, None, |id, path| {
                    if id != target {
                        return Continue(());
                    }
                    found = Some(path.edges());
                    Break(())
                });
                if let Some(edges) = found {
                    return Some((root.provenance.clone(), edges));
                }
            }
        }
        None
    }

    /// The roots of this solver and those it's nested in, outermost first
    fn every_root(&self) -> Vec<&Root> {
        let mut solvers = vec![self];
        while let Some(parent) = solvers.last().and_then(|solver| solver.open_parent()) {
            solvers.push(parent);
        }
        solvers
            .iter()
            .rev()
            .flat_map(|solver| &solver.roots)
            .collect()
    }

    /// The provenance of the first root that judges `obligation`, of this
    /// solver or one it's nested in, if one does
    pub(super) fn root_provenance(&self, obligation: ObligationId) -> Provenance {
        self.every_root()
            .into_iter()
            .find(|root| root.obligation == obligation)
            .map(|root| root.provenance.clone())
            .unwrap_or(Provenance::NONE)
    }

    /// The origins of an obligation's sides, as carried along the path a
    /// diagnostic would read to it (see [`Self::path_to`]). `found` holds
    /// those already found, and `None` for one being found, which a cycle
    /// back to it finds nothing of.
    fn origins(
        &self,
        obligation: ObligationId,
        found: &mut FxHashMap<ObligationId, Option<Provenance>>,
    ) -> Provenance {
        if let Some(origins) = found.get(&obligation) {
            return origins.clone().unwrap_or(Provenance::NONE);
        }
        found.insert(obligation, None);
        let origins = match self.path_to(obligation) {
            Some((provenance, edges)) => self
                .carry(provenance, &edges, found)
                .pop()
                .expect("a path has its root"),
            None => Provenance::NONE,
        };
        found.insert(obligation, Some(origins.clone()));
        origins
    }

    /// The origins of each obligation on a path from a root with
    /// `provenance`, by the edges it takes. Each child keeps its parent's, except where a step says
    /// otherwise:
    ///
    /// - A call's arguments are the call's, and an item or key of them is
    ///   the argument. What it's passed to has no origin of its own. The
    ///   items a rest takes are the arguments they come from.
    /// - A bound propagation `L <: U` takes the side its partner imposed from
    ///   its partner, and the other from its parent.
    /// - An assignment's child takes its actual side from its parent, a
    ///   source of the variable's bounds: what the variable was drawn from,
    ///   or where it stands, through the assignment's hub. It takes its
    ///   expected side from its own path.
    ///
    /// - A step into a contravariant position swaps them, as it does the
    ///   sides. Which one is found is a reader's to track.
    fn carry(
        &self,
        provenance: Provenance,
        edges: &[Dependency],
        found: &mut FxHashMap<ObligationId, Option<Provenance>>,
    ) -> Vec<Provenance> {
        let mut origins = vec![provenance];
        for dependency in edges {
            let carried = origins.last().expect("a path has its root").clone();
            origins.push(self.carry_edge(carried, dependency, found));
        }
        origins
    }

    /// The origins of the obligation `dependency` reaches from one with
    /// `carried` (see [`Self::carry`])
    fn carry_edge(
        &self,
        carried: Provenance,
        dependency: &Dependency,
        found: &mut FxHashMap<ObligationId, Option<Provenance>>,
    ) -> Provenance {
        match (dependency, &carried.actual) {
            (
                Dependency {
                    step: Step::Arguments,
                    ..
                },
                Some(Origin {
                    kind: OriginKind::Call { arguments, .. },
                    site,
                }),
            ) => Provenance {
                actual: Some(Origin {
                    kind: OriginKind::Arguments(arguments.clone()),
                    site: *site,
                }),
                expected: carried.expected,
            },
            (
                Dependency {
                    step: Step::Item(index) | Step::Key(index),
                    ..
                },
                Some(Origin {
                    kind: OriginKind::Arguments(arguments),
                    ..
                }),
            ) => Provenance {
                actual: arguments
                    .get(*index)
                    .map(|&span| Origin::local(OriginKind::Expression, span)),
                expected: None,
            },
            // A rest's items are the arguments it takes
            (
                Dependency {
                    step: Step::Rest(items) | Step::Repeat(items),
                    ..
                },
                Some(Origin {
                    kind: OriginKind::Arguments(arguments),
                    site,
                }),
            ) => Provenance {
                actual: Some(Origin {
                    kind: OriginKind::Arguments(
                        items
                            .iter()
                            .filter_map(|&index| arguments.get(index).copied())
                            .collect(),
                    ),
                    site: *site,
                }),
                expected: carried.expected,
            },
            (
                Dependency {
                    step: Step::BoundPropagation,
                    partner: Some(partner),
                    ..
                },
                _,
            ) => {
                let other = self.origins(partner.obligation, found);
                match partner.upper {
                    true => Provenance {
                        actual: carried.actual,
                        expected: other.expected,
                    },
                    false => Provenance {
                        actual: other.actual,
                        expected: carried.expected,
                    },
                }
            }
            // An assignment's hub passes its source's on
            (
                Dependency {
                    step: Step::Assignment,
                    ..
                },
                _,
            ) if matches!(self.relation(dependency.obligation), Relation::Assigned(_)) => carried,
            (
                Dependency {
                    step: Step::Assignment,
                    ..
                },
                _,
            ) => Provenance {
                actual: carried.actual,
                expected: self.origins(dependency.obligation, found).expected,
            },
            // The child's sides are its parent's, swapped
            (dependency, _) if dependency.step.reverses() => Provenance {
                actual: carried.expected,
                expected: carried.actual,
            },
            _ => carried,
        }
    }
}

/// A hole at depth 0 in `group`, filled by `term`
fn hole(db: &Database, group: &mut Vec<Term>, term: Term, kind: Kind) -> TypeId {
    group.push(term);
    db.intern(Type::Bound {
        reference: BoundRef::new(0, group.len() - 1),
        kind,
    })
}

mod alternatives;
mod call;
mod callable;
mod conform;
mod fields;
mod item;
mod lattice;
mod member;
mod narrow;
mod nest;
mod overlap;
mod projection;
mod reduce;
mod schema;
mod unpack;

use alternatives::Alternatives;
pub(crate) use callable::{Constructor, Signature, bound_method};
pub(crate) use conform::{Inheritance, Masked, Requirement, RequirementKind};
pub(crate) use lattice::Widening;
pub(crate) use member::{ClassObject, FoundKind, Lookup, Signatures};
pub(crate) use narrow::Target as NarrowTarget;
pub(crate) use nest::{Gas, Verdicts};
use nest::{Nesting, Parent, Revisit};
pub(crate) use overlap::{Hint, Unadmitted, Vacancy};
use projection::{Approximation, Evaluation};
pub(crate) use schema::ItemPlace;
use schema::UpperSchema;
pub(crate) use unpack::{Bound, PatternShape, Presence, Reason, Unpacked};

#[cfg(test)]
mod tests;
