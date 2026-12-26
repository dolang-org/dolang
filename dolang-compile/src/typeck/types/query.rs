//! Read-only type queries, variance, literal decay, and schema/binder helpers.

use std::ops::ControlFlow;

use rustc_hash::{FxHashMap, FxHashSet};

use super::{
    Argument, Binder, Binding, BoundRef, Database, DeclId, Element, Function, INPUT_CHANNEL,
    Intrinsic, Kind, Literal, Mapping, Multiplicity, NoAncestor, Rest, SchemaItem, Scope, SymbolId,
    Type, TypeId, UnionMember, Variance,
};
#[cfg(test)]
use super::{Exposure, ExposureCycle};

impl Database {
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

    /// Whether a symbol names an omitted input ambient channel binder
    pub(crate) fn is_input_channel(&self, name: SymbolId) -> bool {
        self.symbol(name) == INPUT_CHANNEL
    }

    /// The declaration a type is or applies, with its arguments (empty if bare)
    pub(crate) fn decl_head(&self, ty: TypeId) -> Option<(DeclId, &[Argument])> {
        match self.ty(ty) {
            &Type::Decl(decl) => Some((decl, &[])),
            Type::Apply { base, args, .. } => match *self.ty(*base) {
                Type::Decl(decl) => Some((decl, &args[..])),
                _ => None,
            },
            _ => None,
        }
    }

    /// A declaration's binders when it is applied to `arity` arguments
    pub(crate) fn decl_binders(&self, decl: DeclId, arity: usize) -> Option<&[Binder]> {
        match self.ty(self.declaration(decl).ty) {
            Type::Quantified { binders, .. } if binders.len() == arity => Some(binders),
            _ => None,
        }
    }

    /// The binders of the declaration at `base` when it is applied to `arity` arguments
    pub(crate) fn applied_binders(&self, base: TypeId, arity: usize) -> Option<&[Binder]> {
        match *self.ty(base) {
            Type::Decl(decl) => self.decl_binders(decl, arity),
            _ => None,
        }
    }

    /// The declaration a supertype applies, `None` for `Value`
    pub(crate) fn supertype_decl(&self, ty: TypeId) -> Result<Option<DeclId>, NoAncestor> {
        if ty == self.top() {
            return Ok(None);
        }
        let Some((decl, _)) = self.decl_head(ty) else {
            return Err(NoAncestor::Unknown);
        };
        if Some(decl) == self.intrinsic_decl(Intrinsic::Value) {
            return Ok(None);
        }
        Ok(Some(decl))
    }

    /// Whether `from` names `to` among its supertypes, directly or through
    /// theirs, type arguments aside
    pub(crate) fn reaches_decl(&self, from: DeclId, to: DeclId) -> bool {
        let mut seen = FxHashSet::default();
        let mut stack = vec![from];
        while let Some(decl) = stack.pop() {
            if decl == to {
                return true;
            }
            if !seen.insert(decl) {
                continue;
            }
            let supertypes = &self.declaration(decl).supertypes;
            stack.extend(
                supertypes
                    .iter()
                    .filter_map(|supertype| self.supertype_decl(supertype.ty).ok().flatten()),
            );
        }
        false
    }

    /// The declaration an intrinsic is, when it is one
    pub(crate) fn intrinsic_decl(&self, intrinsic: Intrinsic) -> Option<DeclId> {
        match *self.ty(self.intrinsic(intrinsic)?) {
            Type::Decl(decl) => Some(decl),
            _ => None,
        }
    }

    /// The schema family a type is, or applies
    pub(crate) fn schema_family(&self, ty: TypeId) -> Option<DeclId> {
        let (decl, _) = self.decl_head(ty)?;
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
                if let Some((decl, _)) = self.decl_head(supertype.ty) {
                    pending.push(decl);
                }
            }
        }
        false
    }

    /// Expose one transparent declaration. No substitution or scope change occurs.
    #[cfg(test)]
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

    #[cfg(test)]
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
                let binders = self.applied_binders(base, args.len());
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
                        self.decl_binders(decl, args.len()).map(<[Binder]>::to_vec)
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
                        diverges: function.diverges,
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
        let _ = self.walk(*body, |ty, depth| -> ControlFlow<()> {
            for (of, user) in uses(self.ty(ty)) {
                if let Type::Bound { reference, .. } = *self.ty(user)
                    && u32::from(reference.depth) == depth
                {
                    found.push((reference.slot, of, depth));
                }
            }
            ControlFlow::Continue(())
        });
        found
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
    #[cfg(test)]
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
}
