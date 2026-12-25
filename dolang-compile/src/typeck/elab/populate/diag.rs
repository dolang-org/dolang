//! Diagnostics emitted during database population.

use std::fmt::{self, Write};

use super::{MAX_BINDERS, MAX_TYPE_DEPTH};
use crate::{
    diag::{NoteKind, Severity, Span},
    typeck::report::Report,
};

/// A generic declaration applied to too few type arguments
pub(super) struct MissingTypeArgs {
    pub(super) span: Span,
    pub(super) names: String,
}

impl Report for MissingTypeArgs {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(w, "missing type arguments for {}", self.names)
    }

    fn span(&self) -> Span {
        self.span
    }
}

/// A binder default that reaches itself through an omitted type argument
pub(super) struct CyclicDefault {
    pub(super) span: Span,
    pub(super) name: String,
}

impl Report for CyclicDefault {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(
            w,
            "the default of `{}` refers to itself through an omitted type argument",
            self.name
        )
    }

    fn span(&self) -> Span {
        self.span
    }
}

/// A generic declaration named without the type arguments it needs
pub(super) struct BareGeneric {
    pub(super) span: Span,
    pub(super) name: String,
}

impl Report for BareGeneric {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(w, "`{}` needs type arguments", self.name)
    }

    fn span(&self) -> Span {
        self.span
    }
}

/// An item of a tuple form that may admit keyed items: a bare `...` when `open`,
/// and otherwise an inclusion
pub(super) struct KeyedInclusion {
    pub(super) span: Span,
    pub(super) open: bool,
}

impl Report for KeyedInclusion {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        match self.open {
            true => write!(w, "`...` admits keyed items, which a tuple type can't hold"),
            false => write!(
                w,
                "included schema may have keyed items, which a tuple type can't hold"
            ),
        }
    }

    fn span(&self) -> Span {
        self.span
    }

    fn notes(&self) -> Vec<(NoteKind, String)> {
        let note = match self.open {
            true => "`(*)` is a tuple of any positional items",
            false => {
                "a keyed item makes a `Pack`; to include keyed items without one, write `Pack[...{...}]`"
            }
        };
        vec![(NoteKind::Help, note.to_owned())]
    }
}

pub(super) struct InheritanceCycle(pub(super) Span);

impl Report for InheritanceCycle {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(w, "class inherits from itself")
    }

    fn span(&self) -> Span {
        self.0
    }
}

pub(super) struct TooManyBinders(pub(super) Span);

impl Report for TooManyBinders {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(
            w,
            "declaration has more than {MAX_BINDERS} binders, counting those it captures"
        )
    }

    fn span(&self) -> Span {
        self.0
    }
}

pub(super) struct TypeTooDeep(pub(super) Span);

impl Report for TypeTooDeep {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(w, "type is nested more than {MAX_TYPE_DEPTH} deep")
    }

    fn span(&self) -> Span {
        self.0
    }
}
