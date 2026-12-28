//! Core type AST, IDs, declaration metadata, and intrinsic definitions.

use std::num::NonZeroU32;

use dolang_util::{alias, intern};
use serde::{Deserialize, Serialize};

use super::Database;
use crate::diag::Span;

/// Symbol name for an omitted input ambient channel binder
pub(crate) const INPUT_CHANNEL: &str = "<";
/// Symbol name for an omitted output ambient channel binder
pub(crate) const OUTPUT_CHANNEL: &str = ">";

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

/// Variant order is part of the typelib wire format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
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

/// Variant order is part of the typelib wire format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) enum Variance {
    Invariant,
    Covariant,
    Contravariant,
}

/// Whether every instance of a class necessarily holds a value described by a
/// binder's argument, and whether that storage may be mutated.
/// Variant order is part of the typelib wire format.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) enum Carried {
    #[default]
    None,
    /// Carried immutably (e.g. `Tuple`, `Pack`). Sufficient for both refutation
    /// and union splitting.
    Immutable,
    /// Carried through mutable storage (e.g. a private field, `BaseDict`,
    /// `BaseRecord`). Sufficient for refutation, not for union splitting.
    Mutable,
}

impl Carried {
    /// Conservative join on `None < Immutable < Mutable`.
    pub(crate) fn join(self, other: Self) -> Self {
        match (self, other) {
            (Self::None, x) | (x, Self::None) => x,
            (Self::Immutable, Self::Immutable) => Self::Immutable,
            _ => Self::Mutable,
        }
    }

    /// Propagate carriage across a step (`self`: `Immutable` for a supertype or
    /// transparent alias, `Mutable` for a mutable field) into `target`.
    pub(crate) fn then(self, target: Self) -> Self {
        match (self, target) {
            (Self::None, _) | (_, Self::None) => Self::None,
            (Self::Immutable, Self::Immutable) => Self::Immutable,
            _ => Self::Mutable,
        }
    }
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

/// Variant order is part of the typelib wire format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) enum Rest {
    All,
    Positional,
    Keyed,
}

impl From<crate::RestKind> for Rest {
    fn from(kind: crate::RestKind) -> Self {
        match kind {
            crate::RestKind::Pos => Self::Positional,
            crate::RestKind::Key => Self::Keyed,
            crate::RestKind::Mixed => Self::All,
        }
    }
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
    pub(crate) carried: Carried,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Argument {
    Positional(TypeId),
    Keyword(SymbolId, TypeId),
    Expand(TypeId),
}

/// Variant order is part of the typelib wire format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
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
    /// Whether the signature's declared return type is literally `Never`
    /// (intensional divergence), as opposed to a generic or projected return
    /// type that later instantiates to bottom.
    pub(crate) diverges: bool,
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
    pub(super) fn with_key(self, key: TypeId) -> Self {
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

/// Where a slot of a declaration's outer group came from. Variant order is part
/// of the typelib wire format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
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
pub(crate) struct MemberKey<N = SymbolId> {
    pub(crate) name: N,
    pub(crate) special: bool,
    pub(crate) private: bool,
}

impl<N> MemberKey<N> {
    pub(crate) fn map<N2>(self, f: impl FnOnce(N) -> N2) -> MemberKey<N2> {
        MemberKey {
            name: f(self.name),
            special: self.special,
            private: self.private,
        }
    }
}

impl MemberKey {
    /// A special (parenthesized) public member key, such as `(init)` or `(call)`
    pub(crate) fn special(db: &Database, name: &str) -> Self {
        Self {
            name: db.intern_symbol(name),
            special: true,
            private: false,
        }
    }
}

/// A class member. Methods are function declarations, lifted over all of the
/// class's binders.
#[derive(Clone, Debug)]
pub(crate) enum Member<T = TypeId, D = DeclId> {
    /// Its type is interpreted in the scope of the class's outer binder group.
    Field {
        ty: T,
        scope: Scope,
        public: bool,
    },
    Method {
        decl: D,
        scope: Scope,
        public: bool,
    },
    /// A computed field, read and written through methods
    Property {
        getter: Option<D>,
        setter: Option<D>,
        scope: Scope,
        public: bool,
    },
    /// A method its decorators replace with a value of unknown type
    Decorated {
        decl: D,
        scope: Scope,
        public: bool,
    },
}

impl<T, D> Member<T, D> {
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

    pub(crate) fn map<T2, D2>(
        self,
        map_ty: impl FnOnce(T) -> T2,
        mut map_decl: impl FnMut(D) -> D2,
    ) -> Member<T2, D2> {
        match self {
            Self::Field { ty, scope, public } => Member::Field {
                ty: map_ty(ty),
                scope,
                public,
            },
            Self::Method {
                decl,
                scope,
                public,
            } => Member::Method {
                decl: map_decl(decl),
                scope,
                public,
            },
            Self::Property {
                getter,
                setter,
                scope,
                public,
            } => Member::Property {
                getter: getter.map(&mut map_decl),
                setter: setter.map(&mut map_decl),
                scope,
                public,
            },
            Self::Decorated {
                decl,
                scope,
                public,
            } => Member::Decorated {
                decl: map_decl(decl),
                scope,
                public,
            },
        }
    }
}

impl<T, D: Copy> Member<T, D> {
    /// The function declarations it holds
    pub(crate) fn decls(&self) -> impl Iterator<Item = D> {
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
pub(crate) struct Supertype<T = TypeId> {
    /// Interpreted in the scope of the declaration's outer binder group, when
    /// present.
    pub(crate) ty: T,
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
pub(crate) struct Case<T = TypeId> {
    /// The schema the case matches
    pub(crate) body: T,
    /// The application of the family the case builds
    pub(crate) result: T,
    /// The types of the body's items that tell the case from another of its
    /// family, as the body writes them, sorted: the other case's items there
    /// share no value with them. Empty until the family's cases are found
    /// disjoint (see [`Database::discriminate`]), and where they aren't.
    pub(crate) discriminants: alias::Box<[T]>,
}

/// Transparent declaration chain, including the repeated declaration closing it.
#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ExposureCycle(pub(crate) Vec<DeclId>);

/// A reference that prevents removing its enclosing binder group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RemovedBinder(pub(crate) BoundRef);

/// A rigid of a declaration other than the one being abstracted over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Escape(pub(crate) TypeId);

#[cfg(test)]
#[derive(Debug, PartialEq, Eq)]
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
pub(super) struct Intrinsics([Option<TypeId>; Intrinsic::ALL.len()]);

impl Intrinsics {
    pub(super) fn get(&self, intrinsic: Intrinsic) -> Option<TypeId> {
        self.0[intrinsic as usize]
    }

    pub(super) fn slot_mut(&mut self, intrinsic: Intrinsic) -> &mut Option<TypeId> {
        &mut self.0[intrinsic as usize]
    }
}
