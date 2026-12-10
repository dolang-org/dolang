//! The checker's diagnostics, which locate spans by line and column, so a unit
//! checked without its source is reported like any other.

use crate::diag::INVALID_SPAN;
use std::fmt::{self, Write};

use rustc_hash::FxHashMap;
use std::collections::hash_map::Entry;

use super::r#type::UnitId;
use crate::diag::{self, AnnotationKind, NoteKind, Severity, SourceSpan, Span};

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

    /// The report as made under alternatives that share a result
    fn under_alternatives(&mut self) -> Option<&mut UnderAlternatives> {
        None
    }
}

/// A report about a result alternatives share, made under some of them. Each
/// alternative elaborates the result on its own, so [`merge_alternatives`] combines
/// the same report made under several.
pub(crate) struct UnderAlternatives {
    inner: Diag,
    /// The `|` of each alternative under which the report is made
    bars: Vec<Span>,
    /// How many alternatives share the result
    count: usize,
}

/// Stands in for a report while it's moved
struct Moved;

impl Report for Moved {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn span(&self) -> Span {
        INVALID_SPAN
    }

    fn message(&self, _w: &mut dyn Write) -> fmt::Result {
        Ok(())
    }
}

impl Report for UnderAlternatives {
    fn severity(&self) -> Severity {
        self.inner.0.severity()
    }

    fn span(&self) -> Span {
        self.inner.0.span()
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        self.inner.0.message(w)
    }

    /// The alternatives it's made under, unless that's all of them
    fn annotations(&self) -> Vec<Annotation> {
        let mut annotations = self.inner.0.annotations();
        if self.bars.len() < self.count {
            annotations.extend(self.bars.iter().map(|&span| Annotation {
                kind: AnnotationKind::Context,
                unit: None,
                span,
                message: "under this alternative".to_string(),
            }));
        }
        annotations
    }

    fn notes(&self) -> Vec<(NoteKind, String)> {
        self.inner.0.notes()
    }

    fn under_alternatives(&mut self) -> Option<&mut UnderAlternatives> {
        Some(self)
    }
}

/// Combine each report made under several alternatives that share a result into the
/// first of them.
pub(crate) fn merge_alternatives(diags: &mut Vec<UnitDiag>) {
    let mut first: FxHashMap<(UnitId, Span, String), usize> = FxHashMap::default();
    let mut kept = Vec::with_capacity(diags.len());
    for (unit, mut diag) in diags.drain(..) {
        let Some(under) = diag.0.under_alternatives() else {
            kept.push((unit, diag));
            continue;
        };
        let mut message = String::new();
        let _ = under.message(&mut message);
        match first.entry((unit, under.span(), message)) {
            Entry::Occupied(entry) => {
                let bars = std::mem::take(&mut under.bars);
                let (_, earlier) = &mut kept[*entry.get()];
                let earlier: &mut Diag = earlier;
                let earlier = earlier
                    .0
                    .under_alternatives()
                    .expect("only reports under alternatives are merged");
                earlier.bars.extend(bars);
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

pub(crate) struct Diag(Box<dyn Report + Send>);

impl Diag {
    pub(crate) fn new(info: impl Report + Send + 'static) -> Self {
        Self(Box::new(info))
    }

    pub(crate) fn span(&self) -> Span {
        self.0.span()
    }

    /// Mark the report as made under the alternative at `bar`, one of `count` that
    /// share a result
    pub(crate) fn under_alternative(&mut self, bar: Span, count: usize) {
        let inner = std::mem::replace(self, Diag::new(Moved));
        *self = Diag::new(UnderAlternatives {
            inner,
            bars: vec![bar],
            count,
        });
    }

    /// The report as a diagnostic of `unit`
    pub(crate) fn resolve(&self, unit: UnitId) -> diag::Diag {
        let mut message = String::new();
        let _ = self.0.message(&mut message);
        diag::Diag::new(
            self.0.severity(),
            resolve_span(unit, self.0.span()),
            message,
            self.0
                .annotations()
                .into_iter()
                .map(|annotation| diag::Annotation {
                    kind: annotation.kind,
                    span: resolve_span(annotation.unit.unwrap_or(unit), annotation.span),
                    message: annotation.message,
                }),
            self.0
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
