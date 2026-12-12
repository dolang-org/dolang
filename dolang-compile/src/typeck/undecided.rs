//! Checks the checker could not decide, reported where they leave code unverified.
//!
//! A check a unit leaves undecided means the checker can't verify that code. It is
//! reported at the unit's [`undecided`](super::settings::Settings::undecided) level: an error in a
//! strict unit, which is meant to be checked without passing through `Unknown`,
//! and not at all in a gradual one. A check that ran out of its work budget is
//! at least a warning in any unit: a budget grows with what it covers, so
//! running out means the checker is stuck, and code that wasn't checked
//! shouldn't go unnoticed. A residual that shouldn't arise at all (see
//! [`ResidualClass::Internal`]) is an error in any unit, and one an error elsewhere
//! explains (see [`ResidualClass::Cascade`]) is never reported. A typelib's declarations were reported when its source was
//! checked, so they are not reported again.

use crate::diag::INVALID_SPAN;
use std::fmt::{self, Write};

use rustc_hash::{FxHashMap, FxHashSet};

use super::{
    elab::{Tables, Unresolved},
    flow::Subject,
    report::{Annotation, Diag, Report, UnitDiag},
    solver::{Residual, ResidualClass},
    r#type::UnitSpan,
};
use crate::{
    diag::Span,
    diag::{AnnotationKind, NoteKind, Severity},
};

/// The checks left undecided at a span, by why, at the severity they're reported
struct Undecided {
    span: Span,
    residuals: Vec<Residual>,
    severity: Severity,
    /// A value the checks turn on whose type the checker can't follow
    subject: Option<Subject>,
}

impl Undecided {
    fn internal(&self) -> bool {
        self.residuals
            .iter()
            .any(|residual| residual.class() == ResidualClass::Internal)
    }
}

impl Report for Undecided {
    fn severity(&self) -> Severity {
        self.severity
    }

    fn span(&self) -> Span {
        self.span
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        match self.internal() {
            true => write!(
                w,
                "the checker couldn't decide this, which shouldn't happen"
            ),
            false => write!(w, "the checker can't verify this"),
        }
    }

    fn annotations(&self) -> Vec<Annotation> {
        match &self.subject {
            Some(subject) if !self.internal() && subject.value != self.span => vec![Annotation {
                kind: AnnotationKind::Context,
                unit: None,
                span: subject.value,
                message: format!("typed by {}", subject.what),
            }],
            _ => Vec::new(),
        }
    }

    fn notes(&self) -> Vec<(NoteKind, String)> {
        if self.internal() {
            let note = "this may come from an inconsistent or stale typelib (rebuild, or \
                        clear the build directory); otherwise it is a checker bug";
            return vec![(NoteKind::Info, note.to_owned())];
        }
        // An annotation doesn't help where a value's own type is what the
        // checker can't follow
        let inference = match self.subject {
            Some(_) => "nothing determines a type here",
            None => "nothing determines a type here; annotate it",
        };
        let help = self.subject.iter().map(|subject| {
            let note = format!(
                "the checker can't follow a value typed by {} here; cast the value with `!@`",
                subject.what
            );
            (NoteKind::Help, note)
        });
        self.residuals
            .iter()
            .map(|residual| {
                let note = match residual {
                    Residual::Unsupported(what) => format!("it doesn't handle {what}"),
                    Residual::Limit => {
                        "it's too complex to check; an annotation may help".to_owned()
                    }
                    Residual::Exhausted => "checking it takes more work than the checker \
                                            allows; an annotation may help"
                        .to_owned(),
                    Residual::Inference => inference.to_owned(),
                    Residual::GenericArguments => "it can't match type arguments past an \
                                                   expansion; put positional arguments first"
                        .to_owned(),
                    Residual::Alignment => "it can't match up these positional items".to_owned(),
                    Residual::KeyedOrder => "these keyed packs come in a different order on \
                                             each side; write them in the same order"
                        .to_owned(),
                    Residual::Ambiguous => {
                        "several alternatives remain possible; an annotation may pick one"
                            .to_owned()
                    }
                    Residual::Cycle => {
                        "it can't infer a type that refers to itself; annotate it".to_owned()
                    }
                    Residual::Recursive | Residual::Escape | Residual::Malformed => {
                        unreachable!("an internal residual has its own note")
                    }
                    Residual::MissingIntrinsic(_) => unreachable!("a cascade isn't reported"),
                };
                (NoteKind::Info, note)
            })
            .chain(help)
            .collect()
    }
}

/// Diagnose the checks in `unresolved` that a reader should see, one per span,
/// skipping a span that `diags` already reports something at.
pub(crate) fn report(
    tables: &Tables<'_>,
    unresolved: &[Unresolved],
    subjects: &[(UnitSpan, Subject)],
    diags: &mut Vec<UnitDiag>,
) {
    let reported: FxHashSet<UnitSpan> = diags
        .iter()
        .map(|(unit, diag)| UnitSpan {
            unit: *unit,
            span: diag.span(),
        })
        .collect();
    let mut groups: Vec<(UnitSpan, Vec<Residual>)> = Vec::new();
    let mut index: FxHashMap<UnitSpan, usize> = FxHashMap::default();
    for &Unresolved { span, residual } in unresolved {
        let info = tables.info(span.unit);
        if info.source.is_none()
            || span.span == INVALID_SPAN
            || reported.contains(&span)
            || residual.class() == ResidualClass::Cascade
        {
            continue;
        }
        let at = *index.entry(span).or_insert_with(|| {
            groups.push((span, Vec::new()));
            groups.len() - 1
        });
        let residuals = &mut groups[at].1;
        if !residuals.contains(&residual) {
            residuals.push(residual);
        }
    }
    for (span, residuals) in groups {
        let internal = residuals
            .iter()
            .any(|residual| residual.class() == ResidualClass::Internal);
        let severity = match internal {
            true => Some(Severity::Error),
            false => {
                let severity = tables.info(span.unit).settings.undecided().severity();
                match residuals.contains(&Residual::Exhausted) {
                    true => severity.max(Some(Severity::Warning)),
                    false => severity,
                }
            }
        };
        if let Some(severity) = severity {
            let subject = subjects
                .iter()
                .find(|(at, _)| *at == span)
                .map(|(_, subject)| subject.clone());
            let undecided = Undecided {
                span: span.span,
                residuals,
                severity,
                subject,
            };
            diags.push((span.unit, Diag::new(undecided)));
        }
    }
}
