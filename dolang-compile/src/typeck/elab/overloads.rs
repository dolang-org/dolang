//! Disjointness of a function's overloads.
//!
//! A call with known arguments must fit at most one overload of what it calls,
//! so each two overloads of a def or method must be told apart by what a call
//! passes: their parameters, as a family's cases are by their items (see
//! `solver/overlap.rs`). Results and channels tell none apart. Overloads that
//! aren't apart are reported where the later is declared.
//!
//! The body is checked under each overload, so overlapping ones aren't unsound.
//! They leave a call both accept without one overload to take its result, its
//! binders and a `do` argument's parameters from.
//!
//! The overloads are the function's type, not its implementation's signature,
//! so what the implementation annotates has no effect, but for a method's
//! receiver, which its overloads' receivers are bounded by (see
//! `specialize.rs`). Such an annotation is warned of.

use super::{DeclNode, Diag, Tables, UnitDiag};
use crate::{
    diag::Span,
    typeck::{
        solver::{Gas, Hint},
        types::{Database, Kind, Literal, Scope, TypeId, UnitId},
    },
};

pub(crate) fn overloads(db: &Database, tables: &Tables<'_>, diags: &mut Vec<UnitDiag>) {
    for id in tables.decl_ids() {
        let decl = tables.decl(id);
        // A typelib's overloads were checked when it was written
        let Some(node) = decl.surface() else {
            continue;
        };
        inert(tables, node, decl.unit, diags);
        let primary = decl.primary_sig();
        let named: Vec<(usize, Span)> = match node {
            DeclNode::Defs(defs) => (defs.iter().enumerate())
                .filter(|&(sig, def)| Some(sig) != primary && def.type_only)
                .map(|(sig, def)| (sig, def.name.span))
                .collect(),
            DeclNode::Methods(methods) => (methods.iter().enumerate())
                .filter(|&(sig, method)| Some(sig) != primary && method.overload)
                .map(|(sig, method)| (sig, method.name.span))
                .collect(),
            _ => continue,
        };
        if named.len() < 2 {
            continue;
        }
        let gas = Gas::default();
        let mut solver = super::solver(db, tables, &gas);
        let mut assumed = Vec::new();
        // An overload whose parameters aren't known is apart from none
        let unknown = db.unknown_of(Kind::Schema);
        let params: Vec<TypeId> = named
            .iter()
            .map(|&(sig, _)| {
                for binder in tables.group((id, sig)).into_iter().flatten() {
                    let key = (binder.decl, binder.sig);
                    let owner = tables.sig_decl(key).expect("every signature is declared");
                    if !assumed.contains(&owner) {
                        assumed.push(owner);
                        solver.assume_group(owner, tables.group_rigids(db, key));
                    }
                }
                let declared = tables.declared_signature(db, id, sig);
                declared.map_or(unknown, |function| function.params)
            })
            .collect();
        let name = decl.name.expect("a def or method is named");
        let name = tables.name(decl.unit, name);
        let key = |key: TypeId| match db.literal(key) {
            Some(&Literal::Sym(key)) => Some(db.symbol(key).to_owned()),
            _ => None,
        };
        for (first, second, hint) in solver.overload_overlaps(&params) {
            let hint = hint.and_then(|hint: Hint| Some((key(hint.key)?, hint.requires == first)));
            let diag = OverlappingOverloads {
                span: named[second].1,
                name: name.to_string(),
                first: named[first].1,
                hint,
            };
            diags.push((decl.unit, Diag::new(diag)));
        }
    }
}

/// Warn of each annotation an overloaded def's or method's implementation
/// writes but for its receiver's
fn inert(tables: &Tables<'_>, node: &DeclNode, unit: UnitId, diags: &mut Vec<UnitDiag>) {
    let Some(sig) = node.overloaded_impl() else {
        return;
    };
    let receiver = match node {
        DeclNode::Methods(methods) => methods[sig].scope != Scope::Static,
        _ => false,
    };
    let func = node.signature(sig);
    let params = (func.params.iter())
        .enumerate()
        .filter(|&(index, _)| !(receiver && index == 0))
        .filter_map(|(_, param)| param.annot);
    let ambient = [func.input, func.output, func.ret].into_iter().flatten();
    for site in params.chain(ambient) {
        let span = tables.site_ty(site).span();
        diags.push((unit, Diag::new(InertAnnotation { span })));
    }
}

use crate::{
    diag::{AnnotationKind, NoteKind, Severity},
    typeck::report::{Annotation, Report},
};
use std::fmt::{self, Write};

/// Two overloads of a function that a call may both fit
struct OverlappingOverloads {
    /// The later overload's name
    span: Span,
    name: String,
    /// The earlier overload's name
    first: Span,
    /// A key that one overload requires and the other may lack, and whether the
    /// earlier is the one that requires it
    hint: Option<(String, bool)>,
}

impl Report for OverlappingOverloads {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(
            w,
            "this overload of `{}` accepts calls an earlier overload accepts",
            self.name
        )
    }

    fn span(&self) -> Span {
        self.span
    }

    fn annotations(&self) -> Vec<Annotation> {
        vec![Annotation {
            kind: AnnotationKind::Context,
            unit: None,
            span: self.first,
            message: "the earlier overload".to_owned(),
        }]
    }

    fn notes(&self) -> Vec<(NoteKind, String)> {
        let mut notes = Vec::new();
        if let Some((key, earlier)) = &self.hint {
            let (requires, allows) = match earlier {
                true => ("the earlier overload", "this one"),
                false => ("this overload", "the earlier one"),
            };
            notes.push((
                NoteKind::Info,
                format!(
                    "{requires} requires `{key}`, which {allows} may take, so a call that \
                     passes it can fit both"
                ),
            ));
        }
        let help = "overloads differ by a key one requires and the other can't take, a count of \
                    positional arguments, or a parameter whose types share no value";
        notes.push((NoteKind::Help, help.to_owned()));
        notes
    }
}

/// An annotation of an overloaded function's implementation, which its overloads
/// make inert
struct InertAnnotation {
    span: Span,
}

impl Report for InertAnnotation {
    fn severity(&self) -> Severity {
        Severity::Warning
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(
            w,
            "an overloaded function's implementation ignores this annotation"
        )
    }

    fn span(&self) -> Span {
        self.span
    }

    fn notes(&self) -> Vec<(NoteKind, String)> {
        vec![(
            NoteKind::Help,
            "its overloads are its type, and its body is checked under each of them; remove the \
             annotation"
                .to_owned(),
        )]
    }
}
