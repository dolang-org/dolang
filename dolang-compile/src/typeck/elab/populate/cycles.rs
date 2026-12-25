//! Inheritance cycle detection among classes and protocols during population.

use super::{
    DeclId, DeclKind, DeclNode, Head, Populate, Referent, Super, TypeId, diag::InheritanceCycle,
};

impl Populate<'_, '_> {
    /// Diagnose each cycle of supertypes among classes and protocols once, where
    /// it closes, in declaration order. Returns the supertype references that
    /// close them, by the declaring class and the supertype interned.
    pub(super) fn inheritance_cycles(&mut self) -> Vec<(DeclId, TypeId)> {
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
