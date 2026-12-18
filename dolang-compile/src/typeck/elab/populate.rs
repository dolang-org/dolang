//! Population: every declaration lifted and interned into the type database, ready
//! to seal.
//!
//! Each declaration signature is closed over one flat binder group: the outer
//! binders it is lifted over, its written binders, then its implicit ambient binders.
//! A reference to a declaration passes the binders it is lifted over as leading
//! arguments, and places type arguments by the binders they fill. An omitted type
//! argument takes its binder's default, which may refer to the binders before it; a
//! later binder stands for the dynamic type there.
//!
//! Every site with an error, diagnosed here or before, is interned as the dynamic
//! type or schema of the kind its position requires, so the database keeps every
//! structural invariant. Nothing here validates the database.

use std::{
    collections::hash_map::Entry as MapEntry,
    fmt::{self, Write},
    slice,
};

use rustc_hash::{FxHashMap, FxHashSet};

use super::{
    Ambient, BinderRef, DeclNode, Designated, Diag, Head, ParamTy, Referent, RestSlot, Role, Slot,
    Tables, UnitDiag,
    sig::{self, Form},
    surface::{
        self, BinderKind, Class, ConstLit, Member as SourceMember, MemberScope, Name, ParamKind,
        Ref, Signature, SiteId, Super, Symbol, TypeExpr, TypeKey, TypeParam, TypeQuant,
    },
};
use crate::{
    RestKind,
    ast::SpecialMethod,
    diag::Span,
    diag::{NoteKind, Severity},
    typeck::report::Report,
    typeck::r#type::{
        Argument, Binder, BinderOrigin, BinderSource, Binding, BoundRef, Case, Database, DeclId,
        DeclKind, DeclSource, Declaration, Element, Function, Heirs, Intrinsic, Kind, Literal,
        Mapping, Member, MemberKey, Multiplicity, Rest, SchemaItem, Scope, Supertype, Type, TypeId,
        UnionMember, UnitId, UnitSpan, Variance,
    },
};

/// The most slots a binder group may have
const MAX_BINDERS: usize = u16::MAX as usize + 1;
/// The deepest a type expression may nest
const MAX_TYPE_DEPTH: usize = 256;

/// Lift and intern every declaration into `db`, which is left ready to seal.
pub(crate) fn populate(db: &mut Database, tables: &mut Tables<'_>, diags: &mut Vec<UnitDiag>) {
    // Without an implementation, which resolution reports, the first overload
    // holds the function's own ID
    for id in tables.decl_ids() {
        let count = tables.sig_count(id);
        if count > 1 {
            let primary = tables.decl(id).primary_sig();
            let signatures = (0..count)
                .filter(|&sig| Some(sig) != primary)
                .map(|sig| {
                    tables
                        .sig_decl((id, sig))
                        .expect("every signature is declared")
                })
                .collect();
            db.set_overloads(id, signatures);
        }
    }

    let mut groups = FxHashMap::default();
    let mut broken = FxHashSet::default();
    // A typelib's declarations are installed, their groups recorded as read
    let sourced = |id: DeclId| tables.decl(id).is_sourced();
    for id in tables.decl_ids().filter(|&id| sourced(id)) {
        for sig in 0..tables.sig_count(id) {
            let mut group = tables
                .lifted(id)
                .expect("every declaration is lifted")
                .to_vec();
            let written = tables.binder_count(id, sig);
            group.extend((0..written).map(|slot| BinderRef {
                decl: id,
                sig,
                slot,
            }));
            let channels = sig::own_channels(tables, id, sig);
            if let Some(channels) = channels {
                for ambient in channels {
                    if let Ambient::Implicit(binder) = ambient {
                        group.push(binder);
                    }
                }
            }
            if group.len() > MAX_BINDERS {
                diags.push((
                    tables.decl(id).unit,
                    Diag::new(TooManyBinders(sig_span(tables, id, sig))),
                ));
                broken.insert((id, sig));
            }
            groups.insert((id, sig), group);
        }
    }

    for (&decl, designated) in &tables.designated {
        let intrinsic = match *designated {
            Designated::Intrinsic(intrinsic) => intrinsic,
            // Its name is top, but its members are every value's
            Designated::Value => Intrinsic::Value,
            _ => continue,
        };
        let ty = db.intern(Type::Decl(decl));
        db.set_intrinsic(intrinsic, ty);
    }

    let mut populate = Populate {
        tables: &*tables,
        db: &*db,
        groups: &groups,
        broken: &broken,
        diags: Vec::new(),
        reported: FxHashSet::default(),
        defaults: FxHashMap::default(),
        expanding: Vec::new(),
        pattern: None,
    };
    for (id, site) in tables.sites() {
        let scope = populate.scope(site.group(), site.unit);
        let ty = match site.role {
            Role::Type | Role::Cast => populate.site(scope, id, Kind::Type, 0),
            Role::Rest => {
                let kind = tables.kind_of(&site.ty).unwrap_or(Kind::Type);
                populate.site(scope, id, kind, 0)
            }
            Role::Pattern => {
                let (scope, ty) = populate.enter(scope, id);
                populate.pattern(scope, ty)
            }
            Role::Bound(binder) => populate.bound(scope, binder, id),
            Role::Default(binder) => populate.site(scope, id, populate.kind(binder), 0),
            Role::Alias(decl) => populate.site(
                scope,
                id,
                tables
                    .alias_kind(decl)
                    .expect("every alias has a kind")
                    .kind,
                0,
            ),
            Role::CaseBody(_) | Role::CaseResult(_) => populate.site(scope, id, Kind::Schema, 0),
        };
        site.interned.set(ty);
    }
    let mut declarations = Vec::new();
    for id in tables.decl_ids().filter(|&id| sourced(id)) {
        populate.decl(id, &mut declarations);
    }
    // A supertype closing a cycle is dropped, so that the database's supertypes
    // stay acyclic and walking them can't revisit a declaration
    for (decl, ty) in populate.inheritance_cycles() {
        let (_, declaration) = declarations
            .iter_mut()
            .find(|(id, _)| *id == decl)
            .expect("a class with supertypes is populated");
        let mut supertypes = declaration.supertypes.to_vec();
        if let Some(at) = supertypes.iter().position(|supertype| supertype.ty == ty) {
            supertypes.remove(at);
        }
        declaration.supertypes = supertypes.into();
    }
    diags.append(&mut populate.diags);

    for (id, declaration) in declarations {
        db.populate(id, declaration);
    }
    for (key, group) in groups {
        tables.facts_mut(key.0).groups.insert(key, group);
    }
}

/// The name of signature `sig` of a named declaration
fn sig_name(tables: &Tables<'_>, decl: DeclId, sig: usize) -> Name {
    match tables.decl(decl).surface() {
        Some(DeclNode::Defs(defs)) => defs[sig].name,
        Some(DeclNode::Methods(methods)) => methods[sig].name,
        Some(DeclNode::Closure(_) | DeclNode::Quantifier(_)) => {
            unreachable!("a closure or quantified type is not named")
        }
        // A typelib's declaration is named once, whatever its signatures
        Some(DeclNode::Class(_) | DeclNode::Alias(_) | DeclNode::Family(_)) | None => {
            tables.decl(decl).name.expect("a type declaration is named")
        }
    }
}

/// The span of the name of signature `sig` of a declaration, or where a closure
/// begins
fn sig_span(tables: &Tables<'_>, decl: DeclId, sig: usize) -> Span {
    match tables.decl(decl).surface() {
        Some(DeclNode::Closure(closure)) => closure.span,
        Some(DeclNode::Quantifier(quantifier)) => quantifier.span,
        _ => sig_name(tables, decl, sig).span,
    }
}

/// Where types are interpreted: a unit, and the binder group of a declaration
/// signature, if any
#[derive(Clone, Copy)]
struct Group<'g> {
    unit: UnitId,
    /// The declaration signature the group is of. A quantified type's is inside the
    /// group it is written in, whose binders are reached across it.
    key: Option<(DeclId, usize)>,
    binders: &'g [BinderRef],
    /// The group is too large to intern, so its binders stand for the dynamic type
    broken: bool,
    /// The signature whose channels function types take when they omit their own:
    /// the site's being interned
    ambient: Option<(DeclId, usize)>,
    /// Within a quantified type, the channels its function writes, which the
    /// function types written in it take when they omit their own
    channels: [Option<&'g TypeExpr>; 2],
}

struct Populate<'t, 'u> {
    tables: &'t Tables<'u>,
    db: &'t Database,
    groups: &'t FxHashMap<(DeclId, usize), Vec<BinderRef>>,
    broken: &'t FxHashSet<(DeclId, usize)>,
    diags: Vec<UnitDiag>,
    /// The spans already diagnosed, since a type may be interned more than once
    reported: FxHashSet<(UnitId, Span)>,
    /// Each binder default, interned in its declaration's group, or `None` while it is
    defaults: FxHashMap<BinderRef, Option<TypeId>>,
    /// The written channels being interned in place of a function type's own
    expanding: Vec<(DeclId, usize, usize)>,
    /// Within a rest binding's `@...` pattern, the packs it names so far. The
    /// pattern is interpreted in a group of its own, one item of each pack.
    pattern: Option<Vec<TypeId>>,
}

impl<'t, 'u> Populate<'t, 'u> {
    fn report(&mut self, unit: UnitId, info: impl Report + Send + 'static) {
        if self.reported.insert((unit, info.span())) {
            self.diags.push((unit, Diag::new(info)));
        }
    }

    fn scope(&self, key: Option<(DeclId, usize)>, unit: UnitId) -> Group<'t> {
        match key {
            Some(key) => Group {
                unit,
                key: Some(key),
                binders: &self.groups[&key],
                broken: self.broken.contains(&key),
                ambient: None,
                channels: [None; 2],
            },
            None => Group {
                unit,
                key: None,
                binders: &[],
                broken: false,
                ambient: None,
                channels: [None; 2],
            },
        }
    }

    /// A site's type, and `group` as its function types are interpreted in
    fn enter<'g>(&self, group: Group<'g>, site: SiteId) -> (Group<'g>, &'t TypeExpr) {
        let site = self.tables.site(site);
        let group = Group {
            ambient: site.ambient,
            ..group
        };
        (group, &site.ty)
    }

    /// Intern a site as `expected` in `group`
    fn site(&mut self, group: Group<'_>, site: SiteId, expected: Kind, depth: usize) -> TypeId {
        let (group, ty) = self.enter(group, site);
        self.intern(group, ty, expected, depth)
    }

    fn kind(&self, binder: BinderRef) -> Kind {
        self.tables
            .binder_kind(binder)
            .expect("every binder has a kind")
            .kind
    }

    fn unknown(&self, kind: Kind) -> TypeId {
        self.db.unknown_of(kind)
    }

    fn symbol(&self, unit: UnitId, name: impl Into<Symbol>) -> TypeId {
        let sym = self.db.intern_symbol(self.tables.name(unit, name));
        self.db.intern(Type::Literal(Literal::Sym(sym)))
    }

    /// The literal a constant of `unit` stands for
    fn literal(&self, unit: UnitId, value: &ConstLit) -> Literal {
        match value {
            ConstLit::Str(value) => Literal::Str(self.tables.str(unit, *value).into()),
            ConstLit::Int(value) => Literal::Int(*value),
            ConstLit::Bool(value) => Literal::Bool(*value),
            ConstLit::Nil => Literal::Nil,
            ConstLit::Sym(name) => {
                Literal::Sym(self.db.intern_symbol(self.tables.name(unit, *name)))
            }
        }
    }

    /// The type of a symbol key: `Unknown` when `Sym` is not designated, which
    /// [`super::signatures`] reports, so what that hides is a cascade
    fn sym(&self) -> TypeId {
        self.db
            .intrinsic(Intrinsic::Sym)
            .unwrap_or_else(|| self.db.unknown())
    }

    fn schema(&self, items: Vec<SchemaItem>) -> TypeId {
        self.db.intern(Type::Schema(items.into()))
    }

    fn item(multiplicity: Multiplicity, element: Element) -> SchemaItem {
        SchemaItem {
            multiplicity,
            element,
        }
    }

    /// A reference to a binder in `group`, or a group a quantified type's is inside,
    /// from outside a pattern's own group if one is being interned
    fn binder(&self, group: Group<'_>, binder: BinderRef) -> TypeId {
        let kind = self.kind(binder);
        let mut depth = usize::from(self.pattern.is_some());
        let mut key = group.key;
        let mut binders = group.binders;
        let mut broken = group.broken;
        loop {
            if broken {
                return self.unknown(kind);
            }
            if let Some(slot) = binders.iter().position(|found| *found == binder) {
                return self.db.intern(Type::Bound {
                    reference: BoundRef::new(depth, slot),
                    kind,
                });
            }
            let quantifier = key
                .filter(|&(decl, _)| self.tables.decl(decl).kind == DeclKind::Quantifier)
                .expect("a binder named outside the declarations lifted over it");
            // An empty group, as a case of a schema family may have, binds no depth
            depth += usize::from(!binders.is_empty());
            key = self.tables.decl(quantifier.0).outer;
            binders = key.map_or(&[][..], |key| &self.groups[&key]);
            broken = key.is_some_and(|key| self.broken.contains(&key));
        }
    }

    /// A `...` pattern, of a value and maybe a key, mapped over the packs it names,
    /// or the dynamic schema's inclusion if it names none or is inside another
    /// pattern, which kind checking diagnoses
    fn mapping(
        &mut self,
        group: Group<'_>,
        key: Option<&TypeExpr>,
        value: &TypeExpr,
        depth: usize,
    ) -> Element {
        let unknown = Element::Include(self.db.unknown_schema());
        if self.pattern.is_some() {
            return unknown;
        }
        let outer = self.pattern.replace(Vec::new());
        let key = key.map(|key| self.intern(group, key, Kind::Type, depth));
        let value = self.intern(group, value, Kind::Type, depth);
        let packs = std::mem::replace(&mut self.pattern, outer).expect("in a pattern");
        if packs.is_empty() || packs.len() > MAX_BINDERS {
            return unknown;
        }
        Element::Map(Mapping {
            packs: packs.into(),
            key,
            value,
        })
    }

    /// A rest's `@...` pattern, as the schema `{...P}`
    fn pattern(&mut self, group: Group<'_>, ty: &TypeExpr) -> TypeId {
        match self.mapping(group, None, ty, 0) {
            Element::Map(mapping) => self.db.mapped(mapping),
            _ => self.db.unknown_schema(),
        }
    }

    /// In a pattern, a reference to the current item of the pack a schema name
    /// stands for where a type is expected, as kind checking counts it
    fn pack(&mut self, group: Group<'_>, head: &Ref, span: Span, depth: usize) -> Option<TypeId> {
        let tables = self.tables;
        self.pattern.as_ref()?;
        let kind = match tables.linked(head.link)? {
            Referent::Binder(binder) => tables
                .binder_kind(*binder)
                .expect("every binder has a kind"),
            Referent::Decl(decl) => match tables.decl(*decl).kind {
                DeclKind::Alias | DeclKind::OpaqueAlias => {
                    tables.alias_kind(*decl).expect("every alias has a kind")
                }
                _ => return None,
            },
            _ => return None,
        };
        if kind.flexible || kind.kind != Kind::Schema {
            return None;
        }
        // The pack itself is interpreted outside the pattern's group
        let outer = self.pattern.take();
        let pack = self.reference(group, head, span, None, Kind::Schema, depth);
        self.pattern = outer;
        let packs = self.pattern.as_mut().expect("in a pattern");
        let slot = packs
            .iter()
            .position(|&found| found == pack)
            .unwrap_or_else(|| {
                packs.push(pack);
                packs.len() - 1
            });
        Some(self.db.intern(Type::Bound {
            reference: BoundRef::new(0, slot),
            kind: Kind::Type,
        }))
    }

    /// Intern a type expression as `expected`, or the dynamic type or schema when it
    /// is not one.
    fn intern(&mut self, group: Group<'_>, ty: &TypeExpr, expected: Kind, depth: usize) -> TypeId {
        let id = self.intern_node(group, ty, expected, depth);
        // Well-formedness checks these where they are written, in the group they are
        // written in, not where a def's channels are taken by a function type. A
        // pattern's interior is not checked.
        if let TypeExpr::App { interned, .. } | TypeExpr::Func { interned, .. } = ty
            && self.expanding.is_empty()
            && self.pattern.is_none()
        {
            interned.set(id);
        }
        id
    }

    fn intern_node(
        &mut self,
        group: Group<'_>,
        ty: &TypeExpr,
        expected: Kind,
        depth: usize,
    ) -> TypeId {
        if depth > MAX_TYPE_DEPTH {
            self.report(group.unit, TypeTooDeep(ty.span()));
            return self.unknown(expected);
        }
        let depth = depth + 1;
        match ty {
            TypeExpr::Group { ty, .. } => self.intern(group, ty, expected, depth),
            TypeExpr::Name(head) => self.reference(group, head, head.span, None, expected, depth),
            TypeExpr::App { base, args, .. } => match base.ungrouped() {
                TypeExpr::Name(head) => {
                    self.reference(group, head, ty.span(), Some(args), expected, depth)
                }
                _ => self.unknown(expected),
            },
            TypeExpr::Schema { params, .. } if expected == Kind::Schema => {
                let items = self.items(group, params, false, depth);
                self.schema(items)
            }
            TypeExpr::Tuple { params, .. } if expected == Kind::Type => {
                self.keyed_inclusions(group.unit, params);
                let items = self.items(group, params, true, depth);
                let tuple = Designated::Intrinsic(Intrinsic::Tuple);
                self.collection(tuple, self.schema(items))
            }
            TypeExpr::Pack { params, .. } if expected == Kind::Type => {
                let items = self.items(group, params, true, depth);
                self.collection(Designated::Pack, self.schema(items))
            }
            TypeExpr::Union { members, .. } if expected == Kind::Type => {
                let members: Vec<_> = members
                    .iter()
                    .map(|member| UnionMember::Type(self.intern(group, member, Kind::Type, depth)))
                    .collect();
                self.db.intern(Type::Union(members.into()))
            }
            TypeExpr::Func {
                params,
                input,
                output,
                ret,
                ..
            } if expected == Kind::Type => {
                let items = self.items(group, params, true, depth);
                let params = self.schema(items);
                let written = [input.is_some(), output.is_some()];
                let ambients = sig::func_channels(self.tables, group.ambient, written);
                let [input, output] =
                    [(0, input), (1, output)].map(|(index, written)| match written {
                        Some(implicit) => self.intern(group, implicit, Kind::Type, depth),
                        None => self.ambient(group, ambients[index], index, depth),
                    });
                let result = self.intern(group, ret, Kind::Type, depth);
                self.db.intern(Type::Function(Function {
                    params,
                    result,
                    input: Some(input),
                    output: Some(output),
                }))
            }
            TypeExpr::Quantified { decl, func, .. } if expected == Kind::Type => {
                self.quantified(group, *decl, func, depth)
            }
            TypeExpr::Const {
                value: Some(value), ..
            } if expected == Kind::Type => {
                let literal = self.literal(group.unit, value);
                self.db.intern(Type::Literal(literal))
            }
            _ => self.unknown(expected),
        }
    }

    /// A quantified function type, its function interpreted in its own group inside
    /// `group`
    fn quantified(
        &mut self,
        group: Group<'_>,
        decl: DeclId,
        func: &TypeExpr,
        depth: usize,
    ) -> TypeId {
        let key = (decl, 0);
        let channels = match func {
            TypeExpr::Func { input, output, .. } => [input.as_deref(), output.as_deref()],
            _ => [None; 2],
        };
        let inner = Group {
            unit: group.unit,
            key: Some(key),
            binders: &self.groups[&key],
            broken: self.broken.contains(&key),
            ambient: Some(key),
            channels,
        };
        let body = self.intern(inner, func, Kind::Type, depth);
        let (binders, _) = self.binders(key);
        let ty = self.db.intern(Type::Quantified {
            binders: binders.into(),
            body,
        });
        if self.expanding.is_empty()
            && self.pattern.is_none()
            && let Some(DeclNode::Quantifier(quantifier)) = self.tables.decl(decl).surface()
        {
            quantifier.interned.set(ty);
        }
        ty
    }

    /// A designated class applied to `arg` for its only binder, or `Unknown` if the
    /// class isn't checked
    fn collection(&self, role: Designated, arg: TypeId) -> TypeId {
        let Some(decl) = self.tables.designated_decl(role) else {
            return self.unknown(Kind::Type);
        };
        self.db.intern(Type::Apply {
            base: self.db.intern(Type::Decl(decl)),
            args: vec![Argument::Positional(arg)].into(),
            kind: Kind::Type,
        })
    }

    /// Report each item of a tuple form, parenthesized or `vertical`, that may admit
    /// keyed items. An inclusion never makes a `Pack` or dict, so what it includes
    /// can't change the form's meaning.
    fn keyed_inclusions(&mut self, unit: UnitId, params: &[TypeParam]) {
        for param in params {
            match param {
                TypeParam::Open(span) => {
                    self.report(
                        unit,
                        KeyedInclusion {
                            span: *span,
                            open: true,
                        },
                    );
                }
                TypeParam::Pos {
                    quant: Some(TypeQuant::Include),
                    ty,
                } if self.may_key(ty, &mut Vec::new()) => {
                    self.report(
                        unit,
                        KeyedInclusion {
                            span: ty.span(),
                            open: false,
                        },
                    );
                }
                _ => {}
            }
        }
    }

    /// Whether a schema of `unit` may admit keyed items. What it is when no
    /// declaration says, as for an external name, constrains nothing, so it may not.
    fn may_key(&self, ty: &TypeExpr, aliases: &mut Vec<DeclId>) -> bool {
        let tables = self.tables;
        match ty {
            TypeExpr::Group { ty, .. } => self.may_key(ty, aliases),
            // An application's arguments only fill the alias's binders
            TypeExpr::App { base, .. } => self.may_key(base, aliases),
            TypeExpr::Schema { params, .. } => params.iter().any(|param| match param {
                TypeParam::Key { .. } | TypeParam::AnyKey(..) | TypeParam::Open(_) => true,
                TypeParam::Pos {
                    quant: Some(TypeQuant::Include),
                    ty,
                } => self.may_key(ty, aliases),
                TypeParam::Pos { .. } | TypeParam::AnyPos(_) => false,
            }),
            TypeExpr::Name(head) => match tables.linked(head.link) {
                Some(&Referent::Decl(decl)) => {
                    let Some(DeclNode::Alias(alias)) = tables.decl(decl).surface() else {
                        return false;
                    };
                    let Some(body) = alias.body.filter(|_| !aliases.contains(&decl)) else {
                        return false;
                    };
                    aliases.push(decl);
                    let may = self.may_key(tables.site_ty(body), aliases);
                    aliases.pop();
                    may
                }
                Some(&Referent::Binder(binder)) => {
                    let written = &tables.binders(binder.decl, binder.sig)[binder.slot];
                    // A bound of a variadic binder may bound each item instead
                    let bound = written
                        .bound
                        .map(|bound| tables.site_ty(bound))
                        .filter(|bound| tables.kind_of(bound) == Some(Kind::Schema));
                    match (written.kind, bound) {
                        (BinderKind::Rest(RestKind::Pos), _) => false,
                        (BinderKind::Rest(RestKind::Key), _) => true,
                        (_, Some(bound)) => self.may_key(bound, aliases),
                        (_, None) => true,
                    }
                }
                _ => false,
            },
            _ => false,
        }
    }

    /// The ambient channel a function type without its own takes
    fn ambient(
        &mut self,
        group: Group<'_>,
        ambient: Ambient,
        index: usize,
        depth: usize,
    ) -> TypeId {
        match ambient {
            Ambient::Implicit(binder) => self.binder(group, binder),
            // A quantified type's written channel is in the group being interned
            Ambient::Of(decl, sig) if self.tables.decl(decl).kind == DeclKind::Quantifier => {
                let Some(implicit) = group.channels[index] else {
                    return self.db.unknown();
                };
                if self.expanding.contains(&(decl, sig, index)) {
                    return self.db.unknown();
                }
                self.expanding.push((decl, sig, index));
                let ty = self.intern(group, implicit, Kind::Type, depth);
                self.expanding.pop();
                ty
            }
            Ambient::Of(decl, sig) => {
                let func = sig::function(self.tables, decl, sig);
                let Some(implicit) = [func.input, func.output][index] else {
                    return self.db.unknown();
                };
                // A channel containing a function type that takes that channel would
                // be infinite
                if self.expanding.contains(&(decl, sig, index)) {
                    return self.db.unknown();
                }
                self.expanding.push((decl, sig, index));
                let owner = Group {
                    unit: self.tables.decl(decl).unit,
                    ..group
                };
                let ty = self.site(owner, implicit, Kind::Type, depth);
                self.expanding.pop();
                ty
            }
            Ambient::Value => self.db.top(),
            Ambient::Written => self.db.unknown(),
        }
    }

    /// The items of a schema or parenthesized list. The delimiter decides the
    /// keys of `**V`, `**` and `...`: any key in a schema's braces, but only a
    /// symbol in parentheses (function parameters, tuple and `Pack` types).
    fn items(
        &mut self,
        group: Group<'_>,
        params: &[TypeParam],
        parenthesized: bool,
        depth: usize,
    ) -> Vec<SchemaItem> {
        let top = self.db.top();
        let any = match parenthesized {
            true => self.sym(),
            false => top,
        };
        let mut items = Vec::new();
        let multiplicity = |quant| match quant {
            None | Some(TypeQuant::Include) => Multiplicity::Required,
            Some(TypeQuant::Opt) => Multiplicity::Optional,
            Some(TypeQuant::Star) => Multiplicity::Repeated,
        };
        for param in params {
            match param {
                // A type is included as a pattern mapped over the packs it names,
                // and otherwise only a schema's items are, as kind checking requires
                TypeParam::Pos {
                    quant: Some(TypeQuant::Include),
                    ty,
                } => {
                    let element = match self.tables.kind_of(ty) {
                        Some(Kind::Type) => self.mapping(group, None, ty, depth),
                        _ => Element::Include(self.intern(group, ty, Kind::Schema, depth)),
                    };
                    items.push(Self::item(Multiplicity::Required, element));
                }
                // Only a type key may be mapped, as parsing requires
                TypeParam::Key {
                    quant: Some(TypeQuant::Include),
                    key,
                    ty,
                    mapping,
                } => {
                    let element = match key {
                        TypeKey::Type(key) => self.mapping(group, Some(key), ty, depth),
                        TypeKey::Sym(_) => Element::Include(self.db.unknown_schema()),
                    };
                    if let Element::Map(ref found) = element
                        && self.expanding.is_empty()
                    {
                        mapping.set(self.db.mapped(found.clone()));
                    }
                    items.push(Self::item(Multiplicity::Required, element));
                }
                TypeParam::Pos { quant, ty } => {
                    let ty = self.intern(group, ty, Kind::Type, depth);
                    items.push(Self::item(multiplicity(*quant), Element::Positional(ty)));
                }
                TypeParam::Key { quant, key, ty, .. } => {
                    let key = match key {
                        TypeKey::Sym(name) => self.symbol(group.unit, *name),
                        TypeKey::Type(key) => self.intern(group, key, Kind::Type, depth),
                    };
                    let value = self.intern(group, ty, Kind::Type, depth);
                    items.push(Self::item(
                        multiplicity(*quant),
                        Element::Keyed { key, value },
                    ));
                }
                TypeParam::AnyPos(_) => {
                    items.push(Self::item(Multiplicity::Repeated, Element::Positional(top)));
                }
                TypeParam::AnyKey(_, Some(ty)) => {
                    let value = self.intern(group, ty, Kind::Type, depth);
                    items.push(Self::item(
                        Multiplicity::Repeated,
                        Element::Keyed { key: any, value },
                    ));
                }
                TypeParam::AnyKey(_, None) => {
                    items.push(Self::item(
                        Multiplicity::Repeated,
                        Element::Keyed {
                            key: any,
                            value: top,
                        },
                    ));
                }
                TypeParam::Open(_) => {
                    items.push(Self::item(Multiplicity::Repeated, Element::Positional(top)));
                    items.push(Self::item(
                        Multiplicity::Repeated,
                        Element::Keyed {
                            key: any,
                            value: top,
                        },
                    ));
                }
            }
        }
        items
    }

    /// A name, spanning `span`, with the type arguments applied to it if any
    #[allow(clippy::too_many_arguments)]
    fn reference(
        &mut self,
        group: Group<'_>,
        head: &Ref,
        span: Span,
        args: Option<&[TypeParam]>,
        expected: Kind,
        depth: usize,
    ) -> TypeId {
        if expected == Kind::Type
            && args.is_none()
            && let Some(item) = self.pack(group, head, span, depth)
        {
            return item;
        }
        let tables = self.tables;
        let referent = tables.linked(head.link);
        match referent {
            // A binder takes no arguments, which is already diagnosed
            Some(&Referent::Binder(binder)) if args.is_none() && self.kind(binder) == expected => {
                self.binder(group, binder)
            }
            Some(&Referent::Decl(decl)) => {
                let result = match tables.decl(decl).kind {
                    DeclKind::Class | DeclKind::Protocol => Kind::Type,
                    DeclKind::Alias | DeclKind::OpaqueAlias => {
                        tables
                            .alias_kind(decl)
                            .expect("every alias has a kind")
                            .kind
                    }
                    DeclKind::Function
                    | DeclKind::Closure
                    | DeclKind::Quantifier
                    | DeclKind::Annotation => {
                        return self.unknown(expected);
                    }
                };
                if result != expected || self.broken.contains(&(decl, 0)) || group.broken {
                    return self.unknown(expected);
                }
                match (tables.designated.get(&decl), args) {
                    (Some(Designated::Value), None) => return self.db.top(),
                    (Some(Designated::Never), None) => return self.db.bottom(),
                    (Some(Designated::Unknown), None) => return self.db.unknown(),
                    _ => {}
                }
                self.apply(group, decl, args, (head, span), depth)
            }
            _ => self.unknown(expected),
        }
    }

    /// A type declaration applied to type arguments, or named without any, by the
    /// name it is written with and the span of the whole
    fn apply(
        &mut self,
        group: Group<'_>,
        decl: DeclId,
        args: Option<&[TypeParam]>,
        (head, span): (&Ref, Span),
        depth: usize,
    ) -> TypeId {
        let tables = self.tables;
        let result = match tables.decl(decl).kind {
            DeclKind::Class | DeclKind::Protocol => Kind::Type,
            _ => {
                tables
                    .alias_kind(decl)
                    .expect("every alias has a kind")
                    .kind
            }
        };
        let base = self.db.intern(Type::Decl(decl));
        let full: Vec<_> = tables
            .lifted(decl)
            .expect("every declaration is lifted")
            .iter()
            .map(|binder| self.binder(group, binder))
            .collect();
        let written = tables.written_binders(decl, 0);
        let binder = |slot| BinderRef { decl, sig: 0, slot };
        let application = |db: &Database, full: Vec<Argument>| match full.is_empty() {
            true => base,
            false => db.intern(Type::Apply {
                base,
                args: full.into(),
                kind: result,
            }),
        };
        let positional = |full: Vec<TypeId>| full.into_iter().map(Argument::Positional).collect();

        if written.len() == 0 {
            // Arguments to what takes none are already diagnosed
            if args.is_some_and(|args| !args.is_empty()) {
                return self.unknown(result);
            }
            return application(self.db, positional(full));
        }
        let args = match args {
            Some(args) => args,
            None => {
                if written
                    .clone()
                    .any(|written| !written.default && !matches!(written.kind, BinderKind::Rest(_)))
                {
                    let name = tables.quote(group.unit, *head);
                    self.report(group.unit, BareGeneric { span, name });
                    return self.unknown(result);
                }
                &[]
            }
        };
        let fills = tables.fill(group.unit, decl, args);
        // An item where a schema's shorthand is expected, or an inclusion where a
        // schema is required, is already diagnosed, and leaves the type unknown
        if fills
            .iter()
            .any(|fill| matches!(fill, super::Fill::Unfit | super::Fill::Included(_)))
        {
            return self.unknown(result);
        }

        // Where the arguments after an expansion go is not known until its pack is,
        // so they stay as written
        if fills
            .iter()
            .any(|fill| matches!(fill, super::Fill::Unknown | super::Fill::Expand(None)))
        {
            let mut out = positional(full);
            for arg in args {
                let kind_of = |ty: &TypeExpr| tables.kind_of(ty).unwrap_or(Kind::Type);
                out.push(match arg {
                    TypeParam::Pos { quant: None, ty } => {
                        Argument::Positional(self.intern(group, ty, kind_of(ty), depth))
                    }
                    TypeParam::Key {
                        quant: None,
                        key: TypeKey::Sym(name),
                        ty,
                        ..
                    } => Argument::Keyword(
                        self.db.intern_symbol(tables.name(group.unit, *name)),
                        self.intern(group, ty, kind_of(ty), depth),
                    ),
                    _ => {
                        let items = self.items(group, slice::from_ref(arg), true, depth);
                        Argument::Expand(match &items[..] {
                            [
                                SchemaItem {
                                    multiplicity: Multiplicity::Required,
                                    element: Element::Include(schema),
                                },
                            ] => *schema,
                            _ => self.schema(items),
                        })
                    }
                });
            }
            return application(self.db, out);
        }

        let count = written.len();
        let mut given: Vec<Option<TypeId>> = vec![None; count];
        let mut items: Vec<Option<Vec<SchemaItem>>> = vec![None; count];
        // `Foo[T]` for `Foo[{*T}]`, or `Foo[K, V]` for `Foo[{*(K): V}]`
        let mut shorthand = Vec::new();
        let short = tables.shorthand(decl);
        for (arg, fill) in args.iter().zip(fills) {
            match fill {
                super::Fill::Binder(slot) => {
                    let ty = arg.plain().expect("only a plain argument fills a binder");
                    given[slot] = Some(self.intern(group, ty, self.kind(binder(slot)), depth));
                }
                super::Fill::Item(slot) => {
                    if let (TypeParam::Pos { quant: None, ty }, Some(_)) = (arg, short) {
                        shorthand.push(self.intern(group, ty, Kind::Type, depth));
                        items[slot].get_or_insert_default();
                        continue;
                    }
                    let item = self.items(group, slice::from_ref(arg), true, depth);
                    items[slot].get_or_insert_default().extend(item);
                }
                super::Fill::Expand(Some(slot)) => {
                    let more = self.items(group, slice::from_ref(arg), true, depth);
                    items[slot].get_or_insert_default().extend(more);
                }
                // Already diagnosed
                super::Fill::Excess | super::Fill::UnknownKeyword => {}
                super::Fill::Unfit | super::Fill::Included(_) => unreachable!(),
                super::Fill::Unknown | super::Fill::Expand(None) => unreachable!(),
            }
        }
        let short = short.unwrap_or(0);
        match shorthand[..] {
            [] => {}
            [ty] => items[short].get_or_insert_default().insert(
                0,
                Self::item(Multiplicity::Repeated, Element::Positional(ty)),
            ),
            [key, value, ..] => items[short].get_or_insert_default().insert(
                0,
                Self::item(Multiplicity::Repeated, Element::Keyed { key, value }),
            ),
        }

        self.complete(group, decl, full, given, items, span)
    }

    /// Complete an application of a type declaration from the arguments given for
    /// its binders, after those it is lifted over. Omitted arguments take defaults,
    /// which see the arguments before them.
    fn complete(
        &mut self,
        group: Group<'_>,
        decl: DeclId,
        mut full: Vec<TypeId>,
        given: Vec<Option<TypeId>>,
        mut items: Vec<Option<Vec<SchemaItem>>>,
        span: Span,
    ) -> TypeId {
        let tables = self.tables;
        let result = match tables.decl(decl).kind {
            DeclKind::Class | DeclKind::Protocol => Kind::Type,
            _ => {
                tables
                    .alias_kind(decl)
                    .expect("every alias has a kind")
                    .kind
            }
        };
        let written: Vec<_> = tables.written_binders(decl, 0).collect();
        let count = written.len();
        let binder = |slot| BinderRef { decl, sig: 0, slot };
        let lifted = full.len();
        let mut placeholder = full.clone();
        placeholder.extend((0..count).map(|slot| self.unknown(self.kind(binder(slot)))));
        let mut missing = Vec::new();
        for slot in 0..count {
            let kind = self.kind(binder(slot));
            let ty = if let Some(ty) = given[slot] {
                ty
            } else if let Some(items) = items[slot].take() {
                // A lone expansion of a schema fills the pack with it as is, so
                // `Foo[...S]` is `Foo` applied to `S` rather than to `{...S}`
                match items[..] {
                    [
                        SchemaItem {
                            element: Element::Include(schema),
                            ..
                        },
                    ] => schema,
                    _ => self.schema(items),
                }
            } else if let Some(default) = self.default(binder(slot)) {
                self.db.substitute(default, &placeholder)
            } else if let BinderKind::Rest(_) = written[slot].kind {
                self.schema(Vec::new())
            } else {
                missing.push(slot);
                self.unknown(kind)
            };
            placeholder[lifted + slot] = ty;
            full.push(ty);
        }
        if !missing.is_empty() {
            let owner = tables.decl(decl).unit;
            let mut names = missing
                .iter()
                .take(3)
                .map(|&slot| format!("`{}`", tables.str(owner, written[slot].name)))
                .collect::<Vec<_>>()
                .join(", ");
            if missing.len() > 3 {
                let _ = write!(names, ", and {} more", missing.len() - 3);
            }
            self.report(group.unit, MissingTypeArgs { span, names });
        }
        let base = self.db.intern(Type::Decl(decl));
        if full.is_empty() {
            return base;
        }
        let args: Vec<_> = full.into_iter().map(Argument::Positional).collect();
        self.db.intern(Type::Apply {
            base,
            args: args.into(),
            kind: result,
        })
    }

    /// The body of a pipe placeholder: its nominee applied to the placeholder's
    /// binders in order, or `Unknown` without one
    fn pipe(&mut self, group: Group<'_>, placeholder: DeclId) -> TypeId {
        let Some(nominee) = self.tables.nominated[&placeholder] else {
            return self.unknown(Kind::Type);
        };
        let mut given = vec![None; self.tables.binder_count(nominee, 0)];
        for (slot, filled) in sig::positional(self.tables, nominee)
            .into_iter()
            .enumerate()
            .take(self.tables.binder_count(placeholder, 0))
        {
            let binder = BinderRef {
                decl: placeholder,
                sig: 0,
                slot,
            };
            given[filled] = Some(self.binder(group, binder));
        }
        let items = vec![None; given.len()];
        let span = self
            .tables
            .decl(placeholder)
            .name_span()
            .expect("a designated declaration is named");
        self.complete(group, nominee, Vec::new(), given, items, span)
    }

    /// A binder's default, interned in its declaration's group
    fn default(&mut self, binder: BinderRef) -> Option<TypeId> {
        let tables = self.tables;
        // A typelib's binder's default is installed with its declaration, after
        // the binders it is lifted over
        if !tables.decl(binder.decl).is_sourced() {
            let decl = (tables.sig_decl((binder.decl, binder.sig))).unwrap_or(binder.decl);
            let Type::Quantified { binders, .. } = self.db.ty(self.db.declaration(decl).ty) else {
                return None;
            };
            let lifted = tables.lifted(binder.decl).map_or(0, |lifted| lifted.len());
            return binders.get(lifted + binder.slot)?.default;
        }
        let written = &tables.binders(binder.decl, binder.sig)[binder.slot];
        let default = written.default?;
        match self.defaults.get(&binder) {
            Some(Some(ty)) => return Some(*ty),
            // A default that refers to its own binder through an application, such
            // as `:Rest @ Foo[S] = Foo[S]`, whose omitted `Rest` is this default
            // again. Tying the knot is #1756; until then, it is an error.
            Some(None) => {
                let unit = tables.decl(binder.decl).unit;
                let span = tables.site(default).ty.span();
                let name = tables.name(unit, written.name).to_owned();
                self.report(unit, CyclicDefault { span, name });
                return Some(self.unknown(self.kind(binder)));
            }
            None => {}
        }
        self.defaults.insert(binder, None);
        let unit = tables.decl(binder.decl).unit;
        let group = self.scope(Some((binder.decl, binder.sig)), unit);
        let pattern = self.pattern.take();
        let ty = self.site(group, default, self.kind(binder), 0);
        self.pattern = pattern;
        self.defaults.insert(binder, Some(ty));
        Some(ty)
    }

    /// A binder's bound. A variadic binder's bound may bound each item rather than
    /// the whole pack.
    fn bound(&mut self, group: Group<'_>, binder: BinderRef, site: SiteId) -> TypeId {
        let (group, ty) = self.enter(group, site);
        let kind = self.kind(binder);
        let written = &self.tables.binders(binder.decl, binder.sig)[binder.slot];
        let unit = self.tables.decl(binder.decl).unit;
        let group = Group { unit, ..group };
        match written.kind {
            BinderKind::Rest(rest) if self.tables.kind_of(ty) != Some(Kind::Schema) => {
                let item = self.intern(group, ty, Kind::Type, 0);
                let items = rest_items(rest, item, self.sym());
                self.schema(items)
            }
            _ => self.intern(group, ty, kind, 0),
        }
    }

    /// The binders of a declaration signature's group, and their metadata
    fn binders(&mut self, key: (DeclId, usize)) -> (Vec<Binder>, Vec<BinderSource>) {
        let tables = self.tables;
        if self.broken.contains(&key) {
            return (Vec::new(), Vec::new());
        }
        let unit = tables.decl(key.0).unit;
        let group = self.scope(Some(key), unit);
        let mut binders = Vec::new();
        let mut sources = Vec::new();
        for &binder in group.binders {
            let owner = tables.decl(binder.decl).unit;
            let span = |span| UnitSpan { unit: owner, span };
            let kind = self.kind(binder);
            let written = tables.binders(binder.decl, binder.sig).get(binder.slot);
            let origin = match written {
                _ if binder.decl != key.0 => BinderOrigin::Lifted,
                Some(_) => BinderOrigin::Written,
                None => BinderOrigin::Implicit,
            };
            let (name, name_span, binding) = match written {
                Some(written) => {
                    let name = self.db.intern_symbol(tables.name(owner, written.name));
                    // A lifted binder keeps its binding, so a rest binder keeps its
                    // shape as a bound; it is still always passed positionally
                    let binding = match written.kind {
                        BinderKind::Pos => Binding::Positional,
                        BinderKind::Key => Binding::Keyword(name),
                        BinderKind::Rest(kind) => Binding::Rest(match kind {
                            RestKind::Mixed => Rest::All,
                            RestKind::Pos => Rest::Positional,
                            RestKind::Key => Rest::Keyed,
                        }),
                    };
                    (name, written.name.span, binding)
                }
                None => {
                    let sigil = match sig::channels(tables, binder.decl, binder.sig)[0] {
                        Ambient::Implicit(input) if input == binder => "<",
                        _ => ">",
                    };
                    (
                        self.db.intern_symbol(sigil),
                        sig_span(tables, binder.decl, binder.sig),
                        Binding::Implicit,
                    )
                }
            };
            let bound = match written {
                Some(written) => written.bound.map(|bound| self.bound(group, binder, bound)),
                // An omitted channel is unbounded; the body sees it by its unit's
                // mode
                None => None,
            };
            // A lifted binder is always passed, so it needs no default
            let default = match origin {
                BinderOrigin::Written => self.default(binder),
                _ => None,
            };
            let variance = match origin {
                BinderOrigin::Lifted => tables
                    .captured(key.0, binder)
                    .unwrap_or(Variance::Invariant),
                _ => tables
                    .variance(binder)
                    .expect("every binder has a variance"),
            };
            binders.push(Binder {
                kind,
                binding,
                bound,
                default,
                variance,
            });
            sources.push(BinderSource {
                name,
                span: span(name_span),
                bound: written
                    .and_then(|written| written.bound)
                    .filter(|_| origin == BinderOrigin::Written)
                    .map(|bound| span(tables.site_ty(bound).span())),
                default: written
                    .and_then(|written| written.default)
                    .filter(|_| origin == BinderOrigin::Written)
                    .map(|default| span(tables.site_ty(default).span())),
                origin,
            });
        }
        (binders, sources)
    }

    /// Close a body over a declaration signature's group
    fn declaration(
        &mut self,
        key: (DeclId, usize),
        kind: DeclKind,
        result_kind: Kind,
        body: TypeId,
    ) -> Declaration {
        let tables = self.tables;
        let decl = tables.decl(key.0);
        let (binders, sources) = self.binders(key);
        let name = decl.name.map(|_| {
            self.db
                .intern_symbol(tables.name(decl.unit, sig_name(tables, key.0, key.1)))
        });
        Declaration {
            source: DeclSource {
                kind,
                result_kind,
                name,
                span: UnitSpan {
                    unit: decl.unit,
                    span: sig_span(tables, key.0, key.1),
                },
                is_abstract: false,
                is_exhaustive: false,
                is_final: false,
                is_mixable: false,
                heirs: Heirs::default(),
                decorated: false,
            },
            ty: self.db.intern(Type::Quantified {
                binders: binders.into(),
                body,
            }),
            binders: sources.into(),
            supertypes: Default::default(),
            members: Default::default(),
            cases: Default::default(),
        }
    }

    /// A case of a family, closed over the family's binders and then its own. A
    /// binder nothing constrains when the case is matched is bottom.
    fn case(&mut self, family: DeclId, case: &surface::Case) -> Case {
        let tables = self.tables;
        let unit = tables.decl(family).unit;
        let bottom = self.db.bottom();
        let unconstrained = |binders: Vec<Binder>| -> Vec<Binder> {
            binders
                .into_iter()
                .map(|binder| Binder {
                    default: match binder.kind {
                        Kind::Type => Some(bottom),
                        Kind::Schema => None,
                    },
                    ..binder
                })
                .collect()
        };
        let (outer, _) = self.binders((family, 0));
        let outer = unconstrained(outer);
        let key = (case.quantifier, 0);
        let group = self.scope(Some(key), unit);
        let (inner, _) = self.binders(key);
        let inner = unconstrained(inner);
        let body = self.site(group, case.body, Kind::Schema, 0);
        let result = match case.result {
            Some(result) => self.site(group, result, Kind::Schema, 0),
            // The family applied to its own binders, which are a group outside the
            // case's. A family without binders is the family itself.
            None if outer.is_empty() => self.db.intern(Type::Decl(family)),
            None => {
                let depth = usize::from(!inner.is_empty());
                let args = outer
                    .iter()
                    .enumerate()
                    .map(|(slot, binder)| {
                        let ty = self.db.intern(Type::Bound {
                            reference: BoundRef::new(depth, slot),
                            kind: binder.kind,
                        });
                        match binder.binding {
                            Binding::Keyword(name) => Argument::Keyword(name, ty),
                            Binding::Rest(_) => Argument::Expand(ty),
                            Binding::Positional | Binding::Implicit => Argument::Positional(ty),
                        }
                    })
                    .collect();
                self.db.intern(Type::Apply {
                    base: self.db.intern(Type::Decl(family)),
                    args,
                    kind: Kind::Schema,
                })
            }
        };
        // An empty group binds no depth, so the family's is then the nearest
        let own = |ty: TypeId| match inner.is_empty() {
            true => ty,
            false => self.db.intern(Type::Quantified {
                binders: inner.iter().cloned().collect(),
                body: ty,
            }),
        };
        // Its sites are checked under its binders, as a quantified type's are
        if let Some(DeclNode::Quantifier(quantifier)) = tables.decl(case.quantifier).surface()
            && !inner.is_empty()
        {
            quantifier.interned.set(own(body));
        }
        Case {
            body: self.db.merge_groups(&outer, own(body)),
            result: self.db.merge_groups(&outer, own(result)),
            discriminants: Default::default(),
        }
    }

    fn decl(&mut self, id: DeclId, out: &mut Vec<(DeclId, Declaration)>) {
        let tables = self.tables;
        let decl = tables.decl(id);
        let group = self.scope(Some((id, 0)), decl.unit);
        match tables.surface(id) {
            DeclNode::Class(class) => {
                let body = self.db.intern(Type::Decl(id));
                let mut declaration = self.declaration((id, 0), decl.kind, Kind::Type, body);
                declaration.source.is_abstract =
                    sig::decorated(tables, class, Designated::Abstract);
                declaration.source.is_exhaustive =
                    sig::decorated(tables, class, Designated::Exhaustive);
                declaration.source.is_final = sig::decorated(tables, class, Designated::Final);
                declaration.source.is_mixable = sig::decorated(tables, class, Designated::Mixable);
                declaration.source.heirs = sig::heirs(tables, class);
                declaration.source.decorated = sig::replaced(tables, id);
                let mut supertypes = Vec::new();
                for super_ref in &class.supers {
                    let span = super_ref.head.span;
                    let args = (!super_ref.args.is_empty()).then_some(&super_ref.args[..]);
                    let ty = match tables.linked(super_ref.head.link) {
                        Some(Referent::Decl(_)) => {
                            self.reference(group, &super_ref.head, span, args, Kind::Type, 0)
                        }
                        // A supertype that failed to resolve, such as one from a
                        // missing module, recovers as unknown
                        Some(Referent::Error) => {
                            let ty = self.db.unknown();
                            super_ref.interned.set(ty);
                            let runtime = decl.kind == DeclKind::Class && !super_ref.type_only;
                            supertypes.push(Supertype { ty, runtime });
                            continue;
                        }
                        _ => continue,
                    };
                    super_ref.interned.set(ty);
                    // Every type is a subtype of top, and an erroneous supertype is
                    // already diagnosed
                    if ty != self.db.top() && ty != self.db.unknown() {
                        // A protocol's supertypes are all claims
                        let runtime = decl.kind == DeclKind::Class && !super_ref.type_only;
                        supertypes.push(Supertype { ty, runtime });
                    }
                }
                declaration.supertypes = supertypes.into();
                declaration.members = self.members(id, group, class).into();
                out.push((id, declaration));
            }
            DeclNode::Alias(alias) => {
                let kind = tables.alias_kind(id).expect("every alias has a kind").kind;
                let body = match alias.body {
                    None if tables.nominated.contains_key(&id) => self.pipe(group, id),
                    None => self.db.intern(Type::Decl(id)),
                    // An alias on or reaching a cycle, already diagnosed
                    Some(_) if tables.alias(id) == Some(&Head::Error) => self.unknown(kind),
                    Some(body) => self.site(group, body, kind, 0),
                };
                // A pipe placeholder is transparent, standing for its nominee
                let decl_kind = match tables.nominated.contains_key(&id) {
                    true => DeclKind::Alias,
                    false => decl.kind,
                };
                out.push((id, self.declaration((id, 0), decl_kind, kind, body)));
            }
            DeclNode::Family(family) => {
                let body = self.db.intern(Type::Decl(id));
                let mut declaration = self.declaration((id, 0), decl.kind, Kind::Schema, body);
                declaration.cases = family
                    .cases
                    .iter()
                    .map(|case| self.case(id, case))
                    .collect();
                out.push((id, declaration));
            }
            DeclNode::Defs(_) | DeclNode::Methods(_) => {
                for sig in 0..tables.sig_count(id) {
                    let group = self.scope(Some((id, sig)), decl.unit);
                    let completed = tables
                        .sig(id, sig)
                        .expect("every def and method has a signature");
                    let func = sig::function(tables, id, sig);
                    let params = self.params(id, group, func, &completed.params);
                    let [input, output] = [
                        (0, completed.input, func.input),
                        (1, completed.output, func.output),
                    ]
                    .map(|(index, ambient, written)| {
                        match (ambient, written) {
                            (Ambient::Written, Some(implicit)) => {
                                self.site(group, implicit, Kind::Type, 0)
                            }
                            (ambient, _) => self.ambient(group, ambient, index, 0),
                        }
                    });
                    let result = self.slot(id, group, &completed.ret);
                    let body = self.db.intern(Type::Function(Function {
                        params,
                        result,
                        input: Some(input),
                        output: Some(output),
                    }));
                    let mut declaration =
                        self.declaration((id, sig), DeclKind::Function, Kind::Type, body);
                    // Member lookup reads the declaration of a method's first
                    // signature, which shares its implementation's form
                    declaration.source.decorated = match tables.surface(id) {
                        DeclNode::Methods(methods) => {
                            let primary = methods
                                .iter()
                                .find(|method| !method.overload)
                                .unwrap_or(&methods[0]);
                            declaration.source.is_abstract = sig::abstract_method(tables, primary);
                            sig::method_form(tables, primary).decorated()
                        }
                        _ => sig::replaced(tables, id),
                    };
                    let declared = tables
                        .sig_decl((id, sig))
                        .expect("every signature is declared");
                    out.push((declared, declaration));
                }
            }
            // A quantified type is interpreted where it is written, so its own
            // declaration only stands for it
            DeclNode::Quantifier(quantifier) => out.push((
                id,
                Declaration {
                    source: DeclSource {
                        kind: DeclKind::Quantifier,
                        result_kind: Kind::Type,
                        name: None,
                        span: UnitSpan {
                            unit: decl.unit,
                            span: quantifier.span,
                        },
                        is_abstract: false,
                        is_exhaustive: false,
                        is_final: false,
                        is_mixable: false,
                        heirs: Heirs::default(),
                        decorated: false,
                    },
                    ty: self.db.unknown(),
                    binders: Default::default(),
                    supertypes: Default::default(),
                    members: Default::default(),
                    cases: Default::default(),
                },
            )),
            DeclNode::Closure(closure) => {
                let func = &closure.sig;
                let params = sig::params(tables, func, None);
                let params = self.params(id, group, func, &params);
                // An omitted channel is its implicit binder, which each use fills
                let channels = sig::channels(tables, id, 0);
                let [input, output] = [0, 1].map(|index| match [func.input, func.output][index] {
                    Some(written) => self.site(group, written, Kind::Type, 0),
                    None => self.ambient(group, channels[index], index, 0),
                });
                let result = match func.ret {
                    Some(written) => self.site(group, written, Kind::Type, 0),
                    None => self.db.unknown(),
                };
                let body = self.db.intern(Type::Function(Function {
                    params,
                    result,
                    input: Some(input),
                    output: Some(output),
                }));
                out.push((
                    id,
                    self.declaration((id, 0), DeclKind::Closure, Kind::Type, body),
                ));
            }
        }
    }

    /// The type of a parameter, a return type, or a field
    fn slot(&mut self, id: DeclId, group: Group<'_>, slot: &Slot) -> TypeId {
        match *slot {
            Slot::Annot(ty) => self.site(group, ty, Kind::Type, 0),
            Slot::Unknown => self.db.unknown(),
            Slot::Nil => self.db.intern(Type::Literal(Literal::Nil)),
            Slot::SelfType => self
                .own_instance(id, group)
                .unwrap_or_else(|| self.db.unknown()),
            // Without `std`, there is no `Type` to apply
            Slot::ObjectType => {
                let instance = self.own_instance(id, group);
                match (instance, self.db.intrinsic(Intrinsic::Type)) {
                    (Some(instance), Some(base)) if instance != self.db.top() => {
                        self.db.intern(Type::Apply {
                            base,
                            args: vec![Argument::Positional(instance)].into(),
                            kind: Kind::Type,
                        })
                    }
                    _ => self.db.unknown(),
                }
            }
        }
    }

    /// A method's class, applied to its own binders, which lead the method's group;
    /// `None` if either is broken
    fn own_instance(&self, id: DeclId, group: Group<'_>) -> Option<TypeId> {
        let (class, _) = self.tables.decl(id).outer.expect("a method is in a class");
        if group.broken || self.broken.contains(&(class, 0)) {
            return None;
        }
        // Every value is a `Value`'s receiver
        if self.tables.designated.get(&class) == Some(&Designated::Value) {
            return Some(self.db.top());
        }
        let count = self.groups[&(class, 0)].len();
        let base = self.db.intern(Type::Decl(class));
        if count == 0 {
            return Some(base);
        }
        let args: Vec<_> = group.binders[..count]
            .iter()
            .map(|&binder| Argument::Positional(self.binder(group, binder)))
            .collect();
        Some(self.db.intern(Type::Apply {
            base,
            args: args.into(),
            kind: Kind::Type,
        }))
    }

    /// The parameter schema of a def, method or closure
    fn params(
        &mut self,
        id: DeclId,
        group: Group<'_>,
        func: &Signature,
        tys: &[ParamTy],
    ) -> TypeId {
        let sym = self.sym();
        let mut items = Vec::new();
        for (param, ty) in func.params.iter().zip(tys) {
            let multiplicity = match (&param.kind, param.default) {
                (ParamKind::Rest { .. }, _) => Multiplicity::Repeated,
                (_, true) => Multiplicity::Optional,
                (_, false) => Multiplicity::Required,
            };
            match (&param.kind, ty) {
                (ParamKind::Pos, ParamTy::Single(slot)) => {
                    let ty = self.slot(id, group, slot);
                    items.push(Self::item(multiplicity, Element::Positional(ty)));
                }
                (ParamKind::Key { key }, ParamTy::Single(slot)) => {
                    let key = self.symbol(group.unit, *key);
                    let value = self.slot(id, group, slot);
                    items.push(Self::item(multiplicity, Element::Keyed { key, value }));
                }
                (ParamKind::ConstKey { key }, ParamTy::Single(slot)) => {
                    let key = match key {
                        Some(key) => {
                            let literal = self.literal(group.unit, key);
                            self.db.intern(Type::Literal(literal))
                        }
                        None => self.db.unknown(),
                    };
                    let value = self.slot(id, group, slot);
                    items.push(Self::item(multiplicity, Element::Keyed { key, value }));
                }
                (ParamKind::Rest { .. }, ParamTy::Rest(rest)) => match rest {
                    // No call gives a `do` block's rest its items, so with sound
                    // omissions it admits any
                    RestSlot::Items(kind, Slot::Unknown)
                        if self.tables.info(group.unit).settings.sound_omissions()
                            && matches!(
                                self.tables.decl(id).surface(),
                                Some(DeclNode::Closure(_))
                            ) =>
                    {
                        items.extend(rest_items(*kind, self.db.top(), sym));
                    }
                    // An omitted annotation leaves the whole pack unchecked
                    RestSlot::Items(_, Slot::Unknown) => {
                        let schema = self.db.unknown_schema();
                        items.push(Self::item(Multiplicity::Required, Element::Include(schema)));
                    }
                    RestSlot::Items(kind, slot) => {
                        let ty = self.slot(id, group, slot);
                        items.extend(rest_items(*kind, ty, sym));
                    }
                    RestSlot::Pack(ty) => {
                        let ty = self.site(group, *ty, Kind::Schema, 0);
                        items.push(Self::item(Multiplicity::Required, Element::Include(ty)));
                    }
                    RestSlot::Pattern(site) => {
                        let (group, ty) = self.enter(group, *site);
                        let ty = self.pattern(group, ty);
                        items.push(Self::item(Multiplicity::Required, Element::Include(ty)));
                    }
                },
                _ => unreachable!("a parameter's type matches its kind"),
            }
        }
        self.schema(items)
    }

    /// A class's members, in source order. The first member of a key in a
    /// namespace wins, except that a getter and a setter make one property.
    fn members(&mut self, id: DeclId, group: Group<'_>, class: &Class) -> Vec<(MemberKey, Member)> {
        let tables = self.tables;
        let unit = group.unit;
        // A function's overload signatures share the scope, visibility and form of
        // its implementation
        let mut methods = FxHashMap::default();
        for method in tables.unit_decl_ids(tables.unit_of(id)) {
            let decl = tables.decl(method);
            if decl.outer == Some((id, 0))
                && let Some(DeclNode::Methods(found)) = decl.surface()
            {
                let primary = found
                    .iter()
                    .find(|method| !method.overload)
                    .unwrap_or(&found[0]);
                methods.insert(primary.name.span, (method, primary));
            }
        }
        // Instance members and type-object members are separate namespaces
        let mut index = FxHashMap::default();
        let mut members = Vec::new();
        for member in &class.members {
            match *member {
                SourceMember::Field(ref field) => {
                    let scope = match field.scope {
                        MemberScope::Instance => Scope::Instance,
                        MemberScope::Class => Scope::Class,
                        MemberScope::Static => Scope::Static,
                    };
                    for &name in &field.names {
                        let key = MemberKey {
                            name: self.db.intern_symbol(tables.name(unit, name)),
                            special: false,
                            private: !field.public,
                        };
                        let MapEntry::Vacant(entry) = index.entry((key, scope == Scope::Instance))
                        else {
                            continue;
                        };
                        entry.insert(members.len());
                        let slot = tables.field(id, name.span).expect("every field has a type");
                        let ty = self.slot(id, group, &slot);
                        members.push((
                            key,
                            Member::Field {
                                ty,
                                scope,
                                public: field.public,
                            },
                        ));
                    }
                }
                SourceMember::Method { decl, sig } => {
                    let method = tables.method(decl, sig);
                    let Some(&(decl, primary)) = methods.get(&method.name.span) else {
                        // An overload signature, with its implementation's function
                        continue;
                    };
                    let key = MemberKey {
                        name: self.db.intern_symbol(tables.name(unit, primary.name)),
                        special: primary.special.is_some(),
                        private: !primary.public && primary.special.is_none(),
                    };
                    let scope = sig::method_scope(primary);
                    // A special method other than `(init)` is reached by the runtime
                    // from anywhere
                    let public = primary.public
                        || matches!(primary.special, Some(special)
                            if !matches!(special, SpecialMethod::Init));
                    let form = sig::method_form(tables, primary);
                    match index.entry((key, scope == Scope::Instance)) {
                        MapEntry::Occupied(entry) => {
                            let (_, found) = &mut members[*entry.get()];
                            match (form, found) {
                                (
                                    Form::Getter { .. },
                                    Member::Property {
                                        getter: slot @ None,
                                        ..
                                    },
                                )
                                | (
                                    Form::Setter { .. },
                                    Member::Property {
                                        setter: slot @ None,
                                        ..
                                    },
                                ) => *slot = Some(decl),
                                _ => {}
                            }
                        }
                        MapEntry::Vacant(entry) => {
                            entry.insert(members.len());
                            let member = match form {
                                Form::Plain => Member::Method {
                                    decl,
                                    scope,
                                    public,
                                },
                                Form::Getter { .. } | Form::Setter { .. } => Member::Property {
                                    getter: matches!(form, Form::Getter { .. }).then_some(decl),
                                    setter: matches!(form, Form::Setter { .. }).then_some(decl),
                                    scope,
                                    public,
                                },
                                Form::Decorated => Member::Decorated {
                                    decl,
                                    scope,
                                    public,
                                },
                            };
                            members.push((key, member));
                        }
                    }
                }
            }
        }
        members
    }

    /// Diagnose each cycle of supertypes among classes and protocols once, where
    /// it closes, in declaration order. Returns the supertype references that
    /// close them, by the declaring class and the supertype interned.
    fn inheritance_cycles(&mut self) -> Vec<(DeclId, TypeId)> {
        let mut closing = Vec::new();
        let tables = self.tables;
        let count = tables.decl_id_count();
        let mut edges: Vec<Vec<(DeclId, &Super)>> = vec![Vec::new(); count];
        for id in tables.decl_ids() {
            let Some(DeclNode::Class(class)) = tables.decl(id).surface() else {
                continue;
            };
            for super_ref in &class.supers {
                let target = match tables.linked(super_ref.head.link) {
                    Some(Referent::Decl(target)) => match tables.decl(*target).kind {
                        DeclKind::Class | DeclKind::Protocol => Some(*target),
                        DeclKind::Alias => match tables.alias(*target) {
                            Some(Head::Decl(found))
                                if matches!(
                                    tables.decl(*found).kind,
                                    DeclKind::Class | DeclKind::Protocol
                                ) =>
                            {
                                Some(*found)
                            }
                            _ => None,
                        },
                        _ => None,
                    },
                    _ => None,
                };
                if let Some(target) = target {
                    edges[id.index()].push((target, super_ref));
                }
            }
        }
        #[derive(Clone, Copy, PartialEq)]
        enum Color {
            White,
            Gray,
            Black,
        }
        let mut color = vec![Color::White; count];
        for root in 0..count {
            if color[root] != Color::White {
                continue;
            }
            // Iterative depth-first search, with each node's next edge
            let mut stack = vec![(root, 0)];
            color[root] = Color::Gray;
            while let Some((node, edge)) = stack.last_mut() {
                let node = *node;
                let Some(&(target, super_ref)) = edges[node].get(*edge) else {
                    color[node] = Color::Black;
                    stack.pop();
                    continue;
                };
                *edge += 1;
                match color[target.index()] {
                    Color::White => {
                        color[target.index()] = Color::Gray;
                        stack.push((target.index(), 0));
                    }
                    Color::Gray => {
                        let unit = tables.decl(DeclId::from_index(node)).unit;
                        self.report(unit, InheritanceCycle(super_ref.head.span));
                        let ty = super_ref
                            .interned
                            .get()
                            .expect("population interns a supertype naming a class");
                        closing.push((DeclId::from_index(node), ty));
                    }
                    Color::Black => {}
                }
            }
        }
        closing
    }
}

/// The items of a rest parameter or variadic bound of `item`s: `{*T}`, `{**T}` or
/// both
fn rest_items(kind: RestKind, item: TypeId, sym: TypeId) -> Vec<SchemaItem> {
    let positional = SchemaItem {
        multiplicity: Multiplicity::Repeated,
        element: Element::Positional(item),
    };
    let keyed = SchemaItem {
        multiplicity: Multiplicity::Repeated,
        element: Element::Keyed {
            key: sym,
            value: item,
        },
    };
    match kind {
        RestKind::Pos => vec![positional],
        RestKind::Key => vec![keyed],
        RestKind::Mixed => vec![positional, keyed],
    }
}

/// A generic declaration applied to too few type arguments
struct MissingTypeArgs {
    span: Span,
    names: String,
}

impl Report for MissingTypeArgs {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(w, "missing type arguments for {}", self.names)
    }

    fn span(&self) -> Span {
        self.span
    }
}

/// A binder default that reaches itself through an omitted type argument
struct CyclicDefault {
    span: Span,
    name: String,
}

impl Report for CyclicDefault {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(
            w,
            "the default of `{}` refers to itself through an omitted type argument",
            self.name
        )
    }

    fn span(&self) -> Span {
        self.span
    }
}

/// A generic declaration named without the type arguments it needs
struct BareGeneric {
    span: Span,
    name: String,
}

impl Report for BareGeneric {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(w, "`{}` needs type arguments", self.name)
    }

    fn span(&self) -> Span {
        self.span
    }
}

/// An item of a tuple form that may admit keyed items: a bare `...` when `open`,
/// and otherwise an inclusion
struct KeyedInclusion {
    span: Span,
    open: bool,
}

impl Report for KeyedInclusion {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        match self.open {
            true => write!(w, "`...` admits keyed items, which a tuple type can't hold"),
            false => write!(
                w,
                "included schema may have keyed items, which a tuple type can't hold"
            ),
        }
    }

    fn span(&self) -> Span {
        self.span
    }

    fn notes(&self) -> Vec<(NoteKind, String)> {
        let note = match self.open {
            true => "`(*)` is a tuple of any positional items",
            false => {
                "a keyed item makes a `Pack`; to include keyed items without one, write `Pack[...{...}]`"
            }
        };
        vec![(NoteKind::Help, note.to_owned())]
    }
}

struct InheritanceCycle(Span);

impl Report for InheritanceCycle {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(w, "class inherits from itself")
    }

    fn span(&self) -> Span {
        self.0
    }
}

struct TooManyBinders(Span);

impl Report for TooManyBinders {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(
            w,
            "declaration has more than {MAX_BINDERS} binders, counting those it captures"
        )
    }

    fn span(&self) -> Span {
        self.0
    }
}

struct TypeTooDeep(Span);

impl Report for TypeTooDeep {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(w, "type is nested more than {MAX_TYPE_DEPTH} deep")
    }

    fn span(&self) -> Span {
        self.0
    }
}
