//! Canonical structures and allocated source declarations.
//!
//! IDs belong to one database; they must not be mixed between databases. A fork
//! of a shared database (see [`Database::fork`]) reads its base's IDs as its
//! own, but the IDs it issues are its alone. [`Database::copier`] copies types
//! between databases. Equality
//! is structural, not a subtype judgment. In particular, equal open types can
//! mean different things in different environments. Declaration references retain
//! source identity and are leaves of structural traversal.
//!
//! Each nonempty quantifier introduces one group. Its entire group is in scope
//! in its bounds, defaults, and body. A mapping's pattern is in a group of its
//! own, of an item of each pack. A bound reference counts groups outward, then
//! selects a slot in declaration order. Declarations' binder metadata is
//! parallel to the outer structural group, never a second quantifier.
//!
//! A source declaration is closed: its outer group is one flat group of the outer
//! binders it captures (lifted), then its written binders, then its implicit ambient
//! binders. Where each slot came from is metadata only.
//!
//! A rigid stands for a binder of a declaration while it is checked. Rigids are
//! closed and interned like any type, but never appear in a declaration.
//!
//! Solver variables, skolems, and flow state do not belong here. `Unknown` is the
//! dynamic type an omitted `def` annotation stands for, and what an erroneous site
//! is interned as; it is not a marker of either. It has a schema-kinded twin.
//! Consumers interpret free references through their own environments.
//! Invalid construction, lifecycle misuse, and representation overflow panic.
//! Source complexity limits must be enforced before constructing these structures.
//! Exposure returns definitions in their defining environment: a consumer must
//! preserve that environment when instantiating or substituting an open type.

use std::{
    cell::{Cell, RefCell},
    num::NonZeroU32,
    ops::{ControlFlow, Range},
    sync::Arc,
};

use dolang_util::sort::SortDyn;
use dolang_util::{alias, frozen::Frozen, intern, mono::MonoVec};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::diag::Span;

macro_rules! id {
    ($name:ident) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub(crate) struct $name(NonZeroU32);

        impl $name {
            pub(crate) fn from_index(index: usize) -> Self {
                Self(
                    NonZeroU32::new(
                        u32::try_from(index.checked_add(1).expect("database too large"))
                            .expect("database too large"),
                    )
                    .unwrap(),
                )
            }

            pub(crate) fn index(self) -> usize {
                self.0.get() as usize - 1
            }
        }
    };
}

id!(DeclId);
pub(crate) use crate::UnitId;

pub(crate) struct TypeTag;
pub(crate) type TypeId = intern::Id<TypeTag>;

pub(crate) struct SymbolTag;
pub(crate) type SymbolId = intern::Id<SymbolTag>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Kind {
    Type,
    Schema,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct BoundRef {
    pub(crate) depth: u16,
    pub(crate) slot: u16,
}

impl BoundRef {
    pub(crate) fn new(depth: usize, slot: usize) -> Self {
        Self {
            depth: depth.try_into().expect("binder depth overflow"),
            slot: slot.try_into().expect("binder slot overflow"),
        }
    }
}

/// Exact values, not interpreter builtin types. `Int`, `Sym`, etc. are declarations.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Literal {
    Nil,
    Bool(bool),
    Int(i128),
    Str(Box<str>),
    Sym(SymbolId),
}

impl Literal {
    /// The class of the literal's value
    pub(crate) fn intrinsic(&self) -> Intrinsic {
        match self {
            Self::Nil => Intrinsic::Nil,
            Self::Bool(_) => Intrinsic::Bool,
            Self::Int(_) => Intrinsic::Int,
            Self::Str(_) => Intrinsic::Str,
            Self::Sym(_) => Intrinsic::Sym,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Variance {
    Invariant,
    Covariant,
    Contravariant,
}

impl Variance {
    /// The variance of a position `inner` to one that is itself `self`
    pub(crate) fn compose(self, inner: Variance) -> Variance {
        match (self, inner) {
            (Variance::Invariant, _) | (_, Variance::Invariant) => Variance::Invariant,
            (Variance::Covariant, inner) => inner,
            (Variance::Contravariant, Variance::Covariant) => Variance::Contravariant,
            (Variance::Contravariant, Variance::Contravariant) => Variance::Covariant,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Rest {
    All,
    Positional,
    Keyed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Binding {
    Positional,
    Keyword(SymbolId),
    Rest(Rest),
    /// An implicit ambient binder, which no type application fills
    Implicit,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Binder {
    pub(crate) kind: Kind,
    pub(crate) binding: Binding,
    /// Elaborated upper bound, with the same kind as this binder.
    pub(crate) bound: Option<TypeId>,
    pub(crate) default: Option<TypeId>,
    pub(crate) variance: Variance,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Argument {
    Positional(TypeId),
    Keyword(SymbolId, TypeId),
    Expand(TypeId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Multiplicity {
    Required,
    Optional,
    Repeated,
}

impl Multiplicity {
    /// An item of multiplicity `inner` within one of multiplicity `self`
    pub(crate) fn compose(self, inner: Multiplicity) -> Multiplicity {
        match (self, inner) {
            (Multiplicity::Required, inner) => inner,
            (Multiplicity::Optional, Multiplicity::Repeated) | (Multiplicity::Repeated, _) => {
                Multiplicity::Repeated
            }
            (Multiplicity::Optional, _) => Multiplicity::Optional,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Element {
    Positional(TypeId),
    /// An exact key is a singleton literal type; a key domain is an ordinary type.
    Keyed {
        key: TypeId,
        value: TypeId,
    },
    Include(TypeId),
    /// A mapped inclusion, as `...Box[P]` or `...(K): V` is, always required
    Map(Mapping),
}

/// An item pattern for each item of some packs. The pattern is interpreted in
/// a group of one type for each pack: slot `i` is pack `i`'s item. Several packs
/// correspond item by item. Each item has its packs' multiplicity, and, unless
/// the pattern has a key, their key. A keyed pattern's items are keyed by its key
/// over the packs' items. Interning reduces it to items once its packs are known,
/// and the identity over one pack to the pack's inclusion (see
/// [`Database::normalize`]).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Mapping {
    pub(crate) packs: alias::Box<[TypeId]>,
    pub(crate) key: Option<TypeId>,
    pub(crate) value: TypeId,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct SchemaItem {
    pub(crate) multiplicity: Multiplicity,
    pub(crate) element: Element,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Function {
    pub(crate) params: TypeId,
    pub(crate) result: TypeId,
    /// Absence means no explicit ambient-channel declaration, not an inference hole.
    pub(crate) input: Option<TypeId>,
    pub(crate) output: Option<TypeId>,
}

impl Function {
    /// Parameters and ambient channels (`<in`, `>out`) are all modeled as
    /// contravariant inputs of a function type.
    pub(crate) const PARAMS_VARIANCE: Variance = Variance::Contravariant;
    pub(crate) const RESULT_VARIANCE: Variance = Variance::Covariant;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum UnionMember {
    Type(TypeId),
    /// A schema's positional items' types, as `Union[...S]` expands it
    Expand(TypeId),
    /// A schema's keys, as `Keys[S]`
    Keys(TypeId),
    /// The keys indexing a schema's value accepts, as `IndexKeys[S]`
    IndexKeys(TypeId),
    /// A schema's items' values, positional or keyed, as `Values[S]`
    Values(TypeId),
    /// A `Tuple[key, value]` for each of a schema's items, as `Entries[S]`
    Entries(TypeId),
    /// The join of the values of a schema's items a key selects, as
    /// `IndexItem[S, K]`
    IndexItem(TypeId, TypeId),
    /// The meet of the values of a schema's items a key selects, as
    /// `AssignItem[S, K]`
    AssignItem(TypeId, TypeId),
    /// The meet of the values of a schema's items a key selects, each of which
    /// must admit repetition, as `InsertItem[S, K]`
    InsertItem(TypeId, TypeId),
    /// The meet of the values a schema's appended position may have, as
    /// `PushItem[S]`
    PushItem(TypeId),
}

impl UnionMember {
    /// The member's type, or the schema it projects
    pub(crate) fn id(self) -> TypeId {
        let (Self::Type(id)
        | Self::Expand(id)
        | Self::Keys(id)
        | Self::IndexKeys(id)
        | Self::Values(id)
        | Self::Entries(id)
        | Self::IndexItem(id, _)
        | Self::AssignItem(id, _)
        | Self::InsertItem(id, _)
        | Self::PushItem(id)) = self;
        id
    }

    /// The key an item projection selects by
    pub(crate) fn key(self) -> Option<TypeId> {
        match self {
            Self::IndexItem(_, key) | Self::AssignItem(_, key) | Self::InsertItem(_, key) => {
                Some(key)
            }
            _ => None,
        }
    }

    /// Whether evaluating it takes the solver: an item projection selecting by
    /// a key, or `PushItem`, which meets values
    pub(crate) fn solved(self) -> bool {
        self.key().is_some() || matches!(self, Self::PushItem(_))
    }

    /// The schema it projects, if it's a projection
    pub(crate) fn projected(self) -> Option<TypeId> {
        match self {
            Self::Type(_) => None,
            _ => Some(self.id()),
        }
    }

    /// The projecting intrinsic it applies, if it's a projection
    pub(crate) fn intrinsic(self) -> Option<Intrinsic> {
        Some(match self {
            Self::Type(_) => return None,
            Self::Expand(_) => Intrinsic::Union,
            Self::Keys(_) => Intrinsic::Keys,
            Self::IndexKeys(_) => Intrinsic::IndexKeys,
            Self::Values(_) => Intrinsic::Values,
            Self::Entries(_) => Intrinsic::Entries,
            Self::IndexItem(..) => Intrinsic::IndexItem,
            Self::AssignItem(..) => Intrinsic::AssignItem,
            Self::InsertItem(..) => Intrinsic::InsertItem,
            Self::PushItem(_) => Intrinsic::PushItem,
        })
    }

    /// The same kind of member of another type or schema
    pub(crate) fn with(self, id: TypeId) -> Self {
        match self {
            Self::Type(_) => Self::Type(id),
            Self::Expand(_) => Self::Expand(id),
            Self::Keys(_) => Self::Keys(id),
            Self::IndexKeys(_) => Self::IndexKeys(id),
            Self::Values(_) => Self::Values(id),
            Self::Entries(_) => Self::Entries(id),
            Self::IndexItem(_, key) => Self::IndexItem(id, key),
            Self::AssignItem(_, key) => Self::AssignItem(id, key),
            Self::InsertItem(_, key) => Self::InsertItem(id, key),
            Self::PushItem(_) => Self::PushItem(id),
        }
    }

    /// The same member with its key replaced, if it's an item projection
    pub(crate) fn with_key(self, key: TypeId) -> Self {
        match self {
            Self::IndexItem(schema, _) => Self::IndexItem(schema, key),
            Self::AssignItem(schema, _) => Self::AssignItem(schema, key),
            Self::InsertItem(schema, _) => Self::InsertItem(schema, key),
            _ => self,
        }
    }
}

/// What a [`Type::Restricted`] schema requires of its items
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Restriction {
    /// `Deletable[S, K]`: each item the key selects is keyed and admits zero
    Deletable(TypeId),
    /// `Clearable[S]`: each item admits zero
    Clearable,
}

impl Restriction {
    /// The key it selects items by
    pub(crate) fn key(self) -> Option<TypeId> {
        match self {
            Self::Deletable(key) => Some(key),
            Self::Clearable => None,
        }
    }

    /// The same restriction with its key replaced, if it has one
    fn with_key(self, key: TypeId) -> Self {
        match self {
            Self::Deletable(_) => Self::Deletable(key),
            Self::Clearable => self,
        }
    }
}

/// Which of a type's public instance members a [`Type::Fields`] schema lists
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum FieldAccess {
    /// `Fields[T]`: the members it can read
    Read,
    /// `MutFields[T]`: the members it can set
    Write,
}

/// What a projection member of a union stands for (see [`Database::project`])
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Projected {
    /// The members it reduces to
    Reduced(Vec<UnionMember>),
    /// Its schema isn't known well enough yet
    Pending,
    /// Its schema's keyed view has a key that may be a position's index
    Conflict,
}

/// A schema's keyed view (see [`Database::promoted`])
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Promotion {
    Promoted(Promoted),
    /// The schema isn't known well enough yet
    Pending,
    /// A key may be a position's index
    Conflict,
}

/// A schema's items as a collection indexes them, each position keyed by its
/// index
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Promoted {
    /// The value of each position whose index is fixed, in order
    pub(crate) fixed: Vec<TypeId>,
    /// The values of the positions after them, whose indexes vary
    pub(crate) varying: Vec<TypeId>,
    /// The multiplicity of each varying position, through inclusions
    pub(crate) varying_multiplicity: Vec<Multiplicity>,
    /// Each keyed item's multiplicity, through inclusions, key and value
    pub(crate) keyed: Vec<(Multiplicity, TypeId, TypeId)>,
    /// The included schemas not yet known
    pub(crate) opaque: Vec<TypeId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Type {
    Top,
    /// The dynamic type or schema, consistent with every type or schema of its kind
    Unknown(Kind),
    /// A written type the database can't represent yet. Judgments involving it
    /// are unsupported rather than consistent, so it never passes for `Unknown`.
    /// Each is unique (see [`Database::unsupported`]), since what it stands for
    /// can't be compared.
    #[expect(dead_code, reason = "no written type needs a stand-in now")]
    Unsupported {
        kind: Kind,
        occurrence: u32,
    },
    /// A literal type written in a type, or derived from one, which is exact
    Literal(Literal),
    /// A literal type a literal term gave, which decays to its class where a
    /// variable or collection holds it (see [`Database::decay`]). It relates as its
    /// regular twin does.
    Fresh(Literal),
    Decl(DeclId),
    /// A class's canonical metatype: the exact type of its object, which reaches
    /// `Type[C]`. It's applied to the class's arguments as the class is, and is
    /// invariant in them. A class's name has it; it's written `Meta[C]`.
    Meta(DeclId),
    /// What `impl` gives for a class's object: the class's instance methods,
    /// unbound. Applied to the class's arguments as the class is, and invariant
    /// in them. It's written `Impl[C]`, and otherwise reaches `Value`.
    Impl(DeclId),
    /// An erased argument, `*`: a type that says nothing of what it stands for,
    /// as a generic class's object has for each of its class's binders, and a
    /// class-level field read through a class object has for each binder its
    /// type uses. Never written. Only `*` and the dynamic type are known to be
    /// below it, and it's below little else yet (#993).
    Star(Kind),
    Bound {
        reference: BoundRef,
        kind: Kind,
    },
    /// Binder `slot` of a declaration's group, held abstract while that declaration
    /// is checked. Closed, unlike a reference; never part of a declaration.
    Rigid {
        decl: DeclId,
        slot: u16,
        kind: Kind,
    },
    /// The result kind is supplied by elaboration; argument matching is deferred.
    Apply {
        base: TypeId,
        args: alias::Box<[Argument]>,
        kind: Kind,
    },
    Union(alias::Box<[UnionMember]>),
    Function(Function),
    Schema(alias::Box<[SchemaItem]>),
    Quantified {
        binders: alias::Box<[Binder]>,
        body: TypeId,
    },
    /// A schema, restricted to where removing what the restriction names leaves
    /// a value of it: `Deletable[S, K]` or `Clearable[S]`. The solver evaluates it
    /// to the schema where the restriction holds, and to a contradiction where it
    /// doesn't.
    Restricted {
        schema: TypeId,
        restriction: Restriction,
    },
    /// The keyed schema of a type's public instance members: `Fields[T]`, the
    /// members it can read, or `MutFields[T]`, those it can set. Members aren't
    /// known while the database is populated, so the solver reduces it once the
    /// target is known.
    Fields {
        target: TypeId,
        access: FieldAccess,
    },
    /// `Repeat[T, N]`: a schema of `N` required positions of `T`. Interning
    /// reduces it once its count is exact (see [`Database::reduce_repeat`]), so
    /// it stands only while the count is a variable, rigid, or several counts.
    Repeat {
        item: TypeId,
        count: TypeId,
    },
    /// An overloaded function's value: its `@def` signatures, one of which a call
    /// or a function type it's passed as chooses. Anywhere else it's a `Func`.
    /// Its implementation's signature isn't its type. Never written; a solver
    /// exposes an overloaded def as it, and flow builds it from a method's
    /// signatures. `function` is the declaration they're the signatures of, if
    /// known: its overloads are these, in order, which diagnostics name binders
    /// by.
    Overloaded {
        overloads: alias::Box<[TypeId]>,
        function: Option<DeclId>,
    },
}

impl Type {
    /// Visit immediate children without rebuilding the node. `groups` counts
    /// quantifier boundaries crossed, including those around bounds/defaults.
    pub(crate) fn visit_children(&self, mut visit: impl FnMut(TypeId, u32)) {
        self.each_child(&mut visit);
    }

    /// [`Type::visit_children`], not monomorphized for each visitor
    fn each_child(&self, visit: &mut dyn FnMut(TypeId, u32)) {
        match self {
            Self::Top
            | Self::Unknown(_)
            | Self::Unsupported { .. }
            | Self::Literal(_)
            | Self::Fresh(_)
            | Self::Decl(_)
            | Self::Meta(_)
            | Self::Impl(_)
            | Self::Star(_)
            | Self::Bound { .. }
            | Self::Rigid { .. } => {}
            Self::Apply { base, args, .. } => {
                visit(*base, 0);
                for arg in args.iter() {
                    let (Argument::Positional(ty)
                    | Argument::Keyword(_, ty)
                    | Argument::Expand(ty)) = arg;
                    visit(*ty, 0);
                }
            }
            Self::Union(members) => {
                for member in members.iter() {
                    visit(member.id(), 0);
                    if let Some(key) = member.key() {
                        visit(key, 0);
                    }
                }
            }
            Self::Function(func) => {
                visit(func.params, 0);
                visit(func.result, 0);
                for ty in func.input.iter().chain(func.output.iter()) {
                    visit(*ty, 0);
                }
            }
            Self::Schema(items) => {
                for item in items.iter() {
                    match &item.element {
                        Element::Positional(ty) | Element::Include(ty) => visit(*ty, 0),
                        Element::Keyed { key, value } => {
                            visit(*key, 0);
                            visit(*value, 0);
                        }
                        Element::Map(mapping) => {
                            for pack in mapping.packs.iter() {
                                visit(*pack, 0);
                            }
                            for ty in mapping.key.iter().chain([&mapping.value]) {
                                visit(*ty, 1);
                            }
                        }
                    }
                }
            }
            Self::Quantified { binders, body } => {
                let groups = u32::from(!binders.is_empty());
                for binder in binders.iter() {
                    for ty in binder.bound.iter().chain(binder.default.iter()) {
                        visit(*ty, groups);
                    }
                }
                visit(*body, groups);
            }
            Self::Restricted {
                schema,
                restriction,
            } => {
                visit(*schema, 0);
                if let Some(key) = restriction.key() {
                    visit(key, 0);
                }
            }
            Self::Fields { target, .. } => visit(*target, 0),
            Self::Repeat { item, count } => {
                visit(*item, 0);
                visit(*count, 0);
            }
            Self::Overloaded { overloads, .. } => {
                for ty in overloads.iter() {
                    visit(*ty, 0);
                }
            }
        }
    }

    /// The schema and key of each projection or restriction that selects items
    /// of a schema by a key: an item projection member of a union, or a
    /// `Deletable` schema
    pub(crate) fn keyed_projections(&self) -> Vec<(TypeId, TypeId)> {
        match self {
            Self::Union(members) => members
                .iter()
                .filter_map(|member| Some((member.projected()?, member.key()?)))
                .collect(),
            Self::Restricted {
                schema,
                restriction,
            } => restriction
                .key()
                .map(|key| (*schema, key))
                .into_iter()
                .collect(),
            _ => Vec::new(),
        }
    }

    /// Compare all structure except child IDs. Matching shapes have corresponding
    /// children in `visit_children` order with the same binder-depth increments.
    pub(crate) fn same_shape(&self, other: &Self) -> bool {
        use std::mem::discriminant;
        match (self, other) {
            (
                Self::Apply {
                    args: a, kind: ak, ..
                },
                Self::Apply {
                    args: b, kind: bk, ..
                },
            ) => {
                ak == bk
                    && a.len() == b.len()
                    && a.iter().zip(b.iter()).all(|(a, b)| match (a, b) {
                        (Argument::Keyword(a, _), Argument::Keyword(b, _)) => a == b,
                        _ => discriminant(a) == discriminant(b),
                    })
            }
            (Self::Union(a), Self::Union(b)) => {
                a.len() == b.len()
                    && a.iter()
                        .zip(b.iter())
                        .all(|(a, b)| discriminant(a) == discriminant(b))
            }
            (Self::Function(a), Self::Function(b)) => {
                a.input.is_some() == b.input.is_some() && a.output.is_some() == b.output.is_some()
            }
            (Self::Schema(a), Self::Schema(b)) => {
                a.len() == b.len()
                    && a.iter().zip(b.iter()).all(|(a, b)| {
                        a.multiplicity == b.multiplicity
                            && match (&a.element, &b.element) {
                                (Element::Map(a), Element::Map(b)) => {
                                    a.packs.len() == b.packs.len()
                                        && a.key.is_some() == b.key.is_some()
                                }
                                (a, b) => discriminant(a) == discriminant(b),
                            }
                    })
            }
            (Self::Quantified { binders: a, .. }, Self::Quantified { binders: b, .. }) => {
                a.len() == b.len()
                    && a.iter().zip(b.iter()).all(|(a, b)| {
                        a.kind == b.kind
                            && a.binding == b.binding
                            && a.variance == b.variance
                            && a.bound.is_some() == b.bound.is_some()
                            && a.default.is_some() == b.default.is_some()
                    })
            }
            (Self::Restricted { restriction: a, .. }, Self::Restricted { restriction: b, .. }) => {
                discriminant(a) == discriminant(b)
            }
            (Self::Fields { access: a, .. }, Self::Fields { access: b, .. }) => a == b,
            (Self::Repeat { .. }, Self::Repeat { .. }) => true,
            (
                Self::Overloaded {
                    overloads: a,
                    function: af,
                },
                Self::Overloaded {
                    overloads: b,
                    function: bf,
                },
            ) => a.len() == b.len() && af == bf,
            _ => self == other,
        }
    }

    /// Rebuild a node by mapping its immediate structural children. `groups` is the number of quantifier
    /// boundaries crossed before visiting that child, including bounds/defaults.
    pub(crate) fn map_children<E>(
        &self,
        mut f: impl FnMut(TypeId, u32) -> Result<TypeId, E>,
    ) -> Result<Self, E> {
        let mut error = None;
        let mapped = self.map_each_child(&mut |child, groups| {
            f(child, groups).map_err(|e| error = Some(e)).ok()
        });
        match error {
            Some(error) => Err(error),
            None => Ok(mapped.expect("a child failed to map without an error")),
        }
    }

    /// [`Type::map_children`], not monomorphized for each mapping; `None` stops
    /// at the first child that fails
    fn map_each_child(&self, f: &mut dyn FnMut(TypeId, u32) -> Option<TypeId>) -> Option<Self> {
        let mut mapped = self.clone();
        match &mut mapped {
            Self::Top
            | Self::Unknown(_)
            | Self::Unsupported { .. }
            | Self::Literal(_)
            | Self::Fresh(_)
            | Self::Decl(_)
            | Self::Meta(_)
            | Self::Impl(_)
            | Self::Star(_)
            | Self::Bound { .. }
            | Self::Rigid { .. } => {}
            Self::Apply { base, args, .. } => {
                *base = f(*base, 0)?;
                for arg in args.iter_mut() {
                    let (Argument::Positional(ty)
                    | Argument::Keyword(_, ty)
                    | Argument::Expand(ty)) = arg;
                    *ty = f(*ty, 0)?;
                }
            }
            Self::Union(members) => {
                for member in members.iter_mut() {
                    *member = member.with(f(member.id(), 0)?);
                    if let Some(key) = member.key() {
                        *member = member.with_key(f(key, 0)?);
                    }
                }
            }
            Self::Function(func) => {
                func.params = f(func.params, 0)?;
                func.result = f(func.result, 0)?;
                for ty in func.input.iter_mut().chain(func.output.iter_mut()) {
                    *ty = f(*ty, 0)?;
                }
            }
            Self::Schema(items) => {
                for item in items.iter_mut() {
                    match &mut item.element {
                        Element::Positional(ty) | Element::Include(ty) => *ty = f(*ty, 0)?,
                        Element::Keyed { key, value } => {
                            *key = f(*key, 0)?;
                            *value = f(*value, 0)?;
                        }
                        Element::Map(mapping) => {
                            for pack in mapping.packs.iter_mut() {
                                *pack = f(*pack, 0)?;
                            }
                            if let Some(key) = &mut mapping.key {
                                *key = f(*key, 1)?;
                            }
                            mapping.value = f(mapping.value, 1)?;
                        }
                    }
                }
            }
            Self::Quantified { binders, body } => {
                let groups = u32::from(!binders.is_empty());
                for binder in binders.iter_mut() {
                    if let Some(ty) = &mut binder.bound {
                        *ty = f(*ty, groups)?;
                    }
                    if let Some(ty) = &mut binder.default {
                        *ty = f(*ty, groups)?;
                    }
                }
                *body = f(*body, groups)?;
            }
            Self::Restricted {
                schema,
                restriction,
            } => {
                *schema = f(*schema, 0)?;
                if let Some(key) = restriction.key() {
                    *restriction = restriction.with_key(f(key, 0)?);
                }
            }
            Self::Fields { target, .. } => *target = f(*target, 0)?,
            Self::Repeat { item, count } => {
                *item = f(*item, 0)?;
                *count = f(*count, 0)?;
            }
            Self::Overloaded { overloads, .. } => {
                for ty in overloads.iter_mut() {
                    *ty = f(*ty, 0)?;
                }
            }
        }
        Some(mapped)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct UnitSpan {
    pub(crate) unit: UnitId,
    pub(crate) span: Span,
}

/// Where a slot of a declaration's outer group came from
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BinderOrigin {
    /// A binder of an enclosing declaration, which diagnostics hide
    Lifted,
    Written,
    /// A signature's omitted ambient channel, which diagnostics hide
    Implicit,
}

#[derive(Clone, Debug)]
pub(crate) struct BinderSource {
    pub(crate) name: SymbolId,
    #[expect(
        dead_code,
        reason = "diagnostics don't cite a binder's declaration yet"
    )]
    pub(crate) span: UnitSpan,
    /// Where its bound is written, in the declaration that owns it
    pub(crate) bound: Option<UnitSpan>,
    pub(crate) default: Option<UnitSpan>,
    pub(crate) origin: BinderOrigin,
}

/// Which namespace a class member belongs to
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Scope {
    Instance,
    /// The type object's, inherited by subclasses
    Class,
    /// The type object's, not inherited
    Static,
}

/// A member's name. A special method such as `(init)` is named without its
/// parentheses, apart from an ordinary member of the same name. A private member
/// is named apart from public ones, as the runtime names it by a symbol of its
/// class's own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct MemberKey {
    pub(crate) name: SymbolId,
    pub(crate) special: bool,
    pub(crate) private: bool,
}

/// A class member. Methods are function declarations, lifted over all of the
/// class's binders.
#[derive(Clone, Debug)]
pub(crate) enum Member {
    /// Its type is interpreted in the scope of the class's outer binder group.
    Field {
        ty: TypeId,
        scope: Scope,
        public: bool,
    },
    Method {
        decl: DeclId,
        scope: Scope,
        public: bool,
    },
    /// A computed field, read and written through methods
    Property {
        getter: Option<DeclId>,
        setter: Option<DeclId>,
        scope: Scope,
        public: bool,
    },
    /// A method its decorators replace with a value of unknown type
    Decorated {
        decl: DeclId,
        scope: Scope,
        public: bool,
    },
}

impl Member {
    pub(crate) fn scope(&self) -> Scope {
        match *self {
            Self::Field { scope, .. }
            | Self::Method { scope, .. }
            | Self::Property { scope, .. }
            | Self::Decorated { scope, .. } => scope,
        }
    }

    pub(crate) fn public(&self) -> bool {
        match *self {
            Self::Field { public, .. }
            | Self::Method { public, .. }
            | Self::Property { public, .. }
            | Self::Decorated { public, .. } => public,
        }
    }

    /// The function declarations it holds
    pub(crate) fn decls(&self) -> impl Iterator<Item = DeclId> {
        let (first, second) = match *self {
            Self::Field { .. } => (None, None),
            Self::Method { decl, .. } | Self::Decorated { decl, .. } => (Some(decl), None),
            Self::Property { getter, setter, .. } => (getter, setter),
        };
        first.into_iter().chain(second)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DeclKind {
    Class,
    Protocol,
    OpaqueAlias,
    Alias,
    Function,
    Closure,
    /// The binders of a quantified function type, which only elaboration declares
    Quantifier,
    #[cfg_attr(not(test), expect(dead_code, reason = "declared by tests"))]
    Annotation,
}

impl DeclKind {
    pub(crate) fn nominal(self) -> bool {
        matches!(self, Self::Class | Self::Protocol | Self::OpaqueAlias)
    }
}

/// The modules besides a class's own that may inherit from it, unless it's final
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Heirs {
    All,
    /// Those named, if any: a sealed class has none
    Modules(Box<[Box<str>]>),
}

impl Default for Heirs {
    fn default() -> Self {
        Self::Modules(Box::default())
    }
}

#[derive(Clone, Debug)]
pub(crate) struct DeclSource {
    pub(crate) kind: DeclKind,
    pub(crate) result_kind: Kind,
    pub(crate) name: Option<SymbolId>,
    pub(crate) span: UnitSpan,
    /// Whether it is a class the runtime forbids instantiating, so that only its
    /// subclasses have instances of their own, or a method that raises when
    /// called, which a concrete subclass must override
    pub(crate) is_abstract: bool,
    /// Whether it is a class whose direct subclasses, all of its own module, are
    /// its cases (see [`Database::subclasses`])
    pub(crate) is_exhaustive: bool,
    /// Whether it is a class the runtime forbids subclassing, so that it has
    /// no subclasses besides those it is declared with
    pub(crate) is_final: bool,
    /// Whether it is a class that may be combined with unrelated classes, so
    /// that it takes the position of its nearest disjoint ancestor (see
    /// [`disjoint`])
    pub(crate) is_mixable: bool,
    /// Which modules may inherit from it, if it is a class
    pub(crate) heirs: Heirs,
    /// Whether its decorators replace its value: a method's besides a leading
    /// designated `getter` or `setter`, so that member lookup reads what they
    /// settle to, or a def's or class's ([`sig::replaced`]), so that its value
    /// is what they settle to
    ///
    /// [`sig::replaced`]: crate::typeck::elab::sig::replaced
    pub(crate) decorated: bool,
}

/// A nominal declaration's supertype
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Supertype {
    /// Interpreted in the scope of the declaration's outer binder group, when
    /// present.
    pub(crate) ty: TypeId,
    /// Whether the runtime inherits from it. A class's `@` supertypes, and all
    /// of a protocol's, are only claims the type checker holds it to.
    pub(crate) runtime: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct Declaration {
    pub(crate) source: DeclSource,
    pub(crate) ty: TypeId,
    pub(crate) binders: alias::Box<[BinderSource]>,
    pub(crate) supertypes: alias::Box<[Supertype]>,
    /// A class's or protocol's members, in source order
    pub(crate) members: alias::Box<[(MemberKey, Member)]>,
    /// A schema family's cases, in source order. A declaration with cases is a
    /// family: an opaque alias that a schema fits by fitting one of them.
    pub(crate) cases: alias::Box<[Case]>,
}

/// A case of a schema family. Both types are quantified over one group, the
/// family's binders and then the case's own, or are bare when it is empty. The
/// family's binders are the case's own copies of them: what a schema fits is the
/// case's result, which the family's arguments are related to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Case {
    /// The schema the case matches
    pub(crate) body: TypeId,
    /// The application of the family the case builds
    pub(crate) result: TypeId,
    /// The types of the body's items that tell the case from another of its
    /// family, as the body writes them, sorted: the other case's items there
    /// share no value with them. Empty until the family's cases are found
    /// disjoint (see [`Database::discriminate`]), and where they aren't.
    pub(crate) discriminants: alias::Box<[TypeId]>,
}

enum Declarations {
    Building(Vec<Option<Declaration>>),
    Frozen(alias::Box<[Declaration]>),
}

impl Declarations {
    fn get(&self, id: DeclId) -> Option<&Declaration> {
        match self {
            Self::Building(slots) => slots[id.index()].as_ref(),
            Self::Frozen(declarations) => Some(&declarations[id.index()]),
        }
    }

    fn building_mut(&mut self) -> &mut Vec<Option<Declaration>> {
        match self {
            Self::Building(slots) => slots,
            Self::Frozen(_) => panic!("declaration database is sealed"),
        }
    }
}

/// Transparent declaration chain, including the repeated declaration closing it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(not(test), expect(dead_code, reason = "used by tests"))]
pub(crate) struct ExposureCycle(pub(crate) Vec<DeclId>);

/// A reference that prevents removing its enclosing binder group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RemovedBinder(pub(crate) BoundRef);

/// A rigid of a declaration other than the one being abstracted over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Escape(pub(crate) TypeId);

#[derive(Debug, PartialEq, Eq)]
#[cfg_attr(not(test), expect(dead_code, reason = "used by tests"))]
pub(crate) struct Exposure {
    pub(crate) ty: TypeId,
    /// Transparent wrappers traversed, in source-to-underlying order.
    pub(crate) declarations: Vec<DeclId>,
}

/// Stub types recognized by elaboration and intrinsic subtype rules.
/// The largest constant count `Repeat` expands to its positions. A larger one
/// stays unreduced, which the solver takes as any count, `{*T}`, where that's
/// sound.
pub(crate) const REPEAT_LIMIT: usize = 64;

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Intrinsic {
    Union,
    /// `Keys[S]`, the union of a schema's keys
    Keys,
    /// `IndexKeys[S]`, the union of the keys indexing a schema's value accepts
    IndexKeys,
    /// `Values[S]`, the union of a schema's values
    Values,
    /// `Entries[S]`, the union of a schema's keyed items as key-value tuples
    Entries,
    /// `IndexItem[S, K]`, the join of the values of a schema's items a key selects
    IndexItem,
    /// `AssignItem[S, K]`, the meet of the values of a schema's items a key selects
    AssignItem,
    /// `InsertItem[S, K]`, as `AssignItem` where each item admits repetition
    InsertItem,
    /// `PushItem[S]`, the meet of the values of the positions after a schema's
    /// fixed ones, which an appended position may be
    PushItem,
    /// `Deletable[S, K]`, `S` where each item a key selects admits zero
    Deletable,
    /// `Clearable[S]`, `S` where each of its items admits zero
    Clearable,
    /// `Fields[T]`, the keyed schema of a type's readable public members
    Fields,
    /// `MutFields[T]`, the keyed schema of a type's settable public members
    MutFields,
    /// `Repeat[T, N]`, the schema of `N` required positions of `T`
    Repeat,
    /// The class of a tuple, which `Entries` builds
    Tuple,
    /// The class of function values, and of every function type (see
    /// [`Database::func_class`]). Bare in a type, it is the gradual function type.
    Func,
    Int,
    Bool,
    Sym,
    Nil,
    Str,
    /// `Type[C]`, the type of the class object whose instances are `C`
    Type,
    /// `Type[C]`'s exact form, `Meta[C]`: what a class's applied metatype is
    /// written as
    Meta,
    /// `Impl[C]`, what `impl` gives for `C`'s own object: an application of a
    /// class to `C` is written for `C`'s implementation, `Type::Impl`
    Impl,
    /// The class whose members every value has, which top's members are
    /// looked up on and every class's lookup falls back to
    Value,
    /// The class of a module's value, which an import read as a value is
    Module,
}

/// Static metadata describing an [`Intrinsic`] declaration in `std`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct IntrinsicInfo {
    pub(crate) name: &'static str,
    pub(crate) decl_kind: DeclKind,
    pub(crate) kind: Kind,
    /// Synthetic binder variances for designated opaque aliases; empty for classes.
    pub(crate) variances: &'static [Variance],
}

impl Intrinsic {
    pub(crate) const ALL: [Self; 26] = [
        Self::Union,
        Self::Keys,
        Self::IndexKeys,
        Self::Values,
        Self::Entries,
        Self::IndexItem,
        Self::AssignItem,
        Self::InsertItem,
        Self::PushItem,
        Self::Deletable,
        Self::Clearable,
        Self::Fields,
        Self::MutFields,
        Self::Repeat,
        Self::Tuple,
        Self::Func,
        Self::Int,
        Self::Bool,
        Self::Sym,
        Self::Nil,
        Self::Str,
        Self::Type,
        Self::Meta,
        Self::Impl,
        Self::Value,
        Self::Module,
    ];

    /// Metadata for this intrinsic: its `std` name, expected declaration kind,
    /// result kind, and (for opaque aliases) its synthetic binder variances.
    pub(crate) const fn info(self) -> IntrinsicInfo {
        use DeclKind::{Class, OpaqueAlias};
        use Kind::{Schema, Type};
        use Variance::{Contravariant as Contra, Covariant as Co, Invariant as Inv};
        const fn entry(
            name: &'static str,
            decl_kind: DeclKind,
            kind: Kind,
            variances: &'static [Variance],
        ) -> IntrinsicInfo {
            IntrinsicInfo {
                name,
                decl_kind,
                kind,
                variances,
            }
        }
        match self {
            Self::Union => entry("Union", OpaqueAlias, Type, &[Co]),
            Self::Keys => entry("Keys", OpaqueAlias, Type, &[Co]),
            Self::IndexKeys => entry("IndexKeys", OpaqueAlias, Type, &[Co]),
            Self::Values => entry("Values", OpaqueAlias, Type, &[Co]),
            Self::Entries => entry("Entries", OpaqueAlias, Type, &[Co]),
            Self::IndexItem => entry("IndexItem", OpaqueAlias, Type, &[Co, Co]),
            Self::AssignItem => entry("AssignItem", OpaqueAlias, Type, &[Inv, Contra]),
            Self::InsertItem => entry("InsertItem", OpaqueAlias, Type, &[Inv, Contra]),
            Self::PushItem => entry("PushItem", OpaqueAlias, Type, &[Inv]),
            Self::Deletable => entry("Deletable", OpaqueAlias, Schema, &[Inv, Contra]),
            Self::Clearable => entry("Clearable", OpaqueAlias, Schema, &[Inv]),
            Self::Fields => entry("Fields", OpaqueAlias, Schema, &[Co]),
            Self::MutFields => entry("MutFields", OpaqueAlias, Schema, &[Contra]),
            Self::Repeat => entry("Repeat", OpaqueAlias, Schema, &[Co, Inv]),
            Self::Tuple => entry("Tuple", Class, Type, &[]),
            Self::Func => entry("Func", Class, Type, &[]),
            Self::Int => entry("Int", Class, Type, &[]),
            Self::Bool => entry("Bool", Class, Type, &[]),
            Self::Sym => entry("Sym", Class, Type, &[]),
            Self::Nil => entry("Nil", Class, Type, &[]),
            Self::Str => entry("Str", Class, Type, &[]),
            Self::Type => entry("Type", Class, Type, &[]),
            Self::Meta => entry("Meta", OpaqueAlias, Type, &[Inv]),
            Self::Impl => entry("Impl", Class, Type, &[]),
            Self::Value => entry("Value", Class, Type, &[]),
            Self::Module => entry("Module", Class, Type, &[]),
        }
    }

    /// Look up an intrinsic by its `std` declaration name.
    pub(crate) fn by_name(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|intrinsic| intrinsic.info().name == name)
    }
}

/// Optional associations to elaborated stub types, populated before sealing.
#[derive(Default)]
struct Intrinsics([Option<TypeId>; Intrinsic::ALL.len()]);

impl Intrinsics {
    fn get(&self, intrinsic: Intrinsic) -> Option<TypeId> {
        self.0[intrinsic as usize]
    }

    fn slot_mut(&mut self, intrinsic: Intrinsic) -> &mut Option<TypeId> {
        &mut self.0[intrinsic as usize]
    }
}

/// What a database that isn't a fork holds besides its types and symbols
struct Local {
    declarations: Declarations,
    /// Each function's signatures, when it has more than one
    overloads: FxHashMap<DeclId, alias::Box<[DeclId]>>,
    /// Each soundly marked exhaustive class's direct subclasses
    subclasses: FxHashMap<DeclId, alias::Box<[DeclId]>>,
    intrinsics: Intrinsics,
    pending_kinds: RefCell<Vec<(TypeId, Kind)>>,
}

/// A sealed database, frozen to be the base of forks on any thread. A shared fork
/// is a layer over its base: its tables hold what its base lacks, numbered after
/// its base's.
pub(crate) struct Shared {
    parent: Option<Arc<Shared>>,
    types: Frozen<intern::Table<Type, TypeTag>>,
    /// Whether each of its types contains `Unknown`
    gradual: Frozen<MonoVec<bool>>,
    /// How many enclosing groups each of its types refers into
    open: Frozen<MonoVec<u32>>,
    symbols: Frozen<intern::Table<String, SymbolTag>>,
    /// Its types and symbols, its parent's included
    type_count: usize,
    symbol_count: usize,
    /// The root's alone, which its layers read
    declared: Option<Declared>,
    fixed: Fixed,
    unsupported: u32,
    /// What its layer settled decorated members to, else its parent's
    settled: Option<Arc<Settled>>,
}

/// What decorated members and exports settled to, by their declarations, each a
/// type of the layer that holds it and the layers over it
pub(crate) type Settled = FxHashMap<DeclId, SettledMember>;

/// What a decorated method's member, or exported def or class, settled to. A
/// member's type is interpreted where its class's binder group is, as a method's
/// signature split off its class's binders is ([`Database::split`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SettledMember {
    /// A callable, which the class installs as a method, or a decorated
    /// accessor's function
    Method(TypeId),
    /// Any other value, which the class can't install. It's diagnosed, and the
    /// member or accessor is unknown.
    Value(TypeId),
    /// An exported def's or class's value, whatever it is, at the top level
    Declared(TypeId),
}

impl SettledMember {
    /// The same form, of `f` of its type
    pub(crate) fn map(self, f: impl FnOnce(TypeId) -> TypeId) -> Self {
        match self {
            Self::Method(ty) => Self::Method(f(ty)),
            Self::Value(ty) => Self::Value(f(ty)),
            Self::Declared(ty) => Self::Declared(f(ty)),
        }
    }
}

/// What the root of a chain of shared databases holds besides its types and symbols
struct Declared {
    declarations: alias::Box<[Declaration]>,
    overloads: FxHashMap<DeclId, alias::Box<[DeclId]>>,
    /// Each soundly marked exhaustive class's direct subclasses
    subclasses: FxHashMap<DeclId, alias::Box<[DeclId]>>,
    intrinsics: Intrinsics,
}

impl Shared {
    /// The root's declarations, what's recorded of them, and intrinsics
    fn declared(&self) -> &Declared {
        match (&self.declared, &self.parent) {
            (Some(declared), _) => declared,
            (None, Some(parent)) => parent.declared(),
            (None, None) => unreachable!("a root holds declarations"),
        }
    }

    /// The root it's a layer over, or itself
    fn root(self: &Arc<Self>) -> &Arc<Self> {
        match &self.parent {
            Some(parent) => parent.root(),
            None => self,
        }
    }

    /// Where its own types start
    fn type_offset(&self) -> usize {
        self.type_count - self.types.len()
    }

    fn symbol_offset(&self) -> usize {
        self.symbol_count - self.symbols.len()
    }

    pub(in crate::typeck) fn ty(&self, id: TypeId) -> &Type {
        match &self.parent {
            Some(parent) if id.index() < parent.type_count => parent.ty(id),
            _ => &self.types[TypeId::new(id.index() - self.type_offset())],
        }
    }

    pub(in crate::typeck) fn declaration(&self, id: DeclId) -> &Declaration {
        &self.declared().declarations[id.index()]
    }

    pub(in crate::typeck) fn bottom(&self) -> TypeId {
        self.fixed.bottom
    }

    pub(in crate::typeck) fn unknown(&self) -> TypeId {
        self.fixed.unknown
    }

    fn contains_unknown(&self, id: TypeId) -> bool {
        match &self.parent {
            Some(parent) if id.index() < parent.type_count => parent.contains_unknown(id),
            _ => self.gradual[id.index() - self.type_offset()],
        }
    }

    fn open_groups(&self, id: TypeId) -> u32 {
        match &self.parent {
            Some(parent) if id.index() < parent.type_count => parent.open_groups(id),
            _ => self.open[id.index() - self.type_offset()],
        }
    }

    fn type_id(&self, ty: &Type) -> Option<TypeId> {
        self.parent
            .as_ref()
            .and_then(|parent| parent.type_id(ty))
            .or_else(|| {
                let id = self.types.get(ty)?;
                Some(TypeId::new(self.type_offset() + id.index()))
            })
    }

    pub(in crate::typeck) fn symbol(&self, id: SymbolId) -> &str {
        match &self.parent {
            Some(parent) if id.index() < parent.symbol_count => parent.symbol(id),
            _ => &self.symbols[SymbolId::new(id.index() - self.symbol_offset())],
        }
    }

    fn symbol_id(&self, text: &str) -> Option<SymbolId> {
        self.parent
            .as_ref()
            .and_then(|parent| parent.symbol_id(text))
            .or_else(|| {
                let id = self.symbols.get(text)?;
                Some(SymbolId::new(self.symbol_offset() + id.index()))
            })
    }

    fn settled(&self) -> Option<&Settled> {
        match (&self.settled, &self.parent) {
            (Some(settled), _) => Some(settled),
            (None, Some(parent)) => parent.settled(),
            (None, None) => None,
        }
    }

    fn is_fresh_symbol(&self, id: SymbolId) -> bool {
        match &self.parent {
            Some(parent) if id.index() < parent.symbol_count => parent.is_fresh_symbol(id),
            _ => self
                .symbols
                .is_fresh(SymbolId::new(id.index() - self.symbol_offset())),
        }
    }
}

/// What every database has from its creation, which its forks share
#[derive(Clone, Copy)]
struct Fixed {
    top: TypeId,
    bottom: TypeId,
    unknown: TypeId,
    unknown_schema: TypeId,
    unit_count: usize,
}

enum Phase {
    Local(Box<Local>),
    Fork(Arc<Shared>),
}

pub(crate) struct Database {
    phase: Phase,
    /// Every type, or in a fork, those its base lacks, numbered after the base's
    types: intern::Table<Type, TypeTag>,
    /// Whether each of its types contains `Unknown`, by its own index
    gradual: MonoVec<bool>,
    /// How many enclosing groups each of its types refers into, by its own index
    open: MonoVec<u32>,
    /// Every symbol, or in a fork, those its base lacks, as for types
    symbols: intern::Table<String, SymbolTag>,
    fixed: Fixed,
    /// How many unsupported stand-ins have been interned
    unsupported: Cell<u32>,
    /// In a fork, what it settled decorated members to, which its layer keeps
    settled: Option<Arc<Settled>>,
    /// What [`Self::split`] gave each type and count it was asked for, which
    /// member lookups ask for again and again
    splits: RefCell<FxHashMap<(TypeId, usize), TypeId>>,
}

const _: () = {
    const fn send<T: Send>() {}
    const fn shared<T: Send + Sync>() {}
    send::<Database>();
    shared::<Shared>();
};

impl Default for Database {
    fn default() -> Self {
        let types = intern::Table::new();
        let gradual = MonoVec::new();
        let open = MonoVec::new();
        let leaf = |ty: Type| {
            gradual.push(matches!(ty, Type::Unknown(_)));
            open.push(0);
            types.id_owned(ty)
        };
        Self {
            fixed: Fixed {
                top: leaf(Type::Top),
                bottom: leaf(Type::Union(alias::Box::default())),
                unknown: leaf(Type::Unknown(Kind::Type)),
                unknown_schema: leaf(Type::Unknown(Kind::Schema)),
                unit_count: 0,
            },
            phase: Phase::Local(Box::new(Local {
                declarations: Declarations::Building(Vec::new()),
                overloads: FxHashMap::default(),
                subclasses: FxHashMap::default(),
                intrinsics: Intrinsics::default(),
                pending_kinds: RefCell::new(Vec::new()),
            })),
            types,
            gradual,
            open,
            symbols: intern::Table::new(),
            unsupported: Cell::new(0),
            settled: None,
            splits: RefCell::default(),
        }
    }
}

impl Database {
    pub(crate) fn is_sealed(&self) -> bool {
        match &self.phase {
            Phase::Local(local) => matches!(local.declarations, Declarations::Frozen(_)),
            Phase::Fork(_) => true,
        }
    }

    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Freeze a sealed database to be shared by forks. A fork becomes a layer over
    /// its base, which its own forks read through.
    pub(crate) fn share(self) -> Arc<Shared> {
        let (parent, declared) = match self.phase {
            Phase::Local(local) => {
                let Local {
                    declarations,
                    overloads,
                    subclasses,
                    intrinsics,
                    pending_kinds,
                } = *local;
                let Declarations::Frozen(declarations) = declarations else {
                    panic!("only a sealed database can be shared");
                };
                assert!(
                    pending_kinds.into_inner().is_empty(),
                    "every kind is known once sealed"
                );
                let declared = Declared {
                    declarations,
                    overloads,
                    subclasses,
                    intrinsics,
                };
                (None, Some(declared))
            }
            Phase::Fork(base) => (Some(base), None),
        };
        let (types, symbols) = parent
            .as_ref()
            .map_or((0, 0), |parent| (parent.type_count, parent.symbol_count));
        Arc::new(Shared {
            type_count: types + self.types.len(),
            symbol_count: symbols + self.symbols.len(),
            parent,
            types: Frozen::new(self.types),
            gradual: Frozen::new(self.gradual),
            open: Frozen::new(self.open),
            symbols: Frozen::new(self.symbols),
            declared,
            fixed: self.fixed,
            unsupported: self.unsupported.get(),
            settled: self.settled,
        })
    }

    /// A database that reads `base`'s types, symbols and declarations, and interns
    /// what `base` lacks into its own tables. Its new IDs are its alone, and its
    /// declarations can't change.
    pub(crate) fn fork(base: &Arc<Shared>) -> Self {
        Self {
            phase: Phase::Fork(base.clone()),
            types: intern::Table::new(),
            gradual: MonoVec::new(),
            open: MonoVec::new(),
            symbols: intern::Table::new(),
            fixed: base.fixed,
            unsupported: Cell::new(base.unsupported),
            settled: None,
            splits: RefCell::default(),
        }
    }

    /// Settle decorated members in a fork once, for it and what forks its layer.
    /// Each type must be one it reads.
    pub(crate) fn settle(&mut self, settled: Arc<Settled>) {
        assert!(
            matches!(self.phase, Phase::Fork(_)),
            "only a fork settles members"
        );
        assert!(self.settled.is_none(), "members already settled");
        self.settled = Some(settled);
    }

    /// What a decorated method's member settled to, if anything did
    pub(crate) fn settled(&self, decl: DeclId) -> Option<SettledMember> {
        let settled = match &self.settled {
            Some(settled) => Some(&**settled),
            None => self.base().and_then(Shared::settled),
        };
        settled?.get(&decl).copied()
    }

    fn base(&self) -> Option<&Shared> {
        match &self.phase {
            Phase::Local(_) => None,
            Phase::Fork(base) => Some(base),
        }
    }

    fn local(&self) -> &Local {
        match &self.phase {
            Phase::Local(local) => local,
            Phase::Fork(_) => panic!("declaration database is shared"),
        }
    }

    fn local_mut(&mut self) -> &mut Local {
        match &mut self.phase {
            Phase::Local(local) => local,
            Phase::Fork(_) => panic!("declaration database is shared"),
        }
    }

    fn try_declaration(&self, id: DeclId) -> Option<&Declaration> {
        match &self.phase {
            Phase::Local(local) => local.declarations.get(id),
            Phase::Fork(base) => Some(&base.declared().declarations[id.index()]),
        }
    }

    fn intrinsics(&self) -> &Intrinsics {
        match &self.phase {
            Phase::Local(local) => &local.intrinsics,
            Phase::Fork(base) => &base.declared().intrinsics,
        }
    }

    pub(crate) fn top(&self) -> TypeId {
        self.fixed.top
    }

    /// The empty union, interned before any source declarations.
    pub(crate) fn bottom(&self) -> TypeId {
        self.fixed.bottom
    }

    /// The dynamic type, interned before any source declarations.
    pub(crate) fn unknown(&self) -> TypeId {
        self.fixed.unknown
    }

    /// The dynamic schema, interned before any source declarations.
    pub(crate) fn unknown_schema(&self) -> TypeId {
        self.fixed.unknown_schema
    }

    /// A new stand-in for a written type the database can't represent, distinct
    /// from every other
    #[expect(dead_code, reason = "no written type needs a stand-in now")]
    pub(crate) fn unsupported(&self, kind: Kind) -> TypeId {
        let occurrence = self.unsupported.get();
        self.unsupported.set(occurrence + 1);
        self.intern(Type::Unsupported { kind, occurrence })
    }

    /// The dynamic type or schema of a kind
    pub(crate) fn unknown_of(&self, kind: Kind) -> TypeId {
        match kind {
            Kind::Type => self.fixed.unknown,
            Kind::Schema => self.fixed.unknown_schema,
        }
    }

    /// The `@def` signatures of an overloaded function, in source order. Empty for
    /// a function with one signature. The function's own ID is its implementation,
    /// unless it's among these: then it has none (see [`Self::implementation`]).
    pub(crate) fn overloads(&self, id: DeclId) -> &[DeclId] {
        let overloads = match &self.phase {
            Phase::Local(local) => &local.overloads,
            Phase::Fork(base) => &base.declared().overloads,
        };
        overloads.get(&id).map_or(&[], |overloads| overloads)
    }

    /// A function's implementation signature: its own ID, unless it's overloaded
    /// without one
    pub(crate) fn implementation(&self, id: DeclId) -> Option<DeclId> {
        (!self.overloads(id).contains(&id)).then_some(id)
    }

    /// Record the `@def` signatures of an overloaded function once, before
    /// sealing.
    pub(crate) fn set_overloads(&mut self, id: DeclId, overloads: Vec<DeclId>) {
        self.require_open();
        assert!(
            !overloads.is_empty(),
            "an overloaded function has overloads"
        );
        assert!(
            self.local_mut()
                .overloads
                .insert(id, overloads.into())
                .is_none(),
            "overloads already set: {id:?}"
        );
    }

    /// An exhaustive class's direct subclasses, in declaration order: each instance
    /// of the class is an instance of one of them, or exactly of the class unless
    /// it's abstract. `None` for a class that isn't marked exhaustive, or whose mark
    /// is diagnosed.
    pub(crate) fn subclasses(&self, id: DeclId) -> Option<&[DeclId]> {
        let subclasses = match &self.phase {
            Phase::Local(local) => &local.subclasses,
            Phase::Fork(base) => &base.declared().subclasses,
        };
        subclasses.get(&id).map(|subclasses| &**subclasses)
    }

    /// Record an exhaustive class's direct subclasses once, before sealing
    pub(crate) fn set_subclasses(&mut self, id: DeclId, subclasses: Vec<DeclId>) {
        self.require_open();
        assert!(
            self.local_mut()
                .subclasses
                .insert(id, subclasses.into())
                .is_none(),
            "subclasses already set: {id:?}"
        );
    }

    pub(crate) fn intrinsic(&self, intrinsic: Intrinsic) -> Option<TypeId> {
        self.intrinsics().get(intrinsic)
    }

    /// The class of a function type's values, `Func`, or `None` if the type isn't
    /// a function, quantified or not
    pub(crate) fn func_class(&self, mut ty: TypeId) -> Option<TypeId> {
        let base = self.intrinsic(Intrinsic::Func)?;
        while let Type::Quantified { body, .. } = self.ty(ty) {
            ty = *body;
        }
        matches!(self.ty(ty), Type::Function(_)).then_some(base)
    }

    /// A class's metatype applied to `args`, as the class is
    pub(crate) fn meta(&self, class: DeclId, args: Vec<Argument>) -> TypeId {
        let base = self.intern(Type::Meta(class));
        match args.is_empty() {
            true => base,
            false => self.intern(Type::Apply {
                base,
                args: args.into(),
                kind: Kind::Type,
            }),
        }
    }

    /// What `impl` gives for a class's object applied to `args`
    pub(crate) fn implemented(&self, class: DeclId, args: Vec<Argument>) -> TypeId {
        let base = self.intern(Type::Impl(class));
        match args.is_empty() {
            true => base,
            false => self.intern(Type::Apply {
                base,
                args: args.into(),
                kind: Kind::Type,
            }),
        }
    }

    /// The class whose instance methods a type is `impl` of, with its arguments
    pub(crate) fn implemented_of(&self, ty: TypeId) -> Option<(DeclId, &[Argument])> {
        match self.ty(ty) {
            &Type::Impl(class) => Some((class, &[])),
            Type::Apply { base, args, .. } => match *self.ty(*base) {
                Type::Impl(class) => Some((class, &args[..])),
                _ => match self.written_metatype(*base, args) {
                    Some((false, class, args)) => Some((class, args)),
                    _ => None,
                },
            },
            _ => None,
        }
    }

    /// The erased argument `*` of `kind`
    pub(crate) fn star(&self, kind: Kind) -> TypeId {
        self.intern(Type::Star(kind))
    }

    /// Whether a type is an erased argument, `*`
    pub(crate) fn is_star(&self, ty: TypeId) -> bool {
        matches!(self.ty(ty), Type::Star(_))
    }

    /// A generic class's object as instantiated: `[T…] Meta(C)[T…]`,
    /// quantified over the class's own binders, which a call or a function
    /// type it's passed as solves. `None` if the class isn't generic.
    pub(crate) fn generic_object(&self, class: DeclId) -> Option<TypeId> {
        let Type::Quantified { binders, .. } = self.ty(self.declaration(class).ty) else {
            return None;
        };
        let binders = binders.clone();
        let args = binders
            .iter()
            .enumerate()
            .map(|(slot, binder)| {
                Argument::Positional(self.intern(Type::Bound {
                    reference: BoundRef::new(0, slot),
                    kind: binder.kind,
                }))
            })
            .collect();
        let body = self.meta(class, args);
        Some(self.intern(Type::Quantified { binders, body }))
    }

    /// The class whose metatype a type is, with its arguments
    pub(crate) fn meta_of(&self, ty: TypeId) -> Option<(DeclId, &[Argument])> {
        match self.ty(ty) {
            &Type::Meta(class) => Some((class, &[])),
            Type::Apply { base, args, .. } => match *self.ty(*base) {
                Type::Meta(class) => Some((class, &args[..])),
                _ => match self.written_metatype(*base, args) {
                    Some((true, class, args)) => Some((class, args)),
                    _ => None,
                },
            },
            _ => None,
        }
    }

    /// What a metatype reaches: `Type[C[A]]` for `Meta(C)[A]`, with the same
    /// arguments, so it's interpreted where the metatype is. `None` if it isn't a
    /// metatype, or `Type` isn't known.
    pub(crate) fn widen_meta(&self, ty: TypeId) -> Option<TypeId> {
        let (class, args) = self.meta_of(ty)?;
        let args = args.to_vec();
        let class_type = self.intrinsic(Intrinsic::Type)?;
        let base = self.intern(Type::Decl(class));
        let instance = match args.is_empty() {
            true => base,
            false => self.intern(Type::Apply {
                base,
                args: args.into(),
                kind: Kind::Type,
            }),
        };
        Some(self.intern(Type::Apply {
            base: class_type,
            args: vec![Argument::Positional(instance)].into(),
            kind: Kind::Type,
        }))
    }

    /// Associate a stub type once, before sealing. Missing associations are allowed.
    pub(crate) fn set_intrinsic(&mut self, intrinsic: Intrinsic, ty: TypeId) {
        self.require_open();
        assert!(
            self.intrinsic(intrinsic).is_none(),
            "intrinsic already set: {intrinsic:?}"
        );
        self.expect_kind(ty, intrinsic.info().kind);
        *self.local_mut().intrinsics.slot_mut(intrinsic) = Some(ty);
    }

    pub(crate) fn ty(&self, id: TypeId) -> &Type {
        match self.base() {
            Some(base) if id.index() < base.type_count => base.ty(id),
            base => &self.types[TypeId::new(id.index() - base.map_or(0, |base| base.type_count))],
        }
    }

    /// Whether a type contains the dynamic type or schema anywhere, not counting
    /// what its declarations expose
    pub(crate) fn contains_unknown(&self, id: TypeId) -> bool {
        match self.base() {
            Some(base) if id.index() < base.type_count => base.contains_unknown(id),
            base => self.gradual[id.index() - base.map_or(0, |base| base.type_count)],
        }
    }

    /// How many enclosing groups a type refers into: none for a closed type,
    /// which means the same in every environment
    pub(crate) fn open_groups(&self, id: TypeId) -> u32 {
        match self.base() {
            Some(base) if id.index() < base.type_count => base.open_groups(id),
            base => self.open[id.index() - base.map_or(0, |base| base.type_count)],
        }
    }

    /// The literal a literal type is, fresh or regular
    pub(crate) fn literal(&self, id: TypeId) -> Option<&Literal> {
        match self.ty(id) {
            Type::Literal(literal) | Type::Fresh(literal) => Some(literal),
            _ => None,
        }
    }

    /// A fresh literal's regular twin, or any other type itself
    pub(crate) fn regular(&self, id: TypeId) -> TypeId {
        match self.ty(id) {
            Type::Fresh(literal) => self.intern(Type::Literal(literal.clone())),
            _ => id,
        }
    }

    /// Every declaration of a sealed database
    pub(crate) fn declarations(&self) -> impl Iterator<Item = (DeclId, &Declaration)> {
        let declarations = match &self.phase {
            Phase::Local(local) => match &local.declarations {
                Declarations::Frozen(declarations) => declarations,
                Declarations::Building(_) => panic!("declaration database is not sealed"),
            },
            Phase::Fork(base) => &base.declared().declarations,
        };
        declarations
            .iter()
            .enumerate()
            .map(|(index, declaration)| (DeclId::from_index(index), declaration))
    }

    pub(crate) fn declaration(&self, id: DeclId) -> &Declaration {
        self.try_declaration(id).expect("unpopulated declaration")
    }

    /// The schema family a type is, or applies
    pub(crate) fn schema_family(&self, ty: TypeId) -> Option<DeclId> {
        let decl = match *self.ty(ty) {
            Type::Decl(decl) => decl,
            Type::Apply { base, .. } => match *self.ty(base) {
                Type::Decl(decl) => decl,
                _ => return None,
            },
            _ => return None,
        };
        (!self.declaration(decl).cases.is_empty()).then_some(decl)
    }

    /// Whether a class has an instance `(init)`, its own or one it inherits at
    /// runtime. A runtime supertype is a class's value, never an alias.
    pub(crate) fn has_init(&self, class: DeclId) -> bool {
        let mut visited = FxHashSet::default();
        let mut pending = vec![class];
        while let Some(class) = pending.pop() {
            if !visited.insert(class) {
                continue;
            }
            let Some(declaration) = self.try_declaration(class) else {
                continue;
            };
            if declaration.members.iter().any(|(key, member)| {
                key.special
                    && !key.private
                    && self.symbol(key.name) == "init"
                    && member.scope() == Scope::Instance
            }) {
                return true;
            }
            for supertype in declaration.supertypes.iter().filter(|s| s.runtime) {
                let mut ty = supertype.ty;
                if let Type::Apply { base, .. } = self.ty(ty) {
                    ty = *base;
                }
                if let Type::Decl(decl) = self.ty(ty) {
                    pending.push(*decl);
                }
            }
        }
        false
    }

    pub(crate) fn symbol(&self, id: SymbolId) -> &str {
        match self.base() {
            Some(base) if id.index() < base.symbol_count => base.symbol(id),
            base => {
                &self.symbols[SymbolId::new(id.index() - base.map_or(0, |base| base.symbol_count))]
            }
        }
    }

    pub(crate) fn intern_symbol(&self, text: &str) -> SymbolId {
        match self.base() {
            None => self.symbols.id(text),
            Some(base) => base.symbol_id(text).unwrap_or_else(|| {
                SymbolId::new(base.symbol_count + self.symbols.id(text).index())
            }),
        }
    }

    pub(crate) fn fresh_symbol(&self, text: &str) -> SymbolId {
        let id = self.symbols.fresh(text.into());
        SymbolId::new(self.base().map_or(0, |base| base.symbol_count) + id.index())
    }

    /// Whether a symbol was interned apart from its text's (see
    /// [`Self::fresh_symbol`])
    fn is_fresh_symbol(&self, id: SymbolId) -> bool {
        match self.base() {
            Some(base) if id.index() < base.symbol_count => base.is_fresh_symbol(id),
            base => self.symbols.is_fresh(SymbolId::new(
                id.index() - base.map_or(0, |base| base.symbol_count),
            )),
        }
    }

    pub(crate) fn allocate_unit(&mut self) -> UnitId {
        self.require_open();
        let id = UnitId::from_index(self.fixed.unit_count);
        self.fixed.unit_count += 1;
        id
    }

    pub(crate) fn allocate(&mut self) -> DeclId {
        let slots = self.local_mut().declarations.building_mut();
        let id = DeclId::from_index(slots.len());
        slots.push(None);
        id
    }

    pub(crate) fn populate(&mut self, id: DeclId, declaration: Declaration) {
        self.require_open();
        assert!(
            self.try_declaration(id).is_none(),
            "declaration already populated: {id:?}"
        );
        self.validate_declaration(&declaration);
        self.local_mut().declarations.building_mut()[id.index()] = Some(declaration);
    }

    /// Replace a sealed declaration's type, validating it as population does.
    /// Sealing closes the set of declarations; a checked one may still be refined.
    pub(crate) fn retype(&mut self, id: DeclId, ty: TypeId) {
        let Declarations::Frozen(declarations) = &mut self.local_mut().declarations else {
            panic!("declaration database is not sealed");
        };
        declarations[id.index()].ty = ty;
        self.validate_declaration(self.declaration(id));
        assert!(
            self.local().pending_kinds.borrow().is_empty(),
            "every kind is known once sealed"
        );
    }

    /// Record what tells each case of a sealed family from the others, by case
    pub(crate) fn discriminate(&mut self, family: DeclId, discriminants: Vec<Vec<TypeId>>) {
        let Declarations::Frozen(declarations) = &mut self.local_mut().declarations else {
            panic!("declaration database is not sealed");
        };
        let cases = &mut declarations[family.index()].cases;
        assert_eq!(
            cases.len(),
            discriminants.len(),
            "discriminants for each case"
        );
        for (case, mut found) in cases.iter_mut().zip(discriminants) {
            found.sort_unstable_dyn();
            found.dedup();
            case.discriminants = found.into();
        }
    }

    fn validate_declaration(&self, declaration: &Declaration) {
        assert!(
            declaration.source.span.unit.index() < self.fixed.unit_count,
            "unallocated unit ID"
        );
        self.expect_kind(declaration.ty, declaration.source.result_kind);
        let arity = match self.ty(declaration.ty) {
            // An alias without binders may be of a quantified type
            Type::Quantified { .. }
                if declaration.binders.is_empty() && declaration.source.kind == DeclKind::Alias =>
            {
                0
            }
            Type::Quantified { binders, .. } => binders.len(),
            _ => 0,
        };
        assert_eq!(
            arity,
            declaration.binders.len(),
            "binder metadata arity mismatch"
        );
        assert!(
            declaration.source.kind.nominal() || declaration.supertypes.is_empty(),
            "unexpected supertypes on transparent declaration"
        );
        for supertype in declaration.supertypes.iter() {
            self.expect_kind(supertype.ty, Kind::Type);
        }
        assert!(
            matches!(
                declaration.source.kind,
                DeclKind::Class | DeclKind::Protocol
            ) || declaration.members.is_empty(),
            "unexpected members on a declaration that is not a class"
        );
        for (_, member) in declaration.members.iter() {
            if let Member::Field { ty, .. } = member {
                self.expect_kind(*ty, Kind::Type);
            }
        }
        let fields = declaration
            .members
            .iter()
            .filter_map(|(_, member)| match member {
                Member::Field { ty, .. } => Some(*ty),
                _ => None,
            });
        for root in [declaration.ty]
            .into_iter()
            .chain(declaration.supertypes.iter().map(|supertype| supertype.ty))
            .chain(fields)
        {
            let rigid = self.walk(root, |id, _| match self.ty(id) {
                Type::Rigid { .. } => ControlFlow::Break(()),
                _ => ControlFlow::Continue(()),
            });
            assert!(rigid.is_continue(), "rigid in a declaration");
        }
    }

    pub(crate) fn seal(&mut self) {
        let local = self.local();
        let Declarations::Building(slots) = &local.declarations else {
            panic!("declaration database is sealed");
        };
        for (index, slot) in slots.iter().enumerate() {
            assert!(
                slot.is_some(),
                "unpopulated declaration: {:?}",
                DeclId::from_index(index)
            );
        }
        for (index, slot) in slots.iter().enumerate() {
            let declaration = slot.as_ref().unwrap();
            for decl in declaration
                .members
                .iter()
                .flat_map(|(_, member)| member.decls())
            {
                assert!(
                    matches!(
                        slots.get(decl.index()),
                        Some(Some(Declaration {
                            source: DeclSource {
                                kind: DeclKind::Function,
                                ..
                            },
                            ..
                        }))
                    ),
                    "method of {:?} is not a function",
                    DeclId::from_index(index)
                );
            }
        }
        for (id, overloads) in &local.overloads {
            for overload in overloads.iter().chain([id]) {
                assert!(
                    matches!(
                        slots.get(overload.index()),
                        Some(Some(Declaration {
                            source: DeclSource {
                                kind: DeclKind::Function,
                                ..
                            },
                            ..
                        }))
                    ),
                    "overload of {id:?} is not a function"
                );
            }
        }
        // Keep these checks even when normalization discarded the original node.
        for &(ty, expected) in local.pending_kinds.borrow().iter() {
            assert_eq!(self.kind(ty), expected, "type kind mismatch");
        }
        let local = self.local_mut();
        local.pending_kinds.get_mut().clear();
        let declarations = std::mem::take(local.declarations.building_mut())
            .into_iter()
            .map(Option::unwrap)
            .collect();
        local.declarations = Declarations::Frozen(declarations);
    }

    fn require_open(&self) {
        assert!(
            matches!(self.local().declarations, Declarations::Building(_)),
            "declaration database is sealed"
        );
    }

    pub(crate) fn kind(&self, id: TypeId) -> Kind {
        self.known_kind(id)
            .expect("kind of unpopulated declaration")
    }

    fn known_kind(&self, id: TypeId) -> Option<Kind> {
        match self.ty(id) {
            Type::Schema(_)
            | Type::Restricted { .. }
            | Type::Fields { .. }
            | Type::Repeat { .. } => Some(Kind::Schema),
            Type::Bound { kind, .. } | Type::Rigid { kind, .. } | Type::Apply { kind, .. } => {
                Some(*kind)
            }
            Type::Decl(id) => self
                .try_declaration(*id)
                .map(|decl| decl.source.result_kind),
            Type::Quantified { body, .. } => self.known_kind(*body),
            Type::Unknown(kind) | Type::Unsupported { kind, .. } | Type::Star(kind) => Some(*kind),
            _ => Some(Kind::Type),
        }
    }

    fn expect_kind(&self, id: TypeId, expected: Kind) {
        if let Some(actual) = self.known_kind(id) {
            assert_eq!(actual, expected, "type kind mismatch");
        } else {
            // Only an unpopulated declaration's kind is unknown, so never once sealed
            self.local().pending_kinds.borrow_mut().push((id, expected));
        }
    }

    pub(crate) fn intern(&self, ty: Type) -> TypeId {
        self.validate(&ty);
        let ty = self.normalize(ty);
        match self.base() {
            None => self.insert(ty),
            Some(base) => base
                .type_id(&ty)
                .unwrap_or_else(|| TypeId::new(base.type_count + self.insert(ty).index())),
        }
    }

    /// Intern into its own table, noting whether a new type contains `Unknown`
    /// and how many enclosing groups it refers into
    fn insert(&self, ty: Type) -> TypeId {
        let id = self.types.id_owned(ty);
        if id.index() == self.gradual.len() {
            let ty = &self.types[id];
            let mut gradual = matches!(ty, Type::Unknown(_));
            let mut open = match *ty {
                Type::Bound { reference, .. } => u32::from(reference.depth) + 1,
                _ => 0,
            };
            ty.visit_children(|child, groups| {
                gradual = gradual || self.contains_unknown(child);
                open = open.max(self.open_groups(child).saturating_sub(groups));
            });
            self.gradual.push(gradual);
            self.open.push(open);
        }
        id
    }

    /// A type's canonical outer form, which interning gives it: a quantifier
    /// without binders is its body, and an application of the `Union`, `Keys`,
    /// `Values` or `Entries` intrinsic is a union of its projection, and one of
    /// `Deletable` or `Clearable` a restricted schema, which leaves the dynamic
    /// schema as it is. One of `Fields` or `MutFields` is a member schema, which
    /// is the dynamic schema for the dynamic type. One of `Repeat` is a
    /// repeated schema, reduced once its count is exact (see
    /// [`Self::reduce_repeat`]). A union is
    /// flattened, with its members sorted and deduplicated, and each projection of
    /// a schema among them is evaluated as far as the schema is known (see
    /// [`Self::project`]), a projection of `{...S}` being one of `S`. A union
    /// with `Top` is `Top`, and one with a single member is it. A mapping whose
    /// packs are known is reduced, and the identity over one pack is the pack
    /// (see [`Self::reduce_map`]). A schema's key that is a fresh literal is its
    /// regular twin, since a key never decays. Children are
    /// assumed canonical already.
    pub(crate) fn normalize(&self, ty: Type) -> Type {
        let fresh = |key: TypeId| matches!(self.ty(key), Type::Fresh(_));
        let ty = match ty {
            Type::Schema(items)
                if items.iter().any(|item| match item.element {
                    Element::Keyed { key, .. } => fresh(key),
                    Element::Map(ref mapping) => mapping.key.is_some_and(fresh),
                    _ => false,
                }) =>
            {
                let items = items.iter().map(|item| SchemaItem {
                    multiplicity: item.multiplicity,
                    element: match item.element {
                        Element::Keyed { key, value } => Element::Keyed {
                            key: self.regular(key),
                            value,
                        },
                        Element::Map(ref mapping) => Element::Map(Mapping {
                            packs: mapping.packs.clone(),
                            key: mapping.key.map(|key| self.regular(key)),
                            value: mapping.value,
                        }),
                        ref element => element.clone(),
                    },
                });
                Type::Schema(items.collect())
            }
            ty => ty,
        };
        match ty {
            Type::Quantified { binders, body } if binders.is_empty() => self.ty(body).clone(),
            // A mapping whose packs are known is the schema it stands for. Alone,
            // the schema is it; among other items, the item includes it.
            Type::Schema(items)
                if items
                    .iter()
                    .any(|item| matches!(item.element, Element::Map(_))) =>
            {
                if let [
                    SchemaItem {
                        element: Element::Map(mapping),
                        ..
                    },
                ] = &items[..]
                {
                    return match self.reduce_map(mapping) {
                        Some(reduced) => reduced,
                        None => Type::Schema(items),
                    };
                }
                let items = items.iter().map(|item| match &item.element {
                    Element::Map(mapping) => match self.reduce_map(mapping) {
                        Some(reduced) => SchemaItem {
                            multiplicity: item.multiplicity,
                            element: Element::Include(self.intern(reduced)),
                        },
                        None => item.clone(),
                    },
                    _ => item.clone(),
                });
                Type::Schema(items.collect())
            }
            Type::Apply { base, args, kind } => {
                if let Some((meta, class, args)) = self.written_metatype(base, &args) {
                    let base = self.intern(match meta {
                        true => Type::Meta(class),
                        false => Type::Impl(class),
                    });
                    return match args.is_empty() {
                        true => self.ty(base).clone(),
                        false => Type::Apply {
                            base,
                            args: args.to_vec().into(),
                            kind,
                        },
                    };
                }
                if let Some(restricted) = self.restriction(base, &args) {
                    return self.normalize(restricted);
                }
                if let Some(fields) = self.fields(base, &args) {
                    return self.normalize(fields);
                }
                if let Some(repeat) = self.repeat(base, &args) {
                    return self.normalize(repeat);
                }
                match self.projection(base, &args) {
                    Some(members) => self.normalize(Type::Union(members.into())),
                    None => Type::Apply { base, args, kind },
                }
            }
            // Removing items of the dynamic schema leaves it
            Type::Restricted { schema, .. } if matches!(self.ty(schema), Type::Unknown(_)) => {
                self.ty(schema).clone()
            }
            Type::Repeat { item, count } => match self.reduce_repeat(item, count) {
                Some(reduced) => reduced,
                None => Type::Repeat { item, count },
            },
            // The dynamic type's members are the dynamic schema
            Type::Fields { target, .. } if matches!(self.ty(target), Type::Unknown(_)) => {
                Type::Unknown(Kind::Schema)
            }
            Type::Union(members) => {
                let mut normalized = Vec::new();
                let mut pending: Vec<UnionMember> = members.iter().rev().copied().collect();
                while let Some(member) = pending.pop() {
                    match member {
                        UnionMember::Type(id) => match self.ty(id) {
                            Type::Top => return Type::Top,
                            Type::Union(nested) => normalized.extend_from_slice(nested),
                            _ => normalized.push(member),
                        },
                        _ => {
                            // A projection of `{...S}` is the same projection of `S`
                            if let Type::Schema(items) = self.ty(member.id())
                                && let [
                                    SchemaItem {
                                        multiplicity: Multiplicity::Required,
                                        element: Element::Include(inner),
                                    },
                                ] = items[..]
                            {
                                pending.push(member.with(inner));
                                continue;
                            }
                            match self.project(member) {
                                Projected::Reduced(members) => {
                                    pending.extend(members.into_iter().rev())
                                }
                                Projected::Pending | Projected::Conflict => normalized.push(member),
                            }
                        }
                    }
                }
                normalized.sort_unstable_dyn();
                normalized.dedup();
                // A fresh literal is its regular twin's, which is kept
                let regular: Vec<TypeId> = normalized
                    .iter()
                    .filter_map(|member| match *member {
                        UnionMember::Type(id) if matches!(self.ty(id), Type::Literal(_)) => {
                            Some(id)
                        }
                        _ => None,
                    })
                    .collect();
                if !regular.is_empty() {
                    normalized.retain(|member| match *member {
                        UnionMember::Type(id) if matches!(self.ty(id), Type::Fresh(_)) => {
                            !regular.contains(&self.regular(id))
                        }
                        _ => true,
                    });
                }
                match normalized.as_slice() {
                    [UnionMember::Type(id)] => self.ty(*id).clone(),
                    _ => Type::Union(normalized.into()),
                }
            }
            ty => ty,
        }
    }

    /// What a written `Meta[C[A]]` or `Impl[C[A]]` stands for, when its argument
    /// is a populated class's application: whether it's `Meta`, the class, and
    /// its arguments. Anything else, such as a binder, stays as written.
    fn written_metatype(
        &self,
        base: TypeId,
        args: &[Argument],
    ) -> Option<(bool, DeclId, &[Argument])> {
        let meta = match Some(base) {
            ty if ty == self.intrinsic(Intrinsic::Meta) => true,
            ty if ty == self.intrinsic(Intrinsic::Impl) => false,
            _ => return None,
        };
        let [Argument::Positional(instance)] = *args else {
            return None;
        };
        let (class, args) = match self.ty(instance) {
            &Type::Decl(class) => (class, &[][..]),
            Type::Apply { base, args, .. } => match *self.ty(*base) {
                Type::Decl(class) => (class, &args[..]),
                _ => return None,
            },
            _ => return None,
        };
        let declaration = self.try_declaration(class)?;
        let generic = matches!(self.ty(declaration.ty), Type::Quantified { .. });
        (declaration.source.kind == DeclKind::Class && generic != args.is_empty())
            .then_some((meta, class, args))
    }

    /// The restricted schema an application of `Deletable` or `Clearable` stands
    /// for
    fn restriction(&self, base: TypeId, args: &[Argument]) -> Option<Type> {
        let (schema, restriction) = if self.intrinsic(Intrinsic::Deletable) == Some(base) {
            let [Argument::Positional(schema), Argument::Positional(key)] = *args else {
                return None;
            };
            (schema, Restriction::Deletable(key))
        } else if self.intrinsic(Intrinsic::Clearable) == Some(base) {
            let [Argument::Positional(schema)] = *args else {
                return None;
            };
            (schema, Restriction::Clearable)
        } else {
            return None;
        };
        Some(Type::Restricted {
            schema,
            restriction,
        })
    }

    /// The member schema an application of `Fields` or `MutFields` stands for
    fn fields(&self, base: TypeId, args: &[Argument]) -> Option<Type> {
        let access = if self.intrinsic(Intrinsic::Fields) == Some(base) {
            FieldAccess::Read
        } else if self.intrinsic(Intrinsic::MutFields) == Some(base) {
            FieldAccess::Write
        } else {
            return None;
        };
        let [Argument::Positional(target)] = *args else {
            return None;
        };
        Some(Type::Fields { target, access })
    }

    /// The repeated schema an application of `Repeat` stands for
    fn repeat(&self, base: TypeId, args: &[Argument]) -> Option<Type> {
        if self.intrinsic(Intrinsic::Repeat) != Some(base) {
            return None;
        }
        let [Argument::Positional(item), Argument::Positional(count)] = *args else {
            return None;
        };
        Some(Type::Repeat { item, count })
    }

    /// The schema `Repeat[item, count]` stands for, if its count is exact: a
    /// constant up to [`REPEAT_LIMIT`] gives that many required positions of
    /// `item`, and the dynamic count the dynamic schema. Any other count stays,
    /// as `Int`, a union of counts, or a variable may stand for several, and
    /// only where the schema is used covariantly may the solver take it as any
    /// count, `{*item}` (see `Solver::exposed_schema`).
    fn reduce_repeat(&self, item: TypeId, count: TypeId) -> Option<Type> {
        if let Type::Unknown(_) = self.ty(count) {
            return Some(Type::Unknown(Kind::Schema));
        }
        let &Literal::Int(n) = self.literal(count)? else {
            return None;
        };
        let n = usize::try_from(n).ok().filter(|&n| n <= REPEAT_LIMIT)?;
        let position = SchemaItem {
            multiplicity: Multiplicity::Required,
            element: Element::Positional(item),
        };
        Some(Type::Schema(vec![position; n].into()))
    }

    /// The union members an application of a projecting intrinsic stands for, one
    /// for each schema argument
    fn projection(&self, base: TypeId, args: &[Argument]) -> Option<Vec<UnionMember>> {
        for (intrinsic, member) in [
            (
                Intrinsic::IndexItem,
                UnionMember::IndexItem as fn(TypeId, TypeId) -> UnionMember,
            ),
            (Intrinsic::AssignItem, UnionMember::AssignItem),
            (Intrinsic::InsertItem, UnionMember::InsertItem),
        ] {
            if self.intrinsic(intrinsic) == Some(base) {
                return match *args {
                    [Argument::Positional(schema), Argument::Positional(key)] => {
                        Some(vec![member(schema, key)])
                    }
                    _ => None,
                };
            }
        }
        let member = [
            (
                Intrinsic::Union,
                UnionMember::Expand as fn(TypeId) -> UnionMember,
            ),
            (Intrinsic::Keys, UnionMember::Keys),
            (Intrinsic::IndexKeys, UnionMember::IndexKeys),
            (Intrinsic::Values, UnionMember::Values),
            (Intrinsic::Entries, UnionMember::Entries),
            (Intrinsic::PushItem, UnionMember::PushItem),
        ]
        .into_iter()
        .find(|&(intrinsic, _)| self.intrinsic(intrinsic) == Some(base))?
        .1;
        args.iter()
            .map(|arg| match *arg {
                Argument::Positional(schema) | Argument::Expand(schema) => Some(member(schema)),
                Argument::Keyword(..) => None,
            })
            .collect()
    }

    /// What a projection member of a union stands for, as far as its schema is
    /// known, or `None` to keep it. `Union[...S]` expands only a schema of
    /// positional items into their types, and projects an included schema the same
    /// way in turn, so a known item is reduced beside a pack. `Values` folds each
    /// item's value, ignoring its multiplicity, and projects an included schema
    /// the same way in turn. `Keys` and `Entries` fold the schema's keyed view
    /// (see [`Self::promoted`]): `Keys` takes each key, a fixed position's
    /// being its index, or `Int` for all positions if one varies; `IndexKeys` takes each
    /// keyed item's key, and `Int` for any positions, since an `Int` selects
    /// them all; `Entries` takes each `Tuple[key, value]`. A schema not yet
    /// known keeps the projection, and the dynamic schema projects to the
    /// dynamic type. `Entries` stays whole without a designated `Tuple`,
    /// `IndexKeys` of a schema with positions without a designated `Int`, and
    /// `Keys` and `Entries` with a varying position without one.
    pub(crate) fn project(&self, member: UnionMember) -> Projected {
        let Some(schema) = member.projected() else {
            return Projected::Pending;
        };
        // A mapping not yet reduced keeps the projection, and a mapping among
        // other items projects as the schema of it alone
        if self.mapping(schema).is_some() {
            return Projected::Pending;
        }
        let included = |element: &Element| match *element {
            Element::Include(inner) => Some(inner),
            Element::Map(ref mapping) => Some(self.mapped(mapping.clone())),
            _ => None,
        };
        if let UnionMember::Expand(_) = member {
            let Type::Schema(items) = self.ty(schema) else {
                return Projected::Pending;
            };
            return items
                .iter()
                .map(|item| match item.element {
                    Element::Positional(ty) => Some(UnionMember::Type(ty)),
                    Element::Include(_) | Element::Map(_) => {
                        included(&item.element).map(|inner| member.with(inner))
                    }
                    Element::Keyed { .. } => None,
                })
                .collect::<Option<_>>()
                .map_or(Projected::Pending, Projected::Reduced);
        }
        let items = match self.ty(schema) {
            Type::Unknown(_) => {
                return Projected::Reduced(vec![UnionMember::Type(self.fixed.unknown)]);
            }
            // Selecting by a key, or meeting values, takes the solver
            _ if member.solved() => return Projected::Pending,
            Type::Schema(items) => items,
            _ => return Projected::Pending,
        };
        if let UnionMember::Values(_) = member {
            let members = items
                .iter()
                .map(|item| match item.element {
                    Element::Include(_) | Element::Map(_) => {
                        member.with(included(&item.element).expect("an inclusion"))
                    }
                    Element::Positional(ty) | Element::Keyed { value: ty, .. } => {
                        UnionMember::Type(ty)
                    }
                })
                .collect();
            return Projected::Reduced(members);
        }
        let promoted = match self.promoted(schema) {
            Promotion::Promoted(promoted) => promoted,
            Promotion::Pending => return Projected::Pending,
            Promotion::Conflict => return Projected::Conflict,
        };
        let int = self.intrinsic(Intrinsic::Int);
        let index = |i: usize| self.intern(Type::Literal(Literal::Int(i as i128)));
        let mut members = Vec::new();
        match member {
            UnionMember::Keys(_) => {
                // A varying position's `Int` covers the fixed ones' indexes
                match (promoted.varying.is_empty(), int) {
                    (true, _) => members
                        .extend((0..promoted.fixed.len()).map(|i| UnionMember::Type(index(i)))),
                    (false, Some(int)) => members.push(UnionMember::Type(int)),
                    (false, None) => return Projected::Pending,
                }
                members.extend(
                    promoted
                        .keyed
                        .iter()
                        .map(|&(_, key, _)| UnionMember::Type(key)),
                );
            }
            UnionMember::IndexKeys(_) => {
                // An `Int` selects every position, as an index does
                if !promoted.fixed.is_empty() || !promoted.varying.is_empty() {
                    let Some(int) = int else {
                        return Projected::Pending;
                    };
                    members.push(UnionMember::Type(int));
                }
                members.extend(
                    promoted
                        .keyed
                        .iter()
                        .map(|&(_, key, _)| UnionMember::Type(key)),
                );
            }
            _ => {
                let mut pairs: Vec<(TypeId, TypeId)> = promoted
                    .fixed
                    .iter()
                    .enumerate()
                    .map(|(i, &value)| (index(i), value))
                    .collect();
                if !promoted.varying.is_empty() {
                    let Some(int) = int else {
                        return Projected::Pending;
                    };
                    pairs.extend(promoted.varying.iter().map(|&value| (int, value)));
                }
                pairs.extend(promoted.keyed.iter().map(|&(_, key, value)| (key, value)));
                for (key, value) in pairs {
                    let Some(entry) = self.entry(key, value) else {
                        return Projected::Pending;
                    };
                    members.push(UnionMember::Type(entry));
                }
            }
        }
        members.extend(promoted.opaque.iter().map(|&inner| member.with(inner)));
        Projected::Reduced(members)
    }

    /// A schema's keyed view, which a collection indexes: each position is keyed
    /// by its index, through inclusions. The positions before the first that may
    /// be missing or repeated have fixed indexes; the rest vary, as do those
    /// after an included schema not yet known. Such a schema stays opaque, unless
    /// it's alongside positions or a key that may be an index, since the view
    /// depends on its positions: then the view is pending.
    ///
    /// A key that may be the index of a position conflicts with it: an `Int`
    /// literal that a position may have, counting a negative one from the end,
    /// or a domain of `Int` alongside positions. So does a union with such a
    /// member. Whether any other domain holds an index takes subtyping, which
    /// the solver decides when it selects items.
    pub(crate) fn promoted(&self, schema: TypeId) -> Promotion {
        let mut promoted = Promoted::default();
        let mut varies = false;
        let mut pending = false;
        if !self.promote_into(
            schema,
            Multiplicity::Required,
            &mut promoted,
            &mut varies,
            &mut pending,
        ) {
            return Promotion::Pending;
        }
        let positions = !promoted.fixed.is_empty() || !promoted.varying.is_empty();
        let collides = |key| self.collides(key, promoted.fixed.len(), !promoted.varying.is_empty());
        if promoted.keyed.iter().any(|&(_, key, _)| collides(key)) {
            return Promotion::Conflict;
        }
        if pending
            && (positions
                || promoted
                    .keyed
                    .iter()
                    .any(|&(_, key, _)| self.collides(key, 0, true)))
        {
            return Promotion::Pending;
        }
        Promotion::Promoted(promoted)
    }

    /// Add a schema's items to its keyed view, as items of an item of
    /// `multiplicity`. Returns whether it's a schema.
    fn promote_into(
        &self,
        schema: TypeId,
        multiplicity: Multiplicity,
        promoted: &mut Promoted,
        varies: &mut bool,
        pending: &mut bool,
    ) -> bool {
        let Type::Schema(items) = self.ty(schema) else {
            return false;
        };
        for item in items.iter() {
            let multiplicity = multiplicity.compose(item.multiplicity);
            match item.element {
                Element::Positional(value) => {
                    *varies |= multiplicity != Multiplicity::Required;
                    match *varies {
                        true => {
                            promoted.varying.push(value);
                            promoted.varying_multiplicity.push(multiplicity);
                        }
                        false => promoted.fixed.push(value),
                    }
                }
                Element::Keyed { key, value } => promoted.keyed.push((multiplicity, key, value)),
                Element::Include(inner) => {
                    if !self.promote_into(inner, multiplicity, promoted, varies, pending) {
                        *pending |= !matches!(self.ty(inner), Type::Unknown(_));
                        *varies = true;
                        promoted.opaque.push(inner);
                    }
                }
                // A mapping not yet reduced is opaque
                Element::Map(ref mapping) => {
                    *pending = true;
                    *varies = true;
                    promoted.opaque.push(self.mapped(mapping.clone()));
                }
            }
        }
        true
    }

    /// Whether a key may be the index of a position, given how many positions
    /// have fixed indexes and whether more follow
    fn collides(&self, key: TypeId, fixed: usize, varying: bool) -> bool {
        match self.ty(key) {
            // A negative index counts from the end
            Type::Literal(Literal::Int(i)) | Type::Fresh(Literal::Int(i)) => {
                let fixed = i128::try_from(fixed).unwrap_or(i128::MAX);
                varying || (0..fixed).contains(i) || (-fixed..0).contains(i)
            }
            Type::Union(members) => members.iter().any(|member| match *member {
                UnionMember::Type(ty) => self.collides(ty, fixed, varying),
                _ => false,
            }),
            _ => (fixed > 0 || varying) && Some(key) == self.intrinsic(Intrinsic::Int),
        }
    }

    /// `Tuple[key, value]`, if `Tuple` is designated
    fn entry(&self, key: TypeId, value: TypeId) -> Option<TypeId> {
        let tuple = self.intrinsic(Intrinsic::Tuple)?;
        let item = |ty| SchemaItem {
            multiplicity: Multiplicity::Required,
            element: Element::Positional(ty),
        };
        let items = self.intern(Type::Schema(vec![item(key), item(value)].into()));
        Some(self.intern(Type::Apply {
            base: tuple,
            args: vec![Argument::Positional(items)].into(),
            kind: Kind::Type,
        }))
    }

    /// The schema a mapping stands for, if its packs are known well enough: the
    /// pattern for each item of its packs, with the item's multiplicity and, unless
    /// the pattern has a key, the item's key. The dynamic pack maps to the dynamic
    /// schema. A pack's included schema not yet known stays a mapping over it, but
    /// only a single pack may have one, since several packs' items correspond only
    /// once each is known. Several packs must agree, item by item, on multiplicity
    /// and on whether, and by which key, the item is keyed; otherwise the mapping
    /// stays.
    fn reduce_map(&self, mapping: &Mapping) -> Option<Type> {
        let Mapping { packs, key, value } = mapping;
        if let [pack] = **packs {
            // The identity over one pack is the pack, as `@...Ts` is `@Ts`
            if key.is_none()
                && let Type::Bound { reference, .. } = *self.ty(*value)
                && reference == BoundRef::new(0, 0)
            {
                return Some(self.ty(pack).clone());
            }
            if let Type::Unknown(_) = self.ty(pack) {
                return Some(Type::Unknown(Kind::Schema));
            }
        }
        let mut spliced = Vec::with_capacity(packs.len());
        for &pack in packs.iter() {
            let mut items = Vec::new();
            if !self.splice(pack, Multiplicity::Required, &mut items) {
                return None;
            }
            spliced.push(items);
        }
        // The pattern's item over the packs' items' types, keyed by its own key
        // where it has one, and otherwise by theirs
        let mapped = |multiplicity, source: Option<TypeId>, types: &[TypeId]| {
            let ty = self.instantiate(*value, types);
            let element = match (key, source) {
                (Some(key), _) => Element::Keyed {
                    key: self.instantiate(*key, types),
                    value: ty,
                },
                (None, Some(key)) => Element::Keyed { key, value: ty },
                (None, None) => Element::Positional(ty),
            };
            SchemaItem {
                multiplicity,
                element,
            }
        };
        if let [items] = &spliced[..] {
            // Over just a mapping not yet known, it's already as reduced as it gets
            if let [only] = &items[..]
                && matches!(only.element, Element::Map(_))
            {
                return None;
            }
            let items = items.iter().map(|spliced| match spliced.element {
                Element::Positional(ty) => mapped(spliced.multiplicity, None, &[ty]),
                Element::Keyed { key, value } => mapped(spliced.multiplicity, Some(key), &[value]),
                // Mapping an inclusion not yet known maps over it
                Element::Include(_) | Element::Map(_) => {
                    let inner = match spliced.element {
                        Element::Include(inner) => inner,
                        _ => self.intern(Type::Schema(vec![spliced.clone()].into())),
                    };
                    let inner = Mapping {
                        packs: vec![inner].into(),
                        ..mapping.clone()
                    };
                    let element = match self.reduce_map(&inner) {
                        Some(reduced) => Element::Include(self.intern(reduced)),
                        None => Element::Map(inner),
                    };
                    SchemaItem {
                        multiplicity: spliced.multiplicity,
                        element,
                    }
                }
            });
            return Some(Type::Schema(items.collect()));
        }
        let (first, rest) = spliced.split_first()?;
        if rest.iter().any(|items| items.len() != first.len()) {
            return None;
        }
        let mut items = Vec::with_capacity(first.len());
        for (index, lead) in first.iter().enumerate() {
            let mut types = Vec::with_capacity(spliced.len());
            for items in &spliced {
                let other = &items[index];
                if other.multiplicity != lead.multiplicity {
                    return None;
                }
                match (&lead.element, &other.element) {
                    (Element::Positional(_), &Element::Positional(ty)) => types.push(ty),
                    (Element::Keyed { key, .. }, &Element::Keyed { key: other, value })
                        if *key == other =>
                    {
                        types.push(value)
                    }
                    _ => return None,
                }
            }
            let source = match lead.element {
                Element::Keyed { key, .. } => Some(key),
                _ => None,
            };
            items.push(mapped(lead.multiplicity, source, &types));
        }
        Some(Type::Schema(items.into()))
    }

    /// The mapping a schema is, if it's just one: `{...P}` for a mapped
    /// inclusion `...P`. The solver relates a mapping as this schema.
    pub(crate) fn mapping(&self, schema: TypeId) -> Option<&Mapping> {
        match self.ty(schema) {
            Type::Schema(items) => match &items[..] {
                [
                    SchemaItem {
                        element: Element::Map(mapping),
                        ..
                    },
                ] => Some(mapping),
                _ => None,
            },
            _ => None,
        }
    }

    /// The schema of just a mapped inclusion, `{...P}`
    pub(crate) fn mapped(&self, mapping: Mapping) -> TypeId {
        self.intern(Type::Schema(
            vec![SchemaItem {
                multiplicity: Multiplicity::Required,
                element: Element::Map(mapping),
            }]
            .into(),
        ))
    }

    /// Add a schema's items to `items` as items of an item of `multiplicity`,
    /// splicing the schemas it includes that are known. Returns whether it's a
    /// schema.
    fn splice(
        &self,
        schema: TypeId,
        multiplicity: Multiplicity,
        items: &mut Vec<SchemaItem>,
    ) -> bool {
        let Type::Schema(spliced) = self.ty(schema) else {
            return false;
        };
        for item in spliced.iter() {
            let multiplicity = multiplicity.compose(item.multiplicity);
            match item.element {
                Element::Include(inner) if self.splice(inner, multiplicity, items) => {}
                ref element => items.push(SchemaItem {
                    multiplicity,
                    element: element.clone(),
                }),
            }
        }
        true
    }

    fn validate(&self, ty: &Type) {
        match ty {
            Type::Top
            | Type::Unknown(_)
            | Type::Unsupported { .. }
            | Type::Literal(_)
            | Type::Fresh(_)
            | Type::Star(_)
            | Type::Bound { .. } => {}
            Type::Decl(id) | Type::Meta(id) | Type::Impl(id) | Type::Rigid { decl: id, .. } => {
                self.try_declaration(*id);
            }
            Type::Apply { base, args, .. } => {
                // A constructor can return either kind. Arity/kind matching of
                // its ordinary arguments requires elaboration, not interning.
                self.ty(*base);
                for arg in args.iter() {
                    match arg {
                        Argument::Expand(id) => self.expect_kind(*id, Kind::Schema),
                        Argument::Positional(id) | Argument::Keyword(_, id) => {
                            self.ty(*id);
                        }
                    }
                }
            }
            Type::Union(members) => {
                for member in members.iter() {
                    match member {
                        UnionMember::Type(id) => self.expect_kind(*id, Kind::Type),
                        _ => {
                            self.expect_kind(member.id(), Kind::Schema);
                            if let Some(key) = member.key() {
                                self.expect_kind(key, Kind::Type);
                            }
                        }
                    }
                }
            }
            Type::Overloaded {
                overloads,
                function,
            } => {
                assert!(!overloads.is_empty(), "an overload set without overloads");
                if let Some(function) = function {
                    self.try_declaration(*function);
                }
                for id in overloads.iter() {
                    self.expect_kind(*id, Kind::Type);
                }
            }
            Type::Function(func) => {
                self.expect_kind(func.params, Kind::Schema);
                for id in [Some(func.result), func.input, func.output]
                    .into_iter()
                    .flatten()
                {
                    self.expect_kind(id, Kind::Type);
                }
            }
            Type::Schema(items) => {
                for item in items.iter() {
                    match item.element {
                        Element::Positional(id) => self.expect_kind(id, Kind::Type),
                        Element::Include(id) => self.expect_kind(id, Kind::Schema),
                        Element::Keyed { key, value } => {
                            self.expect_kind(key, Kind::Type);
                            self.expect_kind(value, Kind::Type);
                        }
                        Element::Map(ref mapping) => {
                            assert!(!mapping.packs.is_empty(), "a mapping over no packs");
                            assert!(
                                mapping.packs.len() <= usize::from(u16::MAX) + 1,
                                "binder count overflow"
                            );
                            assert!(
                                item.multiplicity == Multiplicity::Required,
                                "a mapping is required"
                            );
                            for pack in mapping.packs.iter() {
                                self.expect_kind(*pack, Kind::Schema);
                            }
                            for &ty in mapping.key.iter().chain([&mapping.value]) {
                                self.expect_kind(ty, Kind::Type);
                            }
                        }
                    }
                }
            }
            Type::Quantified { binders, body } => {
                assert!(
                    binders.len() <= usize::from(u16::MAX) + 1,
                    "binder count overflow"
                );
                self.ty(*body);
                for binder in binders.iter() {
                    assert!(
                        !matches!(binder.binding, Binding::Rest(_)) || binder.kind == Kind::Schema,
                        "rest binder must have schema kind"
                    );
                    if let Some(id) = binder.bound {
                        self.expect_kind(id, binder.kind);
                    }
                    if let Some(id) = binder.default {
                        self.expect_kind(id, binder.kind);
                    }
                }
            }
            Type::Restricted {
                schema,
                restriction,
            } => {
                self.expect_kind(*schema, Kind::Schema);
                if let Some(key) = restriction.key() {
                    self.expect_kind(key, Kind::Type);
                }
            }
            Type::Fields { target, .. } => self.expect_kind(*target, Kind::Type),
            Type::Repeat { item, count } => {
                self.expect_kind(*item, Kind::Type);
                self.expect_kind(*count, Kind::Type);
            }
        }
    }

    /// Expose one transparent declaration. No substitution or scope change occurs.
    #[cfg_attr(not(test), expect(dead_code, reason = "used by tests"))]
    pub(crate) fn deref_one(&self, ty: TypeId) -> Option<TypeId> {
        let Type::Decl(id) = self.ty(ty) else {
            return None;
        };
        let decl = self.declaration(*id);
        if decl.source.kind.nominal() {
            return None;
        }
        Some(decl.ty)
    }

    #[cfg_attr(not(test), expect(dead_code, reason = "used by tests"))]
    pub(crate) fn expose(&self, mut ty: TypeId) -> Result<Exposure, ExposureCycle> {
        let mut declarations = Vec::new();
        let mut visited = FxHashSet::default();
        while let Some(next) = self.deref_one(ty) {
            let Type::Decl(id) = *self.ty(ty) else {
                unreachable!()
            };
            declarations.push(id);
            if !visited.insert(id) {
                return Err(ExposureCycle(declarations));
            }
            ty = next;
        }
        Ok(Exposure { ty, declarations })
    }

    /// Visit each `(node, enclosing-group count)` once, without exposing
    /// declarations, until a visit breaks with a value.
    pub(crate) fn walk<B>(
        &self,
        root: TypeId,
        mut visit: impl FnMut(TypeId, u32) -> ControlFlow<B>,
    ) -> ControlFlow<B> {
        let mut broke = None;
        let _ = self.walk_each(root, &mut |id, depth| {
            visit(id, depth).map_break(|value| broke = Some(value))
        });
        match broke {
            Some(value) => ControlFlow::Break(value),
            None => ControlFlow::Continue(()),
        }
    }

    /// [`Database::walk`], not monomorphized for each visitor
    fn walk_each(
        &self,
        root: TypeId,
        visit: &mut dyn FnMut(TypeId, u32) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        let mut pending = vec![(root, 0u32)];
        let mut seen = FxHashSet::default();
        while let Some((id, depth)) = pending.pop() {
            if !seen.insert((id, depth)) {
                continue;
            }
            visit(id, depth)?;
            self.ty(id).visit_children(|child, groups| {
                pending.push((
                    child,
                    depth.checked_add(groups).expect("type nesting too deep"),
                ));
            });
        }
        ControlFlow::Continue(())
    }

    /// Insert groups at `cutoff` (positive amount), or remove groups beginning
    /// there (negative amount). References to removed groups are an error.
    /// Locally bound references beneath quantifiers are never shifted.
    pub(crate) fn shift(
        &self,
        root: TypeId,
        cutoff: u16,
        amount: i32,
    ) -> Result<TypeId, RemovedBinder> {
        let cutoff = u32::from(cutoff);
        if amount == 0 || self.open_groups(root) <= cutoff {
            return Ok(root);
        }
        self.shift_inner(root, cutoff, amount, &mut FxHashMap::default())
    }

    fn shift_inner(
        &self,
        id: TypeId,
        cutoff: u32,
        amount: i32,
        memo: &mut FxHashMap<(TypeId, u32), TypeId>,
    ) -> Result<TypeId, RemovedBinder> {
        if self.open_groups(id) <= cutoff {
            return Ok(id);
        }
        if let Some(result) = memo.get(&(id, cutoff)) {
            return Ok(*result);
        }
        let ty = self.ty(id);
        let result = if let Type::Bound { reference, kind } = *ty {
            let depth = u32::from(reference.depth);
            if depth < cutoff {
                id
            } else {
                let shifted = i64::from(depth) + i64::from(amount);
                if shifted < i64::from(cutoff) {
                    return Err(RemovedBinder(reference));
                }
                self.intern(Type::Bound {
                    reference: BoundRef {
                        depth: shifted.try_into().expect("binder depth overflow"),
                        ..reference
                    },
                    kind,
                })
            }
        } else {
            let mut changed = false;
            let mapped = ty.map_children(|child, groups| {
                let next = self.shift_inner(
                    child,
                    cutoff.checked_add(groups).expect("binder cutoff overflow"),
                    amount,
                    memo,
                )?;
                changed |= next != child;
                Ok(next)
            })?;
            if changed { self.intern(mapped) } else { id }
        };
        memo.insert((id, cutoff), result);
        Ok(result)
    }

    /// `root` with each occurrence of `from` replaced by `to`. All three are
    /// closed (see [`Self::open_groups`]), so an occurrence means the same at
    /// any depth.
    pub(crate) fn replace_closed(&self, root: TypeId, from: TypeId, to: TypeId) -> TypeId {
        debug_assert!([root, from, to].iter().all(|&ty| self.open_groups(ty) == 0));
        self.replace_closed_inner(root, from, to, &mut FxHashMap::default())
    }

    fn replace_closed_inner(
        &self,
        id: TypeId,
        from: TypeId,
        to: TypeId,
        memo: &mut FxHashMap<TypeId, TypeId>,
    ) -> TypeId {
        if id == from {
            return to;
        }
        if let Some(&replaced) = memo.get(&id) {
            return replaced;
        }
        let Ok(mapped) = self.ty(id).map_children(|child, _| {
            Ok::<_, std::convert::Infallible>(self.replace_closed_inner(child, from, to, memo))
        });
        let replaced = match mapped == *self.ty(id) {
            true => id,
            false => self.intern(mapped),
        };
        memo.insert(id, replaced);
        replaced
    }

    /// Replace the references to the group a closed type is interpreted in, as a
    /// declaration's binder bounds, defaults and body are, with `args`. The result
    /// is interpreted where `args` are.
    pub(crate) fn substitute(&self, root: TypeId, args: &[TypeId]) -> TypeId {
        if self.open_groups(root) == 0 {
            return root;
        }
        self.substitute_inner(root, 0, args, false, &mut FxHashMap::default())
    }

    /// Replace the references to the innermost group of an open type, as a
    /// mapping's pattern is, with `items`, interpreted where the type is. The
    /// result is interpreted where `items` are: the groups outside the replaced one
    /// are one nearer.
    pub(crate) fn instantiate(&self, root: TypeId, items: &[TypeId]) -> TypeId {
        if self.open_groups(root) == 0 {
            return root;
        }
        self.substitute_inner(root, 0, items, true, &mut FxHashMap::default())
    }

    /// The variance of `root`, as a mapping's pattern is, in slot `slot` of its
    /// innermost group: what the positions referring to it have in common, or
    /// `None` if none does. A position in a form whose variance isn't known,
    /// such as a quantified type, is invariant.
    pub(crate) fn slot_variance(&self, root: TypeId, slot: u16) -> Option<Variance> {
        let mut found = None;
        self.slot_variance_inner(root, slot, 0, Variance::Covariant, &mut found);
        found
    }

    /// The variance at which a mapping's pattern, its key and value, uses the
    /// item of pack `slot`
    pub(crate) fn pattern_variance(&self, mapping: &Mapping, slot: u16) -> Option<Variance> {
        let mut found = None;
        for &ty in mapping.key.iter().chain([&mapping.value]) {
            self.slot_variance_inner(ty, slot, 0, Variance::Covariant, &mut found);
        }
        found
    }

    /// Visit each immediate child of `id` with its variance relative to `id` and
    /// how many binder groups it enters. Positions whose variance isn't tracked
    /// directly (such as quantified types and projections) are visited as invariant.
    pub(crate) fn visit_children_variance(
        &self,
        id: TypeId,
        mut visit: impl FnMut(TypeId, Variance, u32),
    ) {
        match *self.ty(id) {
            Type::Apply { base, ref args, .. } => {
                // A transparent alias's binders vary as its body uses them
                let binders = match *self.ty(base) {
                    Type::Decl(decl) => match self.ty(self.declaration(decl).ty) {
                        Type::Quantified { binders, .. } if binders.len() == args.len() => {
                            Some(binders)
                        }
                        _ => None,
                    },
                    _ => None,
                };
                for (index, arg) in args.iter().enumerate() {
                    let (Argument::Positional(ty)
                    | Argument::Keyword(_, ty)
                    | Argument::Expand(ty)) = *arg;
                    let inner = match (binders, arg) {
                        (Some(binders), Argument::Positional(_)) => binders[index].variance,
                        _ => Variance::Invariant,
                    };
                    visit(ty, inner, 0);
                }
            }
            Type::Function(ref function) => {
                visit(function.params, Function::PARAMS_VARIANCE, 0);
                for channel in [function.input, function.output].into_iter().flatten() {
                    visit(channel, Function::PARAMS_VARIANCE, 0);
                }
                visit(function.result, Function::RESULT_VARIANCE, 0);
            }
            // A mapping's pack is where its pattern places its items, and its
            // count only adds items
            Type::Schema(ref items) => {
                for item in items.iter() {
                    match &item.element {
                        Element::Positional(ty) | Element::Include(ty) => {
                            visit(*ty, Variance::Covariant, 0)
                        }
                        Element::Keyed { key, value } => {
                            visit(*key, Variance::Covariant, 0);
                            visit(*value, Variance::Covariant, 0);
                        }
                        Element::Map(mapping) => {
                            for (index, &pack) in mapping.packs.iter().enumerate() {
                                let index =
                                    u16::try_from(index).expect("a mapping's packs fit a group");
                                let inner = self.pattern_variance(mapping, index);
                                visit(pack, inner.unwrap_or(Variance::Covariant), 0);
                            }
                            for &ty in mapping.key.iter().chain([&mapping.value]) {
                                visit(ty, Variance::Covariant, 1);
                            }
                        }
                    }
                }
            }
            Type::Union(ref members) => {
                for member in members.iter() {
                    match *member {
                        UnionMember::Type(ty) => visit(ty, Variance::Covariant, 0),
                        _ => {
                            visit(member.id(), Variance::Invariant, 0);
                            if let Some(key) = member.key() {
                                visit(key, Variance::Invariant, 0);
                            }
                        }
                    }
                }
            }
            ref ty => ty.visit_children(|ty, groups| visit(ty, Variance::Invariant, groups)),
        }
    }

    fn slot_variance_inner(
        &self,
        id: TypeId,
        slot: u16,
        local: u32,
        variance: Variance,
        found: &mut Option<Variance>,
    ) {
        if let Type::Bound { reference, .. } = *self.ty(id) {
            if u32::from(reference.depth) == local && reference.slot == slot {
                *found = match *found {
                    Some(seen) if seen != variance => Some(Variance::Invariant),
                    _ => Some(variance),
                };
            }
            return;
        }
        self.visit_children_variance(id, |ty, inner, groups| {
            self.slot_variance_inner(ty, slot, local + groups, variance.compose(inner), found)
        });
    }

    /// Replace the references to the group at `cutoff` with `args`. References
    /// beyond it are an error, unless `open` makes them one group nearer.
    fn substitute_inner(
        &self,
        id: TypeId,
        cutoff: u32,
        args: &[TypeId],
        open: bool,
        memo: &mut FxHashMap<(TypeId, u32), TypeId>,
    ) -> TypeId {
        if self.open_groups(id) <= cutoff {
            return id;
        }
        if let Some(result) = memo.get(&(id, cutoff)) {
            return *result;
        }
        let ty = self.ty(id);
        let result = match *ty {
            Type::Bound { reference, kind } => {
                let depth = u32::from(reference.depth);
                if depth < cutoff {
                    id
                } else if depth > cutoff {
                    assert!(open, "reference beyond a closed type's group");
                    self.intern(Type::Bound {
                        reference: BoundRef {
                            depth: reference.depth - 1,
                            ..reference
                        },
                        kind,
                    })
                } else {
                    let arg = args[usize::from(reference.slot)];
                    self.expect_kind(arg, kind);
                    let cutoff = u16::try_from(cutoff).expect("binder depth overflow");
                    self.shift(arg, 0, i32::from(cutoff))
                        .expect("inserting groups removes none")
                }
            }
            _ => {
                let mut changed = false;
                let mapped = ty
                    .map_children(|child, groups| {
                        let next = self.substitute_inner(
                            child,
                            cutoff.checked_add(groups).expect("binder cutoff overflow"),
                            args,
                            open,
                            memo,
                        );
                        changed |= next != child;
                        Ok::<_, std::convert::Infallible>(next)
                    })
                    .unwrap_or_else(|never| match never {});
                if changed { self.intern(mapped) } else { id }
            }
        };
        memo.insert((id, cutoff), result);
        result
    }

    /// Replace each fresh literal type with its class, where that is registered.
    /// A regular literal was written in a type, so it's kept, as are exact schema
    /// keys, the keys item projections select by, and binder bounds and defaults,
    /// since decaying them would change what they mean.
    pub(crate) fn decay(&self, root: TypeId) -> TypeId {
        self.decay_inner(root, false, &mut FxHashMap::default())
    }

    /// A type with the literals decayed that a value of it could be written
    /// through, as [`Database::decay`] decays them: those at a position that
    /// isn't covariant. A literal reached only through covariant positions, as a
    /// scalar, a union's member or a tuple's item is, is kept. A form it can't
    /// see into decays whole.
    pub(crate) fn decay_locked(&self, root: TypeId) -> TypeId {
        self.decay_inner(root, true, &mut FxHashMap::default())
    }

    fn decay_inner(
        &self,
        id: TypeId,
        locked: bool,
        memo: &mut FxHashMap<(TypeId, bool), TypeId>,
    ) -> TypeId {
        if let Some(&result) = memo.get(&(id, locked)) {
            return result;
        }
        let result = match self.ty(id) {
            Type::Fresh(literal) => {
                if locked {
                    id
                } else {
                    self.intrinsic(literal.intrinsic()).unwrap_or(id)
                }
            }
            Type::Literal(_) => id,
            Type::Union(members) => {
                let mut changed = false;
                let members = members
                    .iter()
                    .map(|member| {
                        let member_locked = locked && matches!(*member, UnionMember::Type(_));
                        let next = self.decay_inner(member.id(), member_locked, memo);
                        changed |= next != member.id();
                        member.with(next)
                    })
                    .collect();
                if changed {
                    self.intern(Type::Union(members))
                } else {
                    id
                }
            }
            Type::Schema(items) => {
                let mut changed = false;
                let items = items
                    .iter()
                    .map(|item| SchemaItem {
                        multiplicity: item.multiplicity,
                        element: match item.element {
                            Element::Positional(ty) => {
                                let next = self.decay_inner(ty, locked, memo);
                                changed |= next != ty;
                                Element::Positional(next)
                            }
                            Element::Include(ty) => {
                                let next = self.decay_inner(ty, locked, memo);
                                changed |= next != ty;
                                Element::Include(next)
                            }
                            Element::Keyed { key, value } => {
                                let next = self.decay_inner(value, locked, memo);
                                changed |= next != value;
                                Element::Keyed { key, value: next }
                            }
                            Element::Map(ref mapping) => {
                                let packs = (mapping.packs.iter())
                                    .map(|&pack| {
                                        let next = self.decay_inner(pack, locked, memo);
                                        changed |= next != pack;
                                        next
                                    })
                                    .collect();
                                let value = self.decay_inner(mapping.value, locked, memo);
                                changed |= value != mapping.value;
                                Element::Map(Mapping {
                                    packs,
                                    key: mapping.key,
                                    value,
                                })
                            }
                        },
                    })
                    .collect();
                if changed {
                    self.intern(Type::Schema(items))
                } else {
                    id
                }
            }
            &Type::Apply {
                base,
                ref args,
                kind,
            } if locked => {
                let binders = match *self.ty(base) {
                    Type::Decl(decl) if self.declaration(decl).source.kind.nominal() => {
                        match self.ty(self.declaration(decl).ty) {
                            Type::Quantified { binders, .. } if binders.len() == args.len() => {
                                Some(binders.clone())
                            }
                            _ => None,
                        }
                    }
                    _ => None,
                };
                match binders {
                    None => self.decay_inner(id, false, memo),
                    Some(binders) => {
                        let mut changed = false;
                        let args = args
                            .iter()
                            .zip(binders.iter())
                            .map(|(arg, binder)| match *arg {
                                Argument::Positional(ty) => {
                                    let arg_locked = binder.variance == Variance::Covariant;
                                    let next = self.decay_inner(ty, arg_locked, memo);
                                    changed |= next != ty;
                                    Argument::Positional(next)
                                }
                                Argument::Keyword(key, ty) => {
                                    let next = self.decay_inner(ty, false, memo);
                                    changed |= next != ty;
                                    Argument::Keyword(key, next)
                                }
                                Argument::Expand(ty) => {
                                    let next = self.decay_inner(ty, false, memo);
                                    changed |= next != ty;
                                    Argument::Expand(next)
                                }
                            })
                            .collect();
                        if changed {
                            self.intern(Type::Apply { base, args, kind })
                        } else {
                            id
                        }
                    }
                }
            }
            // Only the result is covariant
            Type::Function(function) if locked => {
                let function = function.clone();
                let params = self.decay_inner(function.params, false, memo);
                let result = self.decay_inner(function.result, true, memo);
                let input = function.input.map(|ty| self.decay_inner(ty, false, memo));
                let output = function.output.map(|ty| self.decay_inner(ty, false, memo));
                if params == function.params
                    && result == function.result
                    && input == function.input
                    && output == function.output
                {
                    id
                } else {
                    self.intern(Type::Function(Function {
                        params,
                        result,
                        input,
                        output,
                    }))
                }
            }
            _ if locked => self.decay_inner(id, false, memo),
            Type::Quantified { binders, body } => {
                let next = self.decay_inner(*body, false, memo);
                if next == *body {
                    id
                } else {
                    self.intern(Type::Quantified {
                        binders: binders.clone(),
                        body: next,
                    })
                }
            }
            ty => {
                let mut changed = false;
                let mapped = ty
                    .map_children(|child, _| {
                        let next = self.decay_inner(child, false, memo);
                        changed |= next != child;
                        Ok::<_, std::convert::Infallible>(next)
                    })
                    .unwrap_or_else(|never| match never {});
                if changed { self.intern(mapped) } else { id }
            }
        };
        memo.insert((id, locked), result);
        result
    }

    /// The binders of a quantified type's group that an item projection or a
    /// restriction in its body selects by, or that a repeated schema in it
    /// counts by, by slot. Its variables keep the literals they're given, since
    /// a decayed key would select differently, and a decayed count would admit
    /// any length.
    pub(crate) fn item_keys(&self, quantified: TypeId) -> Vec<u16> {
        let mut slots = Vec::new();
        let projections = self.key_projections(quantified).into_iter();
        let counts = self.binder_uses(quantified, |ty| match *ty {
            Type::Repeat { item, count } => vec![(item, count)],
            _ => Vec::new(),
        });
        for (slot, _, _) in projections.chain(counts) {
            if !slots.contains(&slot) {
                slots.push(slot);
            }
        }
        slots
    }

    /// The bounds item projections in a quantified type's body imply for its
    /// group's binders, with the binder's slot: `IndexKeys[S]` for each schema
    /// `S` the body selects items of by the binder, since a key outside them
    /// selects nothing. Each is interpreted in the group's environment. Only
    /// the body's own projections count: one under a nested quantifier may
    /// select from a schema of that quantifier's binders.
    pub(crate) fn implied_bounds(&self, quantified: TypeId) -> Vec<(u16, TypeId)> {
        let mut bounds = Vec::new();
        for (slot, schema, depth) in self.key_projections(quantified) {
            let keys = self.intern(Type::Union(vec![UnionMember::IndexKeys(schema)].into()));
            if depth == 0 && !bounds.contains(&(slot, keys)) {
                bounds.push((slot, keys));
            }
        }
        bounds
    }

    /// Each item projection or `Deletable` restriction in a quantified type's
    /// body whose key is one of its group's binders (see
    /// [`Type::keyed_projections`]): the binder's slot, the schema, and the
    /// number of groups the projection is under within the body
    fn key_projections(&self, quantified: TypeId) -> Vec<(u16, TypeId, u32)> {
        self.binder_uses(quantified, Type::keyed_projections)
    }

    /// Each use `uses` finds in a quantified type's body, as a type it's of and
    /// the type that uses it, whose user is one of its group's binders: the
    /// binder's slot, the type it's of, and the number of groups the use is
    /// under within the body
    fn binder_uses(
        &self,
        quantified: TypeId,
        uses: impl Fn(&Type) -> Vec<(TypeId, TypeId)>,
    ) -> Vec<(u16, TypeId, u32)> {
        let Type::Quantified { body, .. } = self.ty(quantified) else {
            return Vec::new();
        };
        let mut found = Vec::new();
        let mut pending = vec![(*body, 0u32)];
        let mut seen = FxHashSet::default();
        while let Some((ty, depth)) = pending.pop() {
            if !seen.insert((ty, depth)) {
                continue;
            }
            for (of, user) in uses(self.ty(ty)) {
                if let Type::Bound { reference, .. } = *self.ty(user)
                    && u32::from(reference.depth) == depth
                {
                    found.push((reference.slot, of, depth));
                }
            }
            self.ty(ty)
                .visit_children(|child, groups| pending.push((child, depth + groups)));
        }
        found
    }

    /// Split the first `count` binders off a quantified type's group. The result is
    /// quantified over the rest, and is interpreted where a group of the first
    /// `count` binders is, so viewing it where they are bound applies them. A method,
    /// lifted over its class's binders, is applied to a class's arguments this way.
    pub(crate) fn split(&self, ty: TypeId, count: usize) -> TypeId {
        if count == 0 {
            return ty;
        }
        if let Some(&split) = self.splits.borrow().get(&(ty, count)) {
            return split;
        }
        let split = self.split_uncached(ty, count);
        self.splits.borrow_mut().insert((ty, count), split);
        split
    }

    /// [`Self::split`], computed afresh
    fn split_uncached(&self, ty: TypeId, count: usize) -> TypeId {
        let Type::Quantified { binders, body } = self.ty(ty) else {
            panic!("splitting binders off a type without them")
        };
        assert!(count <= binders.len(), "splitting off too many binders");
        let rest = &binders[count..];
        let outer = usize::from(!rest.is_empty());
        let args: Vec<_> = binders
            .iter()
            .enumerate()
            .map(|(slot, binder)| {
                let reference = if slot < count {
                    BoundRef::new(outer, slot)
                } else {
                    BoundRef::new(0, slot - count)
                };
                self.intern(Type::Bound {
                    reference,
                    kind: binder.kind,
                })
            })
            .collect();
        let body = self.substitute(*body, &args);
        if rest.is_empty() {
            return body;
        }
        let binders = rest
            .iter()
            .map(|binder| Binder {
                bound: binder.bound.map(|bound| self.substitute(bound, &args)),
                default: binder
                    .default
                    .map(|default| self.substitute(default, &args)),
                ..binder.clone()
            })
            .collect();
        self.intern(Type::Quantified { binders, body })
    }

    /// Quantify a type interpreted where a group of `outer` is over that group,
    /// undoing [`Self::split`]: a type quantified over its own binders is
    /// quantified over `outer` followed by them.
    pub(crate) fn merge_groups(&self, outer: &[Binder], ty: TypeId) -> TypeId {
        if outer.is_empty() {
            return ty;
        }
        let Type::Quantified { binders, body } = self.ty(ty) else {
            return self.intern(Type::Quantified {
                binders: outer.iter().cloned().collect(),
                body: ty,
            });
        };
        // The inner group's bounds, defaults and body see it at depth 0 and the
        // outer group at depth 1
        let count = outer.len();
        let mut memo = FxHashMap::default();
        let mut merge = |ty| self.merge_inner(ty, 0, count, &mut memo);
        let inner: Vec<_> = binders
            .iter()
            .map(|binder| Binder {
                bound: binder.bound.map(&mut merge),
                default: binder.default.map(&mut merge),
                ..binder.clone()
            })
            .collect();
        let body = merge(*body);
        self.intern(Type::Quantified {
            binders: outer.iter().cloned().chain(inner).collect(),
            body,
        })
    }

    fn merge_inner(
        &self,
        id: TypeId,
        cutoff: u32,
        count: usize,
        memo: &mut FxHashMap<(TypeId, u32), TypeId>,
    ) -> TypeId {
        if self.open_groups(id) <= cutoff {
            return id;
        }
        if let Some(result) = memo.get(&(id, cutoff)) {
            return *result;
        }
        let ty = self.ty(id);
        let result = match *ty {
            Type::Bound { reference, kind } => {
                let depth = u32::from(reference.depth);
                if depth < cutoff {
                    id
                } else {
                    let reference = if depth == cutoff {
                        BoundRef {
                            slot: reference.slot
                                + u16::try_from(count).expect("binder slot overflow"),
                            ..reference
                        }
                    } else {
                        BoundRef {
                            depth: reference.depth - 1,
                            ..reference
                        }
                    };
                    self.intern(Type::Bound { reference, kind })
                }
            }
            _ => {
                let mut changed = false;
                let mapped = ty
                    .map_children(|child, groups| {
                        let next = self.merge_inner(
                            child,
                            cutoff.checked_add(groups).expect("binder cutoff overflow"),
                            count,
                            memo,
                        );
                        changed |= next != child;
                        Ok::<_, std::convert::Infallible>(next)
                    })
                    .unwrap_or_else(|never| match never {});
                if changed { self.intern(mapped) } else { id }
            }
        };
        memo.insert((id, cutoff), result);
        result
    }

    /// Which lanes a schema has items in, positional then keyed, as written: a
    /// keyed mapping's are keyed, another mapping's are its packs', and both
    /// where it isn't a literal schema
    pub(crate) fn schema_lanes(&self, schema: TypeId) -> (bool, bool) {
        let Type::Schema(items) = self.ty(schema) else {
            return (true, true);
        };
        let (mut positional, mut keyed) = (false, false);
        for item in items.iter() {
            match item.element {
                Element::Positional(_) => positional = true,
                Element::Keyed { .. } => keyed = true,
                Element::Include(inner) => {
                    let (inner_positional, inner_keyed) = self.schema_lanes(inner);
                    positional |= inner_positional;
                    keyed |= inner_keyed;
                }
                Element::Map(Mapping { key: Some(_), .. }) => keyed = true,
                Element::Map(Mapping { ref packs, .. }) => {
                    for &pack in packs.iter() {
                        let (pack_positional, pack_keyed) = self.schema_lanes(pack);
                        positional |= pack_positional;
                        keyed |= pack_keyed;
                    }
                }
            }
        }
        (positional, keyed)
    }

    /// The shape of a rest mode: `{*Value}`, `{**Sym: Value}` or both. The key is
    /// `Unknown` when `Sym` is not designated, which `std` reports if it was
    /// checked from source; what that hides is a cascade.
    pub(crate) fn rest_shape(&self, rest: Rest) -> TypeId {
        let top = self.top();
        let key = self.intrinsic(Intrinsic::Sym).unwrap_or(self.unknown());
        let positional = SchemaItem {
            multiplicity: Multiplicity::Repeated,
            element: Element::Positional(top),
        };
        let keyed = SchemaItem {
            multiplicity: Multiplicity::Repeated,
            element: Element::Keyed { key, value: top },
        };
        let items = match rest {
            Rest::Positional => vec![positional],
            Rest::Keyed => vec![keyed],
            Rest::All => vec![positional, keyed],
        };
        self.intern(Type::Schema(items.into()))
    }

    /// A binder's bound with `args` for its group, or its rest mode's shape for an
    /// unbounded rest binder
    pub(crate) fn binder_bound(&self, binder: &Binder, args: &[TypeId]) -> Option<TypeId> {
        match (binder.bound, binder.binding) {
            (Some(bound), _) => Some(self.substitute(bound, args)),
            (None, Binding::Rest(rest)) => Some(self.rest_shape(rest)),
            (None, _) => None,
        }
    }

    /// Whether a binder's bound is a schema with a mapping over the binder
    /// itself, at `slot` of its group
    fn maps_over_itself(&self, binder: &Binder, slot: u16) -> bool {
        let Some(Type::Schema(items)) = binder.bound.map(|bound| self.ty(bound)) else {
            return false;
        };
        let own = |ty: &TypeId| {
            matches!(*self.ty(*ty), Type::Bound { reference, .. }
            if reference.depth == 0 && reference.slot == slot)
        };
        items.iter().any(|item| match &item.element {
            Element::Map(mapping) => mapping.packs.iter().any(own),
            _ => false,
        })
    }

    /// What stands for a schema binder inside its own bound, where the bound is
    /// read in the binder's place and maps over it, as `Us @ {...Lt[Us]}` does.
    /// Reading the bound as written would meet the binder again without end.
    /// The bound over this pack is one every pack satisfying the bound is
    /// below: the widest pack the binder can be where the bound uses its items
    /// covariantly, and that pack with each item the bottom type where it uses
    /// them contravariantly. The widest pack is its sigil's shape, which its
    /// bound stays within, or any items for a binder without one. `None` if the
    /// bound doesn't map over the binder, at `slot` of its group, or uses its
    /// items both ways.
    pub(crate) fn standin(&self, binder: &Binder, slot: u16) -> Option<TypeId> {
        if !self.maps_over_itself(binder, slot) {
            return None;
        }
        let widest = match binder.binding {
            Binding::Rest(rest) => self.rest_shape(rest),
            _ => {
                let top = self.top();
                let items = [
                    Element::Positional(top),
                    Element::Keyed {
                        key: top,
                        value: top,
                    },
                ];
                let items = items.map(|element| SchemaItem {
                    multiplicity: Multiplicity::Repeated,
                    element,
                });
                self.intern(Type::Schema(items.to_vec().into()))
            }
        };
        match self.slot_variance(binder.bound?, slot)? {
            Variance::Covariant => Some(widest),
            Variance::Contravariant => Some(self.mapped(Mapping {
                packs: vec![widest].into(),
                key: None,
                value: self.bottom(),
            })),
            Variance::Invariant => None,
        }
    }

    /// The shape a rest binder's sigil gives it, where an argument must fit it
    /// as well as the bound: the bound maps over the binder, so it follows the
    /// argument's keys and lanes rather than limiting them
    pub(crate) fn sigil_shape(&self, binder: &Binder, slot: u16) -> Option<TypeId> {
        match binder.binding {
            Binding::Rest(rest) if self.maps_over_itself(binder, slot) => {
                Some(self.rest_shape(rest))
            }
            _ => None,
        }
    }

    /// A class applied to `given` for its first binders and to its later binders'
    /// defaults, each of which sees the arguments before it; `None` if one of
    /// those has no default
    #[cfg_attr(not(test), expect(dead_code, reason = "used by tests"))]
    pub(crate) fn apply_defaults(&self, decl: DeclId, given: &[TypeId]) -> Option<TypeId> {
        let Type::Quantified { binders, .. } = self.ty(self.declaration(decl).ty) else {
            return None;
        };
        let mut args: Vec<TypeId> = binders.iter().map(|b| self.unknown_of(b.kind)).collect();
        args[..given.len()].copy_from_slice(given);
        for slot in given.len()..binders.len() {
            args[slot] = self.substitute(binders[slot].default?, &args);
        }
        Some(self.intern(Type::Apply {
            base: self.intern(Type::Decl(decl)),
            args: args.into_iter().map(Argument::Positional).collect(),
            kind: Kind::Type,
        }))
    }

    /// The rigids of a declaration's binders, in slot order. Substituting them for
    /// its group gives the declaration as checked.
    pub(crate) fn rigids(&self, decl: DeclId) -> Vec<TypeId> {
        let declaration = self.declaration(decl);
        // An alias without binders may be of a quantified type
        let alias = declaration.binders.is_empty() && declaration.source.kind == DeclKind::Alias;
        let (false, Type::Quantified { binders, .. }) = (alias, self.ty(declaration.ty)) else {
            return Vec::new();
        };
        binders
            .iter()
            .enumerate()
            .map(|(slot, binder)| {
                self.intern(Type::Rigid {
                    decl,
                    slot: slot.try_into().expect("binder slot overflow"),
                    kind: binder.kind,
                })
            })
            .collect()
    }

    /// Replace `decl`'s rigids with references to its group, undoing [`Self::substitute`]
    /// with [`Self::rigids`]. Another declaration's rigid has escaped its check.
    pub(crate) fn abstract_rigids(&self, root: TypeId, decl: DeclId) -> Result<TypeId, Escape> {
        self.abstract_inner(root, 0, decl, &mut FxHashMap::default())
    }

    fn abstract_inner(
        &self,
        id: TypeId,
        cutoff: u32,
        decl: DeclId,
        memo: &mut FxHashMap<(TypeId, u32), TypeId>,
    ) -> Result<TypeId, Escape> {
        if let Some(result) = memo.get(&(id, cutoff)) {
            return Ok(*result);
        }
        let ty = self.ty(id);
        let result = match *ty {
            Type::Rigid {
                decl: owner,
                slot,
                kind,
            } => {
                if owner != decl {
                    return Err(Escape(id));
                }
                self.intern(Type::Bound {
                    reference: BoundRef {
                        depth: cutoff.try_into().expect("binder depth overflow"),
                        slot,
                    },
                    kind,
                })
            }
            _ => self.intern(ty.map_children(|child, groups| {
                self.abstract_inner(
                    child,
                    cutoff.checked_add(groups).expect("binder cutoff overflow"),
                    decl,
                    memo,
                )
            })?),
        };
        memo.insert((id, cutoff), result);
        Ok(result)
    }

    /// Quantify `body`, a type `decl` was checked with, over the `count` binders
    /// of its group that follow the first `outer.len()`, which `outer` stands for
    /// in their bounds and defaults. Its rigids for those binders become
    /// references to the new group, and what `body` refers to outside itself is
    /// one group further. Any other rigid stays.
    pub(crate) fn quantify_rigids(
        &self,
        body: TypeId,
        decl: DeclId,
        outer: &[TypeId],
        count: usize,
    ) -> TypeId {
        let Type::Quantified { binders, .. } = self.ty(self.declaration(decl).ty) else {
            panic!("quantifying over a declaration without binders")
        };
        let first = outer.len();
        let args: Vec<TypeId> = binders
            .iter()
            .enumerate()
            .map(|(slot, binder)| match slot.checked_sub(first) {
                None => outer[slot],
                Some(own) if own < count => self.intern(Type::Bound {
                    reference: BoundRef::new(0, own),
                    kind: binder.kind,
                }),
                // A later binder isn't in scope of an earlier one
                Some(_) => self.unknown_of(binder.kind),
            })
            .collect();
        let binders = binders[first..first + count]
            .iter()
            .map(|binder| Binder {
                bound: binder.bound.map(|bound| self.substitute(bound, &args)),
                default: binder
                    .default
                    .map(|default| self.substitute(default, &args)),
                ..binder.clone()
            })
            .collect();
        let body = self
            .shift(body, 0, 1)
            .expect("inserting groups removes none");
        let range = first..first + count;
        let body = self.quantify_inner(body, 0, decl, &range, &mut FxHashMap::default());
        self.intern(Type::Quantified { binders, body })
    }

    fn quantify_inner(
        &self,
        id: TypeId,
        cutoff: u32,
        decl: DeclId,
        range: &Range<usize>,
        memo: &mut FxHashMap<(TypeId, u32), TypeId>,
    ) -> TypeId {
        if let Some(result) = memo.get(&(id, cutoff)) {
            return *result;
        }
        let ty = self.ty(id);
        let result = match *ty {
            Type::Rigid {
                decl: owner,
                slot,
                kind,
            } if owner == decl && range.contains(&usize::from(slot)) => self.intern(Type::Bound {
                reference: BoundRef {
                    depth: cutoff.try_into().expect("binder depth overflow"),
                    slot: (usize::from(slot) - range.start)
                        .try_into()
                        .expect("binder slot overflow"),
                },
                kind,
            }),
            _ => {
                let mapped = ty
                    .map_children(|child, groups| {
                        Ok::<_, std::convert::Infallible>(self.quantify_inner(
                            child,
                            cutoff.checked_add(groups).expect("binder cutoff overflow"),
                            decl,
                            range,
                            memo,
                        ))
                    })
                    .unwrap_or_else(|never| match never {});
                self.intern(mapped)
            }
        };
        memo.insert((id, cutoff), result);
        result
    }
}

mod copy;
mod disjoint;
mod render;
#[cfg(test)]
mod tests;
mod trivial;

pub(crate) use copy::{Copier, Copies};
pub(crate) use disjoint::NoAncestor;
pub use render::Style;
pub(crate) use render::{Collection, Labels, Names, Shown};
