//! Contractivity and regularity checks for recursive transparent aliases.

use std::fmt::{self, Write};

use dolang_util::sort::SortDyn;
use rustc_hash::{FxHashMap, FxHashSet};

use super::{
    BinderRef, DeclNode, Diag, Head, Referent, Tables, UnitDiag, Unresolved,
    surface::{Ref, TypeExpr, TypeParam, TypeQuant},
    wellformed::Check,
};
use crate::{
    diag::{Severity, Span},
    typeck::{
        report::Report,
        types::{Argument, BoundRef, Database, DeclId, Type, TypeId, UnitId},
    },
};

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

impl Check<'_, '_> {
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
            .own_source_facts()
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
                        let location = self.tables.locate(reference.unit, &reference.span);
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
                    self.tables.alias(target).is_none()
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

/// A recursive alias reference that isn't guarded, or doesn't pass its binders
/// unchanged
struct BadRecursion {
    span: Span,
    alias: String,
    /// It is guarded, but not regular
    irregular: bool,
}

impl Report for BadRecursion {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        match self.irregular {
            false => write!(
                w,
                "recursive reference to `{}` must be inside a class's arguments, a function type or a schema",
                self.alias
            ),
            true => write!(
                w,
                "recursive reference to `{}` must pass its binders unchanged",
                self.alias
            ),
        }
    }

    fn span(&self) -> Span {
        self.span
    }
}
