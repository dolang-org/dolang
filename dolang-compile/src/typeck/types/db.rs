//! Type database storage, lifecycle, interning, forking, sealing, and validation.

use std::{cell::RefCell, ops::ControlFlow, sync::Arc};

use dolang_util::{alias, frozen::Frozen, intern, mono::MonoVec, sort::SortDyn};
use rustc_hash::FxHashMap;

use super::{
    Argument, Binding, DeclId, DeclKind, DeclSource, Declaration, Element, Intrinsic, Intrinsics,
    Kind, Member, Multiplicity, SymbolId, SymbolTag, Type, TypeId, TypeTag, UnionMember, UnitId,
};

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

/// What a database that isn't a fork holds besides its types and symbols
pub(super) struct Local {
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
    pub(super) parent: Option<Arc<Shared>>,
    pub(super) types: Frozen<intern::Table<Type, TypeTag>>,
    /// Whether each of its types contains `Unknown`
    gradual: Frozen<MonoVec<bool>>,
    /// How many enclosing groups each of its types refers into
    open: Frozen<MonoVec<u32>>,
    pub(super) symbols: Frozen<intern::Table<String, SymbolTag>>,
    /// Its types and symbols, its parent's included
    pub(super) type_count: usize,
    pub(super) symbol_count: usize,
    /// The root's alone, which its layers read
    declared: Option<Declared>,
    pub(super) fixed: Fixed,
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
    pub(super) fn root(self: &Arc<Self>) -> &Arc<Self> {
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
pub(super) struct Fixed {
    pub(super) top: TypeId,
    pub(super) bottom: TypeId,
    pub(super) unknown: TypeId,
    pub(super) unknown_schema: TypeId,
    pub(super) unit_count: usize,
}

pub(super) enum Phase {
    Local(Box<Local>),
    Fork(Arc<Shared>),
}

pub(crate) struct Database {
    pub(super) phase: Phase,
    /// Every type, or in a fork, those its base lacks, numbered after the base's
    types: intern::Table<Type, TypeTag>,
    /// Whether each of its types contains `Unknown`, by its own index
    gradual: MonoVec<bool>,
    /// How many enclosing groups each of its types refers into, by its own index
    open: MonoVec<u32>,
    /// Every symbol, or in a fork, those its base lacks, as for types
    symbols: intern::Table<String, SymbolTag>,
    pub(super) fixed: Fixed,
    /// In a fork, what it settled decorated members to, which its layer keeps
    settled: Option<Arc<Settled>>,
    /// What [`Self::split`] gave each type and count it was asked for, which
    /// member lookups ask for again and again
    pub(super) splits: RefCell<FxHashMap<(TypeId, usize), TypeId>>,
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

    pub(super) fn try_declaration(&self, id: DeclId) -> Option<&Declaration> {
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
    pub(super) fn is_fresh_symbol(&self, id: SymbolId) -> bool {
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
            Type::Unknown(kind) | Type::Star(kind) => Some(*kind),
            _ => Some(Kind::Type),
        }
    }

    pub(super) fn expect_kind(&self, id: TypeId, expected: Kind) {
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

    fn validate(&self, ty: &Type) {
        match ty {
            Type::Top
            | Type::Unknown(_)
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
}
