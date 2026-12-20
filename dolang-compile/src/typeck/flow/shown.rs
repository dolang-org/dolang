//! How diagnostics show types

use super::Flow;
use crate::typeck::{
    elab::Scoped,
    r#type::{Element, Names, Shown, Style, Type, TypeId},
};

impl<'u> Flow<'_, 'u> {
    /// What a diagnostic about the running block's function sees
    pub(super) fn names(&self) -> Scoped<'_, 'u> {
        let tables = self.tables;
        let mut scope = Vec::new();
        let mut func = self.current;
        while let Some(id) = func {
            let data = self.ir.func(id);
            if let Some(decl) = data.kind.scope() {
                let key = (decl, tables.primary_sig(decl));
                for binder in tables.group(key).into_iter().flatten() {
                    let owner = tables
                        .sig_decl((binder.decl, binder.sig))
                        .expect("every signature is declared");
                    if !scope.contains(&owner) {
                        scope.push(owner);
                    }
                }
            }
            func = data.parent;
        }
        Scoped {
            db: self.db,
            tables,
            unit: self.unit,
            scope,
        }
    }

    /// The schema family or mapped schema that types a value of type `ty`, as a
    /// diagnostic says it, looking `depth` levels into the type: a collection of
    /// such a schema, or a projection of one, is typed by it too. A function
    /// that takes one isn't.
    pub(super) fn opaque(&self, ty: TypeId, depth: u32) -> Option<String> {
        if let Some(family) = self.db.schema_family(ty) {
            let name = self.names().declaration(family).into_owned();
            return Some(format!("the schema family `{name}`"));
        }
        let node = self.db.ty(ty);
        match node {
            Type::Function(_) | Type::Overloaded { .. } | Type::Quantified { .. } => return None,
            Type::Schema(items)
                if items
                    .iter()
                    .any(|item| matches!(item.element, Element::Map(_))) =>
            {
                return Some("a mapped schema".to_owned());
            }
            _ => {}
        }
        let mut found = None;
        if depth > 0 {
            node.visit_children(|child, _| {
                if found.is_none() {
                    found = self.opaque(child, depth - 1);
                }
            });
        }
        found
    }

    /// A type as a diagnostic shows it
    pub(super) fn shown(&self, ty: TypeId) -> String {
        self.db.render(ty, &self.names(), Style::Reader)
    }

    /// A type as the subject of a diagnostic's sentence
    pub(super) fn subject(&self, ty: TypeId) -> Shown {
        self.db.subject(ty, &self.names(), Style::Reader)
    }

    /// A type found where another was expected, as a diagnostic shows them
    pub(super) fn pair(&self, found: TypeId, expected: TypeId) -> (Shown, Shown) {
        self.db.pair(found, expected, &self.names(), Style::Reader)
    }
}
