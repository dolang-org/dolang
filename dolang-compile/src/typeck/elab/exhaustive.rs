//! The cases of exhaustive classes.
//!
//! A class marked `#[exhaustive]` promises that its direct subclasses are its
//! only kinds, so ruling them all out leaves nothing but the class's own
//! instances, if it can have any. Only its own module can inherit from it, so its
//! cases are found by each class's runtime supertypes, whether the module is
//! checked from source or read from a typelib, which records the mark alone. Code
//! without a module name, such as a script, counts as one module.
//!
//! A mark that can't hold for importers is reported, and the class then has no
//! cases: other modules could inherit from it, or couldn't name one of its cases.

use rustc_hash::FxHashMap;

use super::{Diag, Tables, UnitDiag, sig::exported};
use crate::typeck::types::{Database, DeclId, DeclKind, Heirs};

pub(crate) fn exhaustive(db: &mut Database, tables: &Tables<'_>, diags: &mut Vec<UnitDiag>) {
    let marked: Vec<DeclId> = (tables.decl_ids())
        .filter(|&id| tables.decl(id).kind == DeclKind::Class)
        .filter(|&id| db.declaration(id).source.is_exhaustive)
        .collect();
    if marked.is_empty() {
        return;
    }
    let mut subclasses: FxHashMap<DeclId, Vec<DeclId>> =
        marked.iter().map(|&id| (id, Vec::new())).collect();
    let module = |id: DeclId| tables.info(tables.decl(id).unit).module;
    for id in tables.decl_ids() {
        if tables.decl(id).kind != DeclKind::Class {
            continue;
        }
        for supertype in &db.declaration(id).supertypes {
            if supertype.runtime
                && let Ok(Some(base)) = db.supertype_decl(supertype.ty)
                && let Some(cases) = subclasses.get_mut(&base)
                && module(base) == module(id)
                && cases.last() != Some(&id)
            {
                cases.push(id);
            }
        }
    }
    for id in marked {
        let cases = subclasses.remove(&id).expect("each is marked once");
        let reported = diags.len();
        let name = |id| {
            let decl = tables.decl(id);
            let name = decl.name.expect("a class is named");
            tables.name(decl.unit, name).to_owned()
        };
        // A typelib's classes were checked when it was written, and have no span
        if db.declaration(id).source.heirs != Heirs::default()
            && let Some(span) = tables.decl(id).name_span()
        {
            let class = name(id);
            diags.push((
                tables.decl(id).unit,
                Diag::new(ExhaustiveUnsealed { span, class }),
            ));
        }
        if exported(tables, id) {
            for &case in &cases {
                if !exported(tables, case)
                    && let Some(span) = tables.decl(case).name_span()
                {
                    let diag = PrivateCase {
                        span,
                        class: name(id),
                        case: name(case),
                    };
                    diags.push((tables.decl(case).unit, Diag::new(diag)));
                }
            }
        }
        // A class that reaches itself, which is already diagnosed, has no cases
        let cyclic = cases.iter().any(|&case| db.reaches_decl(id, case));
        if diags.len() == reported && !cyclic {
            db.set_subclasses(id, cases);
        }
    }
}

use crate::{
    diag::{Severity, Span},
    typeck::report::Report,
};
use std::fmt::{self, Write};

/// A class marked both `#[exhaustive]` and `#[unsealed]`
struct ExhaustiveUnsealed {
    span: Span,
    class: String,
}

impl Report for ExhaustiveUnsealed {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(w, "`{}` is both exhaustive and unsealed", self.class)
    }

    fn span(&self) -> Span {
        self.span
    }
}

/// A subclass of a public exhaustive class that other modules can't name
struct PrivateCase {
    span: Span,
    class: String,
    case: String,
}

impl Report for PrivateCase {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(
            w,
            "`{}` inherits from public exhaustive class `{}` but isn't public",
            self.case, self.class
        )
    }

    fn span(&self) -> Span {
        self.span
    }
}
