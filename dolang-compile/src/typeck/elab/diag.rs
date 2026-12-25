//! Diagnostics and reporting helpers shared across multiple elaboration passes.

use std::fmt::{self, Write};

use super::{DeclNode, Tables, UnitDiag, surface::Quantifier};
use crate::{
    diag::{AnnotationKind, Severity, Span},
    typeck::{
        report::{Annotation, Report},
        types::DeclId,
    },
};

pub(super) struct MissingExport {
    pub(super) span: Span,
    pub(super) module: String,
    pub(super) item: String,
}

impl Report for MissingExport {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(w, "module `{}` has no export `{}`", self.module, self.item)
    }

    fn span(&self) -> Span {
        self.span
    }
}

/// A note of where something was declared, when in the same unit
pub(super) fn declared_here(declared: Option<Span>) -> Vec<Annotation> {
    declared
        .map(|span| Annotation {
            kind: AnnotationKind::Context,
            unit: None,
            span,
            message: "declared here".to_owned(),
        })
        .into_iter()
        .collect()
}

/// A channel written on a getter or setter that doesn't admit `Value`
pub(super) struct AccessorChannel {
    pub(super) span: Span,
    pub(super) setter: bool,
    pub(super) input: bool,
}

impl Report for AccessorChannel {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        let accessor = if self.setter { "setter" } else { "getter" };
        let channel = if self.input { "input" } else { "output" };
        write!(
            w,
            "a {accessor}'s {channel} must be `Value`: a {accessor} runs without its caller's channels"
        )
    }

    fn span(&self) -> Span {
        self.span
    }
}

/// Mark the reports made since `mark` as made under the alternative whose binders
/// `quantifier` declares, if other alternatives share its result.
pub(crate) fn under_alternative(
    tables: &Tables<'_>,
    quantifier: DeclId,
    diags: &mut [UnitDiag],
    mark: usize,
) {
    let Some(DeclNode::Quantifier(Quantifier {
        shared: Some((bar, count)),
        ..
    })) = tables.decl(quantifier).surface()
    else {
        return;
    };
    for (_, diag) in &mut diags[mark..] {
        diag.under_alternative(*bar, *count);
    }
}
