//! Smoke checks that relate every interned type to itself and to top without panicking.

use super::{
    Checked,
    solver::{Gas, Provenance, Solver},
    types::{Database, Element, Kind, Member, Scope, Type},
};

impl Checked {
    /// Relate every type the database holds to itself and to top, interpreting each
    /// binder as the dynamic type or schema of its kind, to show that the solver can
    /// judge the sealed database without panicking. The outcomes are discarded.
    #[doc(hidden)]
    pub fn smoke(&self) {
        let db = &Database::fork(&self.shared);
        let gas = Gas::default();
        let mut solver = Solver::new(db, &gas);
        let relate = |solver: &mut Solver<'_>, ty, kinds: &[Kind]| {
            let group = kinds
                .iter()
                .map(|&kind| solver.closed(db.unknown_of(kind)))
                .collect();
            let environment = solver.environment(solver.empty_environment(), group);
            let view = solver.view(ty, environment);
            solver.constrain(view, view, Provenance::probe());
            if db.kind(ty) == Kind::Type {
                solver.constrain(view, solver.closed(db.top()), Provenance::probe());
            }
        };
        for (_, declaration) in db.declarations() {
            let kinds: Vec<_> = match db.ty(declaration.ty) {
                Type::Quantified { binders, .. } => {
                    binders.iter().map(|binder| binder.kind).collect()
                }
                _ => Vec::new(),
            };
            let body = match db.ty(declaration.ty) {
                Type::Quantified { body, .. } => *body,
                _ => declaration.ty,
            };
            relate(&mut solver, body, &kinds);
            for supertype in declaration.supertypes.iter() {
                relate(&mut solver, supertype.ty, &kinds);
            }
            for (_, member) in declaration.members.iter() {
                if let Member::Field { ty, .. } = member {
                    relate(&mut solver, *ty, &kinds);
                }
            }
            // A case is closed over its family's binders and its own
            for case in declaration.cases.iter() {
                relate(&mut solver, case.body, &[]);
                relate(&mut solver, case.result, &[]);
            }
        }
        for (ty, kinds) in &self.site_kinds {
            relate(&mut solver, *ty, kinds);
        }
        solver.quiesce();
        self.smoke_members();
    }

    /// Look up every member a class or its direct supertypes declare, through the
    /// receiver of one of its instance methods under that method's rigids.
    fn smoke_members(&self) {
        let db = &Database::fork(&self.shared);
        for (class, declaration) in db.declarations() {
            let mut keys: Vec<_> = declaration.members.iter().map(|(key, _)| *key).collect();
            for (decl, _) in declaration
                .supertypes
                .iter()
                .filter_map(|supertype| db.decl_head(supertype.ty))
            {
                let members = &db.declaration(decl).members;
                keys.extend(
                    members
                        .iter()
                        .map(|(key, _)| *key)
                        .filter(|key| !key.private),
                );
            }
            let receiver = declaration.members.iter().find_map(|(_, member)| {
                let Member::Method {
                    decl,
                    scope: Scope::Instance,
                    ..
                } = *member
                else {
                    return None;
                };
                let mut ty = db.declaration(decl).ty;
                if let Type::Quantified { body, .. } = db.ty(ty) {
                    ty = *body;
                }
                let Type::Function(function) = db.ty(ty) else {
                    return None;
                };
                let Type::Schema(items) = db.ty(function.params) else {
                    return None;
                };
                match items.first()?.element {
                    Element::Positional(receiver) => Some((decl, receiver)),
                    _ => None,
                }
            });
            let Some((method, receiver)) = receiver else {
                continue;
            };
            let gas = Gas::default();
            let mut solver = Solver::new(db, &gas);
            let environment = solver.rigid_environment(method);
            let receiver = solver.view(receiver, environment);
            for key in keys {
                let _ = if key.private {
                    solver.private_member(receiver, class, key)
                } else {
                    solver.member(receiver, key)
                };
            }
        }
    }
}
