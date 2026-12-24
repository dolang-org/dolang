//! The checker's diagnostics, which locate spans by line and column, so a unit
//! checked without its source is reported like any other.

use std::collections::hash_map::Entry;
use std::fmt::{self, Write};

use rustc_hash::FxHashMap;

use super::r#type::UnitId;
use crate::diag::{self, AnnotationKind, INVALID_SPAN, NoteKind, Severity, SourceSpan, Span};

/// A problem the checker reports
pub(crate) trait Report {
    fn severity(&self) -> Severity;
    fn span(&self) -> Span;
    fn message(&self, w: &mut dyn Write) -> fmt::Result;

    /// Other spans the problem points to
    fn annotations(&self) -> Vec<Annotation> {
        Vec::new()
    }

    fn notes(&self) -> Vec<(NoteKind, String)> {
        Vec::new()
    }
}

/// Alternatives that share a result under which a report is made. Each
/// alternative elaborates the result on its own, so [`merge_alternatives`]
/// combines the same report made under several.
struct Alternatives {
    /// The `|` of each alternative under which the report is made
    bars: Vec<Span>,
    /// How many alternatives share the result
    count: usize,
}

/// Combine each report made under several alternatives that share a result into the
/// first of them.
pub(crate) fn merge_alternatives(diags: &mut Vec<UnitDiag>) {
    let mut first: FxHashMap<(UnitId, Span, String), usize> = FxHashMap::default();
    let mut kept = Vec::with_capacity(diags.len());
    for (unit, mut diag) in diags.drain(..) {
        let Some(alternatives) = &mut diag.alternatives else {
            kept.push((unit, diag));
            continue;
        };
        let mut message = String::new();
        let _ = diag.report.message(&mut message);
        match first.entry((unit, diag.report.span(), message)) {
            Entry::Occupied(entry) => {
                let bars = std::mem::take(&mut alternatives.bars);
                let (_, earlier) = &mut kept[*entry.get()];
                if let Some(earlier) = &mut earlier.alternatives {
                    earlier.bars.extend(bars);
                }
            }
            Entry::Vacant(entry) => {
                entry.insert(kept.len());
                kept.push((unit, diag));
            }
        }
    }
    *diags = kept;
}

/// A span a report points to besides its own
pub(crate) struct Annotation {
    pub(crate) kind: AnnotationKind,
    /// The unit the span is of, if not the report's
    pub(crate) unit: Option<UnitId>,
    pub(crate) span: Span,
    pub(crate) message: String,
}

/// A report, with the unit whose spans it points into
pub(crate) type UnitDiag = (UnitId, Diag);

pub(crate) struct Diag {
    report: Box<dyn Report + Send>,
    alternatives: Option<Alternatives>,
}

impl Diag {
    pub(crate) fn new(info: impl Report + Send + 'static) -> Self {
        Self {
            report: Box::new(info),
            alternatives: None,
        }
    }

    pub(crate) fn span(&self) -> Span {
        self.report.span()
    }

    /// Mark the report as made under the alternative at `bar`, one of `count` that
    /// share a result
    pub(crate) fn under_alternative(&mut self, bar: Span, count: usize) {
        match &mut self.alternatives {
            Some(alternatives) => alternatives.bars.push(bar),
            None => {
                self.alternatives = Some(Alternatives {
                    bars: vec![bar],
                    count,
                });
            }
        }
    }

    /// The report as a diagnostic of `unit`
    pub(crate) fn resolve(&self, unit: UnitId) -> diag::Diag {
        let mut message = String::new();
        let _ = self.report.message(&mut message);
        let mut annotations = self.report.annotations();
        if let Some(alternatives) = &self.alternatives
            && alternatives.bars.len() < alternatives.count
        {
            annotations.extend(alternatives.bars.iter().map(|&span| Annotation {
                kind: AnnotationKind::Context,
                unit: None,
                span,
                message: "under this alternative".to_string(),
            }));
        }
        diag::Diag::new(
            self.report.severity(),
            resolve_span(unit, self.report.span()),
            message,
            annotations.into_iter().map(|annotation| diag::Annotation {
                kind: annotation.kind,
                span: resolve_span(annotation.unit.unwrap_or(unit), annotation.span),
                message: annotation.message,
            }),
            self.report
                .notes()
                .into_iter()
                .map(|(kind, message)| diag::Note { kind, message }),
            std::iter::empty(),
        )
    }
}

/// A span of `unit`, as a diagnostic's location
pub(crate) fn resolve_span(unit: UnitId, span: Span) -> SourceSpan {
    // A span a typelib omits is at the start of its first line
    let span = match span == INVALID_SPAN {
        true => Span::new(0, 0, 0),
        false => span,
    };
    SourceSpan::new(Some(unit), span)
}
