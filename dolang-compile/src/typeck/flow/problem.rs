//! What the reporting pass diagnoses.

use std::fmt::{self, Write};

use crate::{
    diag::{AnnotationKind, NoteKind, Severity, Span},
    typeck::{
        cfg::{ElseKind, EscapeKind},
        report::{Annotation, Report},
        types::Shown,
    },
};

/// A diagnosed problem, with the types it names rendered
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Problem {
    /// An argument that doesn't fit its parameter, whose type is shown when it's
    /// known, with notes for each deeper part of it that doesn't fit: what
    /// doesn't fit, then each type found around it
    Argument {
        span: Span,
        found: Shown,
        expected: Option<Shown>,
        causes: Vec<Vec<String>>,
        /// The calls that wrote what a `do` block's output doesn't fit
        written: Vec<Span>,
    },
    /// A call whose input or output doesn't fit its callee's, shown as an
    /// argument that doesn't fit its parameter is
    Io {
        span: Span,
        io: Io,
        found: Shown,
        expected: Option<Shown>,
        causes: Vec<Vec<String>>,
    },
    /// A call that doesn't pass one of its callee's required parameters
    MissingArgument(Span),
    /// An argument the callee has no parameter for
    ExtraArgument(Span),
    /// A call that doesn't fit its callee in some other way
    Call {
        span: Span,
        callee: String,
        /// Why, where the arguments a rest takes fit no case of its schema
        /// family
        causes: Vec<String>,
    },
    /// A call none of its callee's overloads accepts, with a note for each
    /// overload saying why
    NoOverload {
        span: Span,
        callee: Option<String>,
        notes: Vec<String>,
    },
    /// A call several of its callee's overloads accept, with nothing dynamic in
    /// what it passes to excuse it
    AmbiguousCall {
        span: Span,
        callee: Option<String>,
        survivors: Vec<String>,
    },
    /// An overloaded value related to a function type whose parameters several
    /// of its overloads take, with nothing dynamic in them to excuse it
    AmbiguousValue {
        span: Span,
        value: Option<String>,
        expected: Shown,
        survivors: Vec<String>,
    },
    /// A call whose types index a schema with a key that may be one of its
    /// positions' indexes
    Conflict(Span),
    /// A call whose types select by a key its schema doesn't admit
    Unadmitted {
        span: Span,
        key: Shown,
    },
    /// A call whose types remove an item its schema requires
    Required {
        span: Span,
        key: Shown,
    },
    /// A call whose types insert a second item where its schema admits one
    Unrepeatable {
        span: Span,
        key: Shown,
    },
    /// A call whose types insert or remove a position, shifting positions its
    /// schema doesn't let move
    Shifted {
        span: Span,
        key: Shown,
    },
    /// A call whose types append a position to a schema with no rest position
    Unextendable(Span),
    /// A value that doesn't fit what its use requires of it
    Misfit {
        span: Span,
        found: Shown,
        misfit: Misfit,
    },
    /// A value spread into a sequence that may have a keyed item
    KeyedSpread {
        span: Span,
        found: Shown,
        item: String,
    },
    /// A value spread into a dict that may have a positional item
    PositionalSpread {
        span: Span,
        found: Shown,
        item: String,
    },
    /// A pattern that can't unpack a value of the type found
    Impossible {
        span: Span,
        found: Shown,
    },
    /// A refutable pattern unpacking a value whose type, or some members of it,
    /// has no `(unpack)`: those values fail to match at run time. At the
    /// severity the unit's settings give it.
    NeverUnpacks {
        span: Span,
        found: Shown,
        severity: Severity,
    },
    /// A value that doesn't fit a variable's annotation, or a function's declared
    /// result
    Annotation {
        span: Span,
        found: Shown,
        annotation: Shown,
        result: bool,
    },
    /// A value that doesn't fit the type it's cast to
    Cast {
        span: Span,
        found: Shown,
        ty: Shown,
    },
    /// An unchecked cast whose value can be shown to fit its type
    Assertion {
        span: Span,
        ty: Shown,
    },
    /// An empty collection whose type nothing determines
    Undetermined(Span),
    /// A default that neither fits its variable's annotation nor is a sentinel
    Default {
        span: Span,
        found: Shown,
        annotation: Shown,
    },
    /// A member the receiver doesn't have, or alternatives of the union `within`
    /// don't, with a note for each reason a `(get)` or `(set)` fallback refused
    /// its name
    MissingMember {
        span: Span,
        receivers: Vec<Shown>,
        within: Option<Shown>,
        name: String,
        reasons: Vec<String>,
    },
    /// A member used in a way its kind doesn't allow
    MemberUse {
        span: Span,
        name: String,
        misuse: MemberUse,
    },
    /// An abstract class instantiated
    Abstract {
        span: Span,
        class: String,
    },
    /// `impl(Type).(call)` passed a class with its own `(call)`, outside the class
    BypassedFactory {
        span: Span,
        class: String,
    },
    /// An item a checked module doesn't export
    MissingExport {
        span: Span,
        module: String,
        item: String,
    },
    /// A value given to a variable, or returned from a function, outside the
    /// function that declares a binder its type holds
    Escaped {
        span: Span,
        found: Shown,
        /// The binder, unless it is the whole type
        binder: Option<Shown>,
    },
    /// A variable read where it may not be assigned yet
    Unassigned {
        span: Span,
        name: String,
        definitely: bool,
    },
    /// An `(init)`'s receiver becoming observable while one of its fields doesn't
    /// fit the field's annotation
    Uninitialized {
        span: Span,
        field: String,
        found: Shown,
        annotation: Shown,
        kind: EscapeKind,
    },
    /// An `(init)`'s receiver becoming observable before one of its class's
    /// superclasses is initialized
    SuperUninitialized {
        span: Span,
        class: String,
        kind: EscapeKind,
    },
    /// Code that can't run because the call at `call` never returns. Where the
    /// two are the same, what can't run is what uses the call's result.
    Unreachable {
        span: Span,
        call: Span,
    },
    ElseFallthrough {
        span: Span,
        kind: ElseKind,
    },
    /// An irrefutable pattern that some value of its type doesn't match, by
    /// whether it may lack an item the pattern requires or have one it doesn't
    /// take, with a note giving an example, at the severity the unit's settings
    /// give it
    Unguaranteed {
        span: Span,
        found: Shown,
        missing: bool,
        note: String,
        severity: Severity,
    },
    /// An `@def` overload, at its name, admitting a call its implementation's
    /// parameters may not take, as an example call
    OverloadUncovered {
        span: Span,
        missing: bool,
        example: String,
    },
    /// What checking an overloaded function's body under some of its `@def`
    /// overloads found, by their names, but not under all of them
    UnderOverload {
        problem: Box<Problem>,
        overloads: Vec<Span>,
    },
}

/// How a member is misused
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MemberUse {
    /// Reading a property without a getter
    Read,
    /// Writing a property without a setter
    Write,
    /// Assigning to a method
    Method,
    /// Assigning to a module's re-export of a module
    Module,
}

/// A call's input or its output
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Io {
    Input,
    Output,
}

impl fmt::Display for Io {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Io::Input => "input",
            Io::Output => "output",
        })
    }
}

/// What a value is required to be
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Misfit {
    /// A part of a binary string
    Binary,
    /// A format specification's width or precision
    Int,
    /// A computed key in a record literal
    Sym,
    Spreadable,
    Unpackable,
    /// A part of an unquoted word
    Verbatim,
    /// The class object `impl(Type).(call)` constructs
    Class,
}

impl Report for Problem {
    fn span(&self) -> Span {
        match *self {
            Problem::Argument { span, .. }
            | Problem::Io { span, .. }
            | Problem::MissingArgument(span)
            | Problem::ExtraArgument(span)
            | Problem::Call { span, .. }
            | Problem::NoOverload { span, .. }
            | Problem::AmbiguousCall { span, .. }
            | Problem::AmbiguousValue { span, .. }
            | Problem::Conflict(span)
            | Problem::Undetermined(span)
            | Problem::Unadmitted { span, .. }
            | Problem::Required { span, .. }
            | Problem::Unrepeatable { span, .. }
            | Problem::Shifted { span, .. }
            | Problem::Unextendable(span)
            | Problem::Misfit { span, .. }
            | Problem::KeyedSpread { span, .. }
            | Problem::PositionalSpread { span, .. }
            | Problem::Impossible { span, .. }
            | Problem::NeverUnpacks { span, .. }
            | Problem::Annotation { span, .. }
            | Problem::Cast { span, .. }
            | Problem::Assertion { span, .. }
            | Problem::Default { span, .. }
            | Problem::MissingMember { span, .. }
            | Problem::MemberUse { span, .. }
            | Problem::Abstract { span, .. }
            | Problem::BypassedFactory { span, .. }
            | Problem::MissingExport { span, .. }
            | Problem::Escaped { span, .. }
            | Problem::Unassigned { span, .. }
            | Problem::Uninitialized { span, .. }
            | Problem::SuperUninitialized { span, .. }
            | Problem::Unreachable { span, .. }
            | Problem::ElseFallthrough { span, .. }
            | Problem::Unguaranteed { span, .. }
            | Problem::OverloadUncovered { span, .. } => span,
            Problem::UnderOverload { ref problem, .. } => problem.span(),
        }
    }

    fn severity(&self) -> Severity {
        match self {
            Self::UnderOverload { problem, .. } => problem.severity(),
            Self::Assertion { .. } | Self::Unreachable { .. } | Self::ElseFallthrough { .. } => {
                Severity::Warning
            }
            Self::Unguaranteed { severity, .. } | Self::NeverUnpacks { severity, .. } => *severity,
            _ => Severity::Error,
        }
    }

    fn annotations(&self) -> Vec<Annotation> {
        match self {
            Problem::UnderOverload { problem, overloads } => {
                let mut annotations = problem.annotations();
                annotations.extend(overloads.iter().map(|&span| Annotation {
                    kind: AnnotationKind::Context,
                    unit: None,
                    span,
                    message: "checked under this overload".to_owned(),
                }));
                annotations
            }
            Problem::Argument { written, .. } => written
                .iter()
                .map(|&span| Annotation {
                    kind: AnnotationKind::Context,
                    unit: None,
                    span,
                    message: "written here".to_owned(),
                })
                .collect(),
            &Problem::Unreachable { span, call } if span != call => vec![Annotation {
                kind: AnnotationKind::Context,
                unit: None,
                span: call,
                message: "any code after this call is unreachable".to_owned(),
            }],
            _ => Vec::new(),
        }
    }

    fn notes(&self) -> Vec<(NoteKind, String)> {
        match self {
            Problem::UnderOverload { problem, .. } => problem.notes(),
            Problem::OverloadUncovered { example, .. } => vec![(
                NoteKind::Info,
                format!("the overload admits a call that {example}"),
            )],
            Problem::Argument { causes, .. } | Problem::Io { causes, .. } => causes
                .iter()
                .flatten()
                .map(|note| (NoteKind::Info, note.clone()))
                .collect(),
            Problem::Call { causes: notes, .. } | Problem::NoOverload { notes, .. } => notes
                .iter()
                .map(|note| (NoteKind::Info, note.clone()))
                .collect(),
            Problem::MissingMember { reasons, .. } => reasons
                .iter()
                .map(|reason| (NoteKind::Info, reason.clone()))
                .collect(),
            Problem::Unguaranteed { note, .. } => vec![(NoteKind::Info, note.clone())],
            Problem::NeverUnpacks { .. } => vec![(
                NoteKind::Help,
                "test the type first, as in `Array(...)`, or match it in an earlier arm".to_owned(),
            )],
            Problem::Misfit {
                misfit: Misfit::Verbatim,
                ..
            } => vec![(
                NoteKind::Help,
                "to insert its `str` form, quote the word or convert the value with `str`"
                    .to_owned(),
            )],
            Problem::Undetermined(_) => vec![(
                NoteKind::Help,
                "annotate what it's bound to, or cast it with `@`".to_owned(),
            )],
            Problem::KeyedSpread { .. } => vec![(
                NoteKind::Help,
                "spread its `.iter()` for `(key, value)` pairs".to_owned(),
            )],
            Problem::PositionalSpread { .. } => vec![(
                NoteKind::Help,
                "a dict holds only keyed items; for positional ones, make a record, as in \
                 `Record source`"
                    .to_owned(),
            )],
            Problem::AmbiguousCall { survivors, .. } => survivors
                .iter()
                .map(|survivor| (NoteKind::Info, format!("`{survivor}` accepts them")))
                .collect(),
            Problem::AmbiguousValue { survivors, .. } => survivors
                .iter()
                .map(|survivor| (NoteKind::Info, format!("`{survivor}` takes them")))
                .chain([(
                    NoteKind::Help,
                    "only its parameters choose an overload, never the result expected of it"
                        .to_owned(),
                )])
                .collect(),
            _ => Vec::new(),
        }
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        match self {
            Problem::UnderOverload { problem, .. } => problem.message(w),
            Problem::OverloadUncovered { missing: true, .. } => write!(
                w,
                "this overload admits calls that don't pass every parameter the implementation requires"
            ),
            Problem::OverloadUncovered { missing: false, .. } => write!(
                w,
                "this overload admits calls passing an argument the implementation has no parameter for"
            ),
            // Where the argument's type and the parameter's look alike, only the
            // causes show what doesn't fit
            Problem::Argument {
                found,
                expected: Some(expected),
                ..
            } if found != expected => write!(w, "expected {expected}, found {found}"),
            Problem::Argument { found, .. } => write!(w, "{found} does not fit this parameter"),
            // What's expected of an input or output may be the callee's own,
            // which says which it is
            Problem::Io {
                found,
                expected: Some(expected @ Shown::Channel { .. }),
                ..
            } if found != expected => write!(w, "expected {expected}, found {found}"),
            Problem::Io {
                io,
                found,
                expected: Some(expected),
                ..
            } if found != expected => write!(w, "expected {io} {expected}, found {found}"),
            Problem::Io { io, found, .. } => write!(w, "{io} {found} does not fit this call"),
            Problem::MissingArgument(_) => write!(w, "this call is missing an argument"),
            Problem::ExtraArgument(_) => write!(w, "the callee takes no such argument"),
            Problem::Call { callee, .. } => write!(w, "this call does not fit `{callee}`"),
            Problem::NoOverload {
                callee: Some(callee),
                ..
            } => write!(w, "no overload of `{callee}` accepts these arguments"),
            Problem::NoOverload { callee: None, .. } => {
                write!(w, "no overload accepts these arguments")
            }
            Problem::AmbiguousCall {
                callee: Some(callee),
                ..
            } => write!(w, "several overloads of `{callee}` accept these arguments"),
            Problem::AmbiguousCall { callee: None, .. } => {
                write!(w, "several overloads accept these arguments")
            }
            Problem::AmbiguousValue {
                value: Some(value),
                expected,
                ..
            } => write!(
                w,
                "several overloads of `{value}` take the parameters of {expected}"
            ),
            Problem::AmbiguousValue {
                value: None,
                expected,
                ..
            } => write!(w, "several overloads take the parameters of {expected}"),
            Problem::Undetermined(_) => {
                write!(w, "nothing determines the type of this empty collection")
            }
            Problem::Conflict(_) => write!(
                w,
                "this call indexes a schema with a key that may be one of its positions' indexes"
            ),
            Problem::Unadmitted { key, .. } => {
                write!(
                    w,
                    "this call selects by {key}, which isn't one of the schema's keys"
                )
            }
            Problem::Required { key, .. } => {
                write!(w, "this call removes the required item at {key}")
            }
            Problem::Unrepeatable { key, .. } => {
                write!(
                    w,
                    "this call inserts at {key}, where the schema admits only one item"
                )
            }
            Problem::Shifted { key, .. } => {
                write!(
                    w,
                    "this call inserts or removes at {key}, shifting positions the schema doesn't let move"
                )
            }
            Problem::Unextendable(_) => {
                write!(
                    w,
                    "this call appends a position, which the schema has no rest for"
                )
            }
            Problem::Misfit { found, misfit, .. } => {
                let required = match misfit {
                    Misfit::Binary => "binary",
                    Misfit::Int => "an `Int`",
                    Misfit::Sym => "a `Sym`",
                    Misfit::Spreadable => "spreadable",
                    Misfit::Unpackable => "unpackable",
                    Misfit::Verbatim => "`Verbatim`",
                    Misfit::Class => "a class's own object",
                };
                write!(w, "{found} is not {required}")
            }
            Problem::KeyedSpread { found, item, .. } => {
                write!(w, "a sequence can't take {item}, which {found} spreads")
            }
            Problem::PositionalSpread { found, item, .. } => {
                write!(w, "a dict can't take {item}, which {found} spreads")
            }
            Problem::Impossible { found, .. } => {
                write!(w, "{found} can never unpack as this pattern")
            }
            Problem::NeverUnpacks { found, .. } => {
                write!(
                    w,
                    "{found} is not unpackable, so this pattern never matches it"
                )
            }
            Problem::Unguaranteed {
                found,
                missing: true,
                ..
            } => write!(w, "{found} may lack an item this pattern requires"),
            Problem::Unguaranteed {
                found,
                missing: false,
                ..
            } => write!(w, "{found} may have an item this pattern doesn't take"),
            Problem::Annotation {
                found,
                annotation,
                result: false,
                ..
            } => write!(w, "{found} does not fit the annotation {annotation}"),
            Problem::Annotation {
                found,
                annotation,
                result: true,
                ..
            } => write!(w, "{found} does not fit the declared result {annotation}"),
            Problem::Cast { found, ty, .. } => {
                write!(w, "{found} does not fit the cast's type {ty}")
            }
            Problem::Assertion { ty, .. } => {
                write!(w, "this value fits {ty}, so `@` suffices")
            }
            Problem::Default {
                found, annotation, ..
            } => write!(
                w,
                "default {found} does not fit the annotation {annotation}, and isn't a `nil` or symbol sentinel"
            ),
            Problem::MissingMember {
                receivers,
                within,
                name,
                ..
            } => {
                let quoted: Vec<_> = receivers.iter().map(Shown::to_string).collect();
                let receivers = match &quoted[..] {
                    [.., last] if quoted.len() > 1 => {
                        format!("{} and {last}", quoted[..quoted.len() - 1].join(", "))
                    }
                    _ => quoted.concat(),
                };
                let has = if quoted.len() > 1 { "have" } else { "has" };
                match within {
                    Some(within) => write!(w, "{receivers} in {within} {has} no member `{name}`"),
                    None => write!(w, "{receivers} {has} no member `{name}`"),
                }
            }
            Problem::MemberUse { name, misuse, .. } => match misuse {
                MemberUse::Read => write!(w, "`{name}` has no getter"),
                MemberUse::Write => write!(w, "`{name}` has no setter"),
                MemberUse::Method => write!(w, "`{name}` is a method, which can't be assigned"),
                MemberUse::Module => write!(w, "`{name}` is a module, which can't be assigned"),
            },
            Problem::Abstract { class, .. } => write!(w, "`{class}` is abstract"),
            Problem::BypassedFactory { class, .. } => write!(
                w,
                "`impl(Type).(call)` bypasses `{class}`'s `(call)`, which only `{class}` itself may do"
            ),
            Problem::MissingExport { module, item, .. } => {
                write!(w, "module `{module}` has no export `{item}`")
            }
            Problem::Escaped { found, binder, .. } => {
                write!(w, "this value's type ")?;
                match binder {
                    Some(binder) => write!(w, "{found} holds {binder}")?,
                    None => write!(w, "is {found}")?,
                }
                write!(
                    w,
                    ", which exists only inside the function that declares it"
                )
            }
            Problem::Unassigned {
                name,
                definitely: true,
                ..
            } => write!(w, "`{name}` is read before it is assigned"),
            Problem::Unassigned {
                name,
                definitely: false,
                ..
            } => write!(w, "`{name}` may be read before it is assigned"),
            Problem::Uninitialized {
                field,
                found,
                annotation,
                kind,
                ..
            } => {
                let event = kind.event();
                write!(
                    w,
                    "{event} while field `{field}` is {found}, which doesn't fit {annotation}"
                )
            }
            Problem::SuperUninitialized { class, kind, .. } => {
                let event = kind.event();
                write!(w, "{event} before superclass `{class}` is initialized")
            }
            Problem::Unreachable { span, call } if span == call => {
                write!(w, "this call never returns, so its result is never used")
            }
            Problem::Unreachable { .. } => write!(w, "unreachable code"),
            Problem::ElseFallthrough { kind, .. } => {
                write!(w, "`{}` else block may not diverge", kind.keyword())
            }
        }
    }
}

impl EscapeKind {
    /// How the receiver becomes observable, as a diagnostic's sentence begins
    fn event(self) -> &'static str {
        match self {
            EscapeKind::Use => "`self` escapes",
            EscapeKind::Return => "`(init)` returns",
            EscapeKind::Capture => "a function capturing `self` is created",
            EscapeKind::Default => "`self` escapes from the default `(init)`",
        }
    }
}
