//! The playground's highlighting, diagnostics and type checking.
use crate::{
    hover::{self, Checked, Hover, Occurrence},
    typelibs::{self, typelibs},
};
use dolang::compile::{
    AnnotationKind, Diag, ErrorKind, NodeId, NoteKind, Severity, SourceSpan, Span, Unit, UnitId,
    typeck,
};
use dolang_ide::{Highlight, Reference};
use dolang_util::utf16::Offsets;
use serde::Serialize;
use std::{
    cell::{OnceCell, RefCell},
    collections::{HashMap, HashSet},
    path::Path,
};

thread_local! {
    /// The bundled typelibs, decoded as checks first need them and kept for the
    /// life of the page, so that every check borrows them.
    static TYPELIBS: RefCell<HashMap<&'static str, &'static typeck::Typelib<'static>>> =
        RefCell::new(HashMap::new());
}

#[derive(Serialize)]
pub(crate) struct TokenRange {
    pub from: usize,
    pub to: usize,
    pub kind: &'static str,
}
/// A problem the compiler or checker found, as `annotate-snippets` would show
/// it: where it is, what is labelled around it, notes, and fixes.
#[derive(Debug, Serialize)]
pub(crate) struct Diagnostic {
    pub from: usize,
    pub to: usize,
    /// `error`, `warning` or `lint`
    pub severity: &'static str,
    pub message: String,
    pub labels: Vec<Label>,
    pub notes: Vec<Note>,
    pub fixes: Vec<Fix>,
}

/// A labelled span: the cause of a diagnostic or context for it.
#[derive(Debug, Serialize)]
pub(crate) struct Label {
    pub primary: bool,
    /// May be empty, for a label that only marks its span
    pub message: String,
    pub at: Place,
}

/// Where a label is.
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub(crate) enum Place {
    /// In the source, as a UTF-16 range
    Here { from: usize, to: usize },
    /// In a bundled module, which has no text here
    Elsewhere {
        module: String,
        line: u32,
        column: u32,
    },
}

#[derive(Debug, Serialize)]
pub(crate) struct Note {
    /// `info` or `help`
    pub kind: &'static str,
    pub message: String,
}

/// A suggested change: replacing a UTF-16 range of the source with `insert`.
#[derive(Debug, Serialize)]
pub(crate) struct Fix {
    pub from: usize,
    pub to: usize,
    pub insert: String,
    pub title: String,
}

/// A type hint after a bound name: its checked type, which `edit` inserts
/// as an annotation where it can be written.
#[derive(Debug, Serialize)]
pub(crate) struct Hint {
    /// The UTF-16 offset where the name ends
    pub at: usize,
    pub label: String,
    /// The type in full, when the label cuts it short
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tooltip: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edit: Option<String>,
}

/// A span's UTF-16 range; all positions exposed to the editor are UTF-16.
fn range(offsets: &Offsets, unit: &Unit<'_>, span: Span) -> (usize, usize) {
    let range = unit.byte_range(span);
    (offsets.utf16(range.start), offsets.utf16(range.end))
}

/// Converts a diagnostic located in the source.
///
/// `foreign` places a span in another unit, which has no source here,
/// returning `None` for one in the source itself.
fn convert(
    offsets: &Offsets,
    unit: &Unit<'_>,
    diag: &Diag,
    foreign: impl Fn(&SourceSpan) -> Option<Place>,
) -> Diagnostic {
    let (from, to) = range(offsets, unit, diag.span().span());
    let here = |span: &SourceSpan| {
        let (from, to) = range(offsets, unit, span.span());
        Place::Here { from, to }
    };
    Diagnostic {
        from,
        to,
        severity: match diag.severity() {
            Severity::Error => "error",
            Severity::Warning => "warning",
            _ => "lint",
        },
        message: diag.message().to_string(),
        labels: (diag.annotations())
            .map(|annotation| {
                let span = annotation.span();
                Label {
                    primary: matches!(annotation.kind(), AnnotationKind::Primary),
                    message: annotation.message().to_string(),
                    at: foreign(&span).unwrap_or_else(|| here(&span)),
                }
            })
            .collect(),
        notes: (diag.notes())
            .map(|note| Note {
                kind: match note.kind() {
                    NoteKind::Help => "help",
                    _ => "info",
                },
                message: note.message().to_string(),
            })
            .collect(),
        // A change elsewhere can't be made here
        fixes: (diag.patches())
            .filter(|patch| foreign(&patch.span()).is_none())
            .map(|patch| {
                let (from, to) = range(offsets, unit, patch.span().span());
                Fix {
                    from,
                    to,
                    insert: patch.sub().to_owned(),
                    title: patch.message().to_owned(),
                }
            })
            .collect(),
    }
}

fn diagnostics(unit: &Unit<'_>, offsets: &Offsets) -> Vec<Diagnostic> {
    let mut result = Vec::new();
    for diag in unit.diagnostics() {
        assert!(
            diag.span().unit().is_none(),
            "playground diagnostics must be local"
        );
        result.push(convert(offsets, unit, &diag, |_| None));
    }
    result
}

/// Add the bundled typelibs of the modules `check` is missing, and those they
/// need in turn, each once. A module that isn't bundled is left for the check to
/// report.
fn add_bundled(
    cache: &mut HashMap<&'static str, &'static typeck::Typelib<'static>>,
    check: &mut typeck::Check<'_>,
) {
    let mut tried = HashSet::new();
    loop {
        let names: Vec<String> = (check.missing().into_iter())
            .filter(|name| !tried.contains(*name))
            .map(str::to_owned)
            .collect();
        if names.is_empty() {
            return;
        }
        for name in names {
            if let Some((name, bytes)) = typelibs().find(|(module, _)| *module == name) {
                let typelib = *cache.entry(name).or_insert_with(|| {
                    let typelib =
                        typeck::Typelib::read(bytes).expect("bundled typelibs are readable");
                    Box::leak(Box::new(typelib))
                });
                check
                    .typelib(typelib)
                    .expect("bundled typelibs check together");
            }
            tried.insert(name);
        }
    }
}

/// A playground source, compiled for highlighting and checking.
pub(crate) struct Analyzed {
    unit: Unit<'static>,
    offsets: Offsets,
    /// The tokens naming declarations, once hover needs them
    refs: OnceCell<Vec<Reference>>,
    /// What the check concluded, once checked
    checked: Option<Checked>,
}

impl Analyzed {
    pub(crate) fn new(source: String) -> Self {
        let mut config = super::config();
        config.recover(true).document(true).typecheck(true);
        let unit = config.unit(Path::new("playground.dol"), source);
        Self {
            offsets: Offsets::new(unit.source()),
            unit,
            refs: OnceCell::new(),
            checked: None,
        }
    }

    /// The source's tokens, classified for highlighting, in source order.
    pub(crate) fn tokens(&self) -> Vec<TokenRange> {
        let unit = &self.unit;
        let offsets = &self.offsets;
        let mut tokens = Vec::new();
        unit.tokens(&mut |token, span: Span, node: Option<NodeId>, context| {
            let (from, to) = range(offsets, unit, span);
            if from == to {
                return;
            }
            // Unlike the LSP, which leaves `Token::Delim` (`(`, `-`, etc.) and
            // `Token::Sigil` to the client's own syntax highlighting, the
            // playground has nothing else to fall back on, so they must be
            // classified here or they render unstyled.
            let kind = node.and_then(|id| unit.node(id)).map(|node| node.kind());
            let (highlight, _) = dolang_ide::classify(token, kind.as_ref(), context);
            tokens.push(TokenRange {
                from,
                to,
                kind: class_name(highlight),
            });
        });
        tokens.sort_by_key(|token| (token.from, token.to));
        tokens
    }

    /// The compiler's diagnostics.
    pub(crate) fn diagnostics(&self) -> Vec<Diagnostic> {
        diagnostics(&self.unit, &self.offsets)
    }

    /// Type checks the source against the bundled typelibs it imports,
    /// returning the diagnostics located in it, and keeps what the check
    /// concluded for hover.
    ///
    /// A source that failed to compile can't be checked and has none.  An
    /// import that isn't bundled is reported once, at the import.
    pub(crate) fn check(&mut self) -> Vec<Diagnostic> {
        let unit = &self.unit;
        let offsets = &self.offsets;
        let (result, checked) = TYPELIBS.with_borrow_mut(|cache| {
            let mut builder = typeck::Check::new();
            builder.analysis(true);
            typelibs::nominate(&mut builder);
            let id = match builder.unit(unit) {
                Ok(id) => id,
                Err(err) if matches!(err.kind(), ErrorKind::Fail) => return (Vec::new(), None),
                Err(err) => panic!("cannot check the playground's unit: {err}"),
            };
            add_bundled(cache, &mut builder);
            let check = builder.run();
            let mut result = Vec::new();
            for diag in check.diagnostics() {
                if diag.span().unit() == Some(id) {
                    let foreign = |span: &SourceSpan| foreign(&check, id, span);
                    result.push(convert(offsets, unit, diag, foreign));
                }
            }
            let name = check.name(id).map(str::to_owned);
            let checked = check.into_analysis().map(|analysis| Checked {
                unit: id,
                name,
                analysis,
            });
            (result, checked)
        });
        self.checked = checked;
        result
    }

    /// The type hints of the source's unannotated bindings, as
    /// [`dolang_ide::hints`] finds them, in source order. None before a
    /// check.
    pub(crate) fn hints(&self) -> Vec<Hint> {
        let Some(checked) = &self.checked else {
            return Vec::new();
        };
        let unit = &self.unit;
        (dolang_ide::hints(unit, &checked.ide(unit)).into_iter())
            .map(|hint| Hint {
                at: self.offsets.utf16(unit.byte_range(hint.name).end),
                label: hint.label,
                tooltip: hint.tooltip,
                edit: hint.edit,
            })
            .collect()
    }

    fn refs(&self) -> &[Reference] {
        self.refs.get_or_init(|| dolang_ide::references(&self.unit))
    }

    /// The names of the declaration that the name at the UTF-16 offset
    /// `pos` names, that one included, or none if nothing there names a
    /// declaration.
    pub(crate) fn occurrences(&self, pos: usize) -> Vec<Occurrence> {
        hover::occurrences(&self.unit, &self.offsets, self.refs(), pos)
    }

    /// What hover shows at the UTF-16 offsets `from` to `to`: a position when
    /// they're equal, else a range. Before a check, only what the source
    /// declares.
    pub(crate) fn hover(&self, from: usize, to: usize) -> Option<Hover> {
        let refs = self.refs();
        hover::hover(
            &self.unit,
            &self.offsets,
            refs,
            self.checked.as_ref(),
            from,
            to,
        )
    }
}

/// Where a span in a unit other than `id` lies.
fn foreign(check: &typeck::Checked, id: UnitId, span: &SourceSpan) -> Option<Place> {
    let unit = span.unit().filter(|&unit| unit != id)?;
    let start = span.span().start();
    Some(Place::Elsewhere {
        module: check.name(unit)?.to_owned(),
        line: start.line_number(),
        column: start.column_number(),
    })
}

/// The page's class for a highlight
fn class_name(highlight: Highlight) -> &'static str {
    match highlight {
        Highlight::Annotation => "annotation",
        Highlight::TypeParameter => "type-parameter",
        Highlight::Comment => "comment",
        Highlight::Constant => "constant",
        Highlight::Punctuation => "punctuation",
        Highlight::Sigil => "sigil",
        Highlight::String => "string",
        Highlight::Function => "function",
        Highlight::Property => "property",
        Highlight::Namespace => "namespace",
        Highlight::Keyword => "keyword",
        Highlight::Number => "number",
        Highlight::Operator => "operator",
        Highlight::Type => "type",
        Highlight::Class => "class",
        Highlight::Parameter => "parameter",
        Highlight::Variable => "variable",
    }
}
