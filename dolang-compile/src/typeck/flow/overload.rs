//! Checking an overloaded def's body under each of its `@def` overloads. Its
//! implementation's signature isn't its type, so the body isn't checked under
//! it.
//!
//! A variant is a run analyzed again with its root's declared type taken from
//! one overload. Its parameter list is walked against the overload's argument
//! schema as a pattern
//! ([`Solver::bind_schema`](crate::typeck::solver::Solver::bind_schema)), so
//! overloads that differ in arity need nothing special: an absent parameter
//! takes its default's own type, and a present one skips its default. What the variants report is merged, each
//! problem once, under the overloads that found it.

use super::{
    At, Flow, Problem, Results, State,
    rule::{format_reason, map_pattern_items},
};
use crate::{
    diag::{INVALID_SPAN, Span},
    typeck::{
        cfg::{FuncId, FuncKind, Ir, Pattern, PatternItem, Run, VarId},
        elab::{DeclNode, Tables},
        solver::{Bound, Gas, Presence, Residual},
        types::{Database, Element, Multiplicity, SchemaItem, Type, TypeId},
    },
};

/// The overload a variant checks its run's root under
pub(super) struct Variant {
    pub(super) func: FuncId,
    /// The overload's name, which its problems point to
    pub(super) span: Span,
    /// Whether each parameter's slot is filled, by item index
    pub(super) presence: Vec<Presence>,
}

/// The `@def` overloads a run's root is also checked under, by signature, with
/// each one's name: none unless the root is a def or method with an
/// implementation whose body isn't a stub
pub(super) fn overloads(ir: &Ir, tables: &Tables<'_>, run: &Run) -> Vec<(usize, Span)> {
    let func = ir.func(run.root);
    let FuncKind::Decl(decl) = func.kind else {
        return Vec::new();
    };
    if func.stub {
        return Vec::new();
    }
    let Some(decl) = tables.try_decl(decl) else {
        return Vec::new();
    };
    let Some(primary) = decl.primary_sig() else {
        return Vec::new();
    };
    match decl.surface() {
        Some(DeclNode::Defs(defs)) => defs
            .iter()
            .enumerate()
            .filter(|&(sig, def)| sig != primary && def.type_only)
            .map(|(sig, def)| (sig, def.name.span))
            .collect(),
        Some(DeclNode::Methods(methods)) => methods
            .iter()
            .enumerate()
            .filter(|&(sig, method)| sig != primary && method.overload)
            .map(|(sig, method)| (sig, method.name.span))
            .collect(),
        _ => Vec::new(),
    }
}

/// Merge what each variant of a run reported into the run's `results`, which
/// has none of its own: each problem once, under the overloads that found it,
/// or as it is when every one did, and each undecided check once. An unchecked
/// cast is needless only if it is under every overload.
pub(super) fn fold(results: &mut Results, variants: Vec<(Span, Results)>) {
    let count = variants.len();
    let mut found: Vec<(Problem, Vec<Span>)> = Vec::new();
    for (span, variant) in variants {
        for problem in variant.problems {
            // Problems that aren't about the body, such as an uncovered overload,
            // are reported as they are
            if matches!(problem, Problem::OverloadUncovered { .. }) {
                found.push((problem, Vec::new()));
                continue;
            }
            match found.iter_mut().find(|(other, _)| *other == problem) {
                Some((_, spans)) => spans.push(span),
                None => found.push((problem, vec![span])),
            }
        }
        results.subjects.extend(variant.subjects);
        for unresolved in variant.unresolved {
            if !results.unresolved.contains(&unresolved) {
                results.unresolved.push(unresolved);
            }
        }
    }
    for (problem, overloads) in found {
        let every = overloads.len() == count;
        if matches!(problem, Problem::Assertion { .. }) && !every {
            continue;
        }
        results.problems.push(match overloads.is_empty() || every {
            true => problem,
            false => Problem::UnderOverload {
                problem: Box::new(problem),
                overloads,
            },
        });
    }
    super::sort(&mut results.problems, &mut results.unresolved);
}

impl Flow<'_, '_> {
    /// Check the run's root under its overload `sig`, named at `span`, rather
    /// than its implementation's signature
    pub(super) fn vary(&mut self, db: &Database, sig: usize, span: Span) {
        let func = self.run.root;
        let FuncKind::Decl(decl) = self.ir.func(func).kind else {
            unreachable!("only a def's run varies")
        };
        self.declared[func.index()] = self.tables.declared_signature(db, decl, sig);
        if super::extend_scope(&mut self.solvers.scope, self.db, self.tables, (decl, sig)) {
            self.candidates.get_mut().clear();
        }
        self.variant = Some(Variant {
            func,
            span,
            presence: Vec::new(),
        });
    }

    /// Bind a variant's root's parameters from its overload's argument schema,
    /// walking them as a pattern. `false` if they can't take any call it admits,
    /// which is reported, or can't be walked: then its body isn't checked.
    pub(super) fn bind_overload(&mut self, at: At, state: &mut State) -> bool {
        let func = self.ir.func(at.func);
        let Pattern::Unpack { items, .. } = &func.params else {
            unreachable!("parameters are a pattern of items")
        };
        let Some(declared) = self.declared[at.func.index()].as_ref() else {
            return false;
        };
        let schema = declared.params;
        let shape = self.pattern_shape(at, state, items);
        let gas = Gas::default();
        let span = self.variant.as_ref().expect("a variant").span;
        let Some(bound) = self.solver(&gas).bind_schema(schema, &shape) else {
            // The body goes unchecked under the overload, which is undecided
            self.undecided(
                span,
                Residual::Unsupported(
                    "an overload whose arguments the parameters can't be bound from",
                ),
            );
            return false;
        };
        if let Some(reason) = bound.rejection {
            let (missing, example) = format_reason(
                reason,
                |key| self.shown(key),
                ("passes", "doesn't pass", "passes"),
                ("positional argument", "positional arguments"),
            );
            self.problem(Problem::OverloadUncovered {
                span,
                missing,
                example,
            });
        }
        if !bound.possible {
            return false;
        }
        let (types, presence) = self.item_types(items, shape.positional.len(), &bound);
        self.variant.as_mut().expect("a variant").presence = presence;
        for (item, ty) in items.iter().zip(types) {
            if let Some(var) = item.var {
                self.binding(at, state, var, ty, INVALID_SPAN);
            }
        }
        true
    }

    /// A bound parameter list's types and presence, in the order of its items.
    /// A rest binds a `Tuple` or `Pack` of what it takes.
    fn item_types(
        &self,
        items: &[PatternItem],
        positional: usize,
        bound: &Bound,
    ) -> (Vec<TypeId>, Vec<Presence>) {
        map_pattern_items(
            items,
            positional,
            |slot| (bound.slots[slot], bound.presence[slot]),
            |rest, kind| {
                let schema = bound.rests[rest];
                let items = match self.db.ty(schema) {
                    Type::Schema(items) => items.to_vec(),
                    _ => vec![SchemaItem {
                        multiplicity: Multiplicity::Required,
                        element: Element::Include(schema),
                    }],
                };
                (self.rest_type(kind, &items), Presence::Present)
            },
        )
        .into_iter()
        .unzip()
    }

    /// Whether a variant's root's parameter `var` is filled by every call its
    /// overload admits, by none, or by some; `None` outside a variant
    pub(super) fn presence(&self, at: At, var: VarId) -> Option<Presence> {
        let variant = self.variant.as_ref()?;
        if variant.func != at.func {
            return None;
        }
        let Pattern::Unpack { items, .. } = &self.ir.func(at.func).params else {
            return None;
        };
        let index = items.iter().position(|item| item.var == Some(var))?;
        variant.presence.get(index).copied()
    }
}
