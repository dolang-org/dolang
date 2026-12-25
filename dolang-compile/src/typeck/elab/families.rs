//! Disjointness of a schema family's cases.
//!
//! A schema must fit at most one case of a family, so each two of its cases must
//! be told apart by what a value's own form shows (see `solver/overlap.rs`).
//! Cases that aren't are reported, as is a case no schema fits. What tells each
//! case of a sound family from the others is recorded in the family's
//! declaration, where matching a schema against the cases reads it.
//!
//! A family of a typelib is recorded the same way and never reported.

use super::{DeclNode, Diag, Tables, UnitDiag};
use crate::typeck::{
    solver::{Gas, Hint, Vacancy},
    types::{Database, Literal, TypeId},
};

pub(crate) fn families(db: &mut Database, tables: &Tables<'_>, diags: &mut Vec<UnitDiag>) {
    let mut found = Vec::new();
    for id in tables.decl_ids() {
        let decl = tables.decl(id);
        let Some(DeclNode::Family(family)) = decl.surface() else {
            continue;
        };
        let gas = Gas::default();
        let solver = super::solver(db, tables, &gas);
        let overlaps = solver.overlaps(id);
        // Cases that aren't disjoint are told apart by their keys alone, which
        // leaves a schema that fits several undecided
        let sound = overlaps.overlapping.is_empty()
            && overlaps.empty.is_empty()
            && overlaps.unadmitted.is_empty();
        if sound {
            found.push((id, overlaps.discriminants));
        }
        if sound || tables.info(decl.unit).source.is_none() {
            continue;
        }
        let name = decl.name.expect("a family is named");
        let name = tables.name(decl.unit, name);
        let span = |case: usize| match tables.surface(family.cases[case].quantifier) {
            DeclNode::Quantifier(quantifier) => quantifier.span,
            _ => unreachable!("a case's binders are a quantifier's"),
        };
        let key = |key: TypeId| match db.literal(key) {
            Some(&Literal::Sym(key)) => Some(db.symbol(key).to_owned()),
            _ => None,
        };
        for &(case, restriction) in &overlaps.unadmitted {
            let diag = UnadmittedCase {
                span: span(case),
                family: name.to_string(),
                case: case + 1,
                restriction,
            };
            diags.push((decl.unit, Diag::new(diag)));
        }
        for &(case, vacancy) in &overlaps.empty {
            let diag = EmptyCase {
                span: span(case),
                family: name.to_string(),
                case: case + 1,
                key: match vacancy {
                    Vacancy::Item(item) => item.and_then(key),
                    Vacancy::Endless => None,
                },
                endless: matches!(vacancy, Vacancy::Endless),
            };
            diags.push((decl.unit, Diag::new(diag)));
        }
        for &(first, second, hint) in &overlaps.overlapping {
            let hint = hint
                .and_then(|hint: Hint| Some((key(hint.key)?, hint.requires + 1, hint.allows + 1)));
            let diag = OverlappingCases {
                span: span(second),
                family: name.to_string(),
                first: (first + 1, span(first)),
                second: second + 1,
                hint,
                inductive: overlaps.inductive,
            };
            diags.push((decl.unit, Diag::new(diag)));
        }
    }
    // A typelib's families are told apart as it was written
    let written = tables.discriminants.iter().flatten().cloned();
    for (id, discriminants) in found.into_iter().chain(written) {
        db.discriminate(id, discriminants);
    }
}

use crate::{
    diag::{AnnotationKind, NoteKind, Severity, Span},
    typeck::{
        report::{Annotation, Report},
        solver::Unadmitted,
    },
};
use std::fmt::{self, Write};

/// Two cases of a family that a schema may both fit
struct OverlappingCases {
    span: Span,
    family: String,
    /// The earlier case, by its number from 1, and where it's written
    first: (usize, Span),
    second: usize,
    /// A key that one case requires and the other may lack, with their numbers
    hint: Option<(String, usize, usize)>,
    /// Whether a case includes the family, whose cases then have no keys
    inductive: bool,
}

impl Report for OverlappingCases {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(
            w,
            "cases {} and {} of `{}` overlap",
            self.first.0, self.second, self.family
        )
    }

    fn span(&self) -> Span {
        self.span
    }

    fn annotations(&self) -> Vec<Annotation> {
        vec![Annotation {
            kind: AnnotationKind::Context,
            unit: None,
            span: self.first.1,
            message: format!("case {}", self.first.0),
        }]
    }

    fn notes(&self) -> Vec<(NoteKind, String)> {
        let mut notes = Vec::new();
        if let Some((key, requires, allows)) = &self.hint {
            notes.push((
                NoteKind::Info,
                format!(
                    "case {requires} requires `{key}`, which case {allows} may have, so a \
                     schema with it can fit both"
                ),
            ));
        }
        let help = match self.inductive {
            true => {
                "cases differ by a count of positional items, or an item whose types share no \
                 value"
            }
            false => {
                "cases differ by a key one requires and the other can't have, a count of \
                 positional items, or an item whose types share no value"
            }
        };
        notes.push((NoteKind::Help, help.to_owned()));
        notes
    }
}

/// A case of a family that no schema fits
struct EmptyCase {
    span: Span,
    family: String,
    /// The case's number, from 1
    case: usize,
    /// The key of a required item of it that has no value
    key: Option<String>,
    /// Whether it instead includes its family, no case of which a schema fits
    /// is without it
    endless: bool,
}

impl Report for EmptyCase {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(w, "no schema fits case {} of `{}`", self.case, self.family)
    }

    fn span(&self) -> Span {
        self.span
    }

    fn notes(&self) -> Vec<(NoteKind, String)> {
        let note = match &self.key {
            _ if self.endless => format!(
                "it includes `{0}`, and each case of `{0}` a schema could fit does too",
                self.family
            ),
            Some(key) => format!("nothing is a value of its required item `{key}`"),
            None => "nothing is a value of one of its required items".to_owned(),
        };
        vec![(NoteKind::Info, note)]
    }
}

/// A case of a family that includes itself, of a form such a family's cases
/// may not have
struct UnadmittedCase {
    span: Span,
    family: String,
    /// The case's number, from 1
    case: usize,
    restriction: Unadmitted,
}

impl Report for UnadmittedCase {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        let Self { case, family, .. } = self;
        match self.restriction {
            Unadmitted::Keyed => write!(w, "case {case} of `{family}` may have a keyed item"),
            Unadmitted::NotLast => write!(
                w,
                "case {case} of `{family}` includes `{family}` before its last item"
            ),
        }
    }

    fn span(&self) -> Span {
        self.span
    }

    fn notes(&self) -> Vec<(NoteKind, String)> {
        let note = match self.restriction {
            Unadmitted::Keyed => {
                "the cases of a family that includes itself have only \
                                   positional items"
            }
            Unadmitted::NotLast => "a case includes its family only as its last item",
        };
        vec![(NoteKind::Info, note.to_owned())]
    }
}
