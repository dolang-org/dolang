//! Well-formedness of settled decorated members and their channels.

use std::fmt::{self, Write};

use rustc_hash::{FxHashMap, FxHashSet};

use super::{
    AccessorChannel, DeclNode, Tables, UnitDiag, Unresolved, interface, primary_method,
    quote::Unquotable,
    sig::{self, Form},
    wellformed::{Check, Verdict},
};
use crate::{
    diag::{NoteKind, Severity, Span},
    typeck::{
        report::Report,
        settings::Level,
        solver::Residual,
        types::{Database, DeclId, SettledMember, Type, UnitId, UnitSpan},
    },
};

/// ([`sig::settles`]), that didn't settle is diagnosed if it's in `cycles`, its
/// region blocked on its own declaration; otherwise, in a strict unit, it's
/// undecided, since its value is of unknown type. One in `unquotable`, a public
/// declaration whose decorators gave what no typelib can write, is diagnosed at
/// its first decorator.
pub(crate) fn settled_members(
    db: &Database,
    tables: &Tables<'_>,
    unit: UnitId,
    cycles: &FxHashSet<DeclId>,
    unquotable: &FxHashMap<DeclId, (Span, Unquotable)>,
    diags: &mut Vec<UnitDiag>,
) -> Vec<Unresolved> {
    let report = tables.info(unit).settings.undecided() != Level::Quiet;
    let mut check = Check {
        db,
        tables,
        diags,
        unresolved: Vec::new(),
    };
    for id in tables.unit_decl_ids(unit) {
        let (what, accessor) = match tables.surface(id) {
            DeclNode::Methods(methods) => {
                let primary = primary_method(methods);
                match sig::method_form(tables, primary) {
                    Form::Getter { decorated: true } => ("getter", Some(false)),
                    Form::Setter { decorated: true } => ("setter", Some(true)),
                    Form::Decorated => ("method", None),
                    Form::Plain | Form::Getter { .. } | Form::Setter { .. } => continue,
                }
            }
            DeclNode::Defs(_) if sig::settles(tables, id) => ("def", None),
            DeclNode::Class(_) if sig::settles(tables, id) => ("class", None),
            _ => continue,
        };
        let span = db.declaration(id).source.span;
        let Some(settled) = db.settled(id) else {
            // Its value is of unknown type
            if cycles.contains(&id) {
                let diag = SettledCycle {
                    span: span.span,
                    what,
                };
                check.report(Verdict::Fails, span, diag);
            } else if report {
                let residual = Residual::Unsupported("decorators that don't settle");
                check.unresolved.push(Unresolved { span, residual });
            }
            continue;
        };
        // What a typelib can't write is unknown, whatever it is
        if let Some(&(decorator, why)) = unquotable.get(&id) {
            let why = match why {
                Unquotable::Form(form) => Ok(form),
                Unquotable::Private(private) => {
                    let declaration = tables.decl(private);
                    let name = declaration
                        .name
                        .map_or("", |name| tables.name(declaration.unit, name));
                    Err((interface::kind_word(declaration.kind), name.to_owned()))
                }
            };
            let diag = UnquotableResult {
                span: decorator,
                what,
                why,
            };
            let span = UnitSpan {
                unit,
                span: decorator,
            };
            check.report(Verdict::Fails, span, diag);
            continue;
        }
        let ty = match settled {
            // An export's value may be anything
            SettledMember::Declared(_) => continue,
            SettledMember::Method(ty) => ty,
            // What's unknown may be a function
            SettledMember::Value(ty) if matches!(db.ty(ty), Type::Unknown(_)) => continue,
            SettledMember::Value(_) => {
                let diag = SettledValue {
                    span: span.span,
                    what,
                };
                check.report(Verdict::Fails, span, diag);
                continue;
            }
        };
        // Its channels may name its own binders, which a check can't hold
        let (Some(setter), Type::Function(function)) = (accessor, db.ty(ty)) else {
            continue;
        };
        let class = tables.decl(id).outer.map(|(class, _)| class);
        let channels = [(true, function.input), (false, function.output)];
        for (input, channel) in channels {
            let Some(channel) = channel else {
                continue;
            };
            let verdict = check.relate(class, db.top(), channel);
            let diag = AccessorChannel {
                span: span.span,
                setter,
                input,
            };
            check.report(verdict, span, diag);
        }
    }
    check.unresolved
}

/// A decorated method whose decorators give something other than a function,
/// which the class can't install, or an overloaded def whose implementation's
/// do, which its overloads can't describe
struct SettledValue {
    span: Span,
    /// What's decorated: a method, getter, setter or overloaded def
    what: &'static str,
}

impl Report for SettledValue {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(w, "a {}'s decorators must give a function", self.what)
    }

    fn span(&self) -> Span {
        self.span
    }
}

/// A decorated method or export whose decorators reach its own declaration,
/// through those of others or not, so they can't settle
struct SettledCycle {
    span: Span,
    /// What's decorated: a method, getter, setter, def or class
    what: &'static str,
}

impl Report for SettledCycle {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        write!(w, "a {}'s decorators depend on what they give", self.what)
    }

    fn span(&self) -> Span {
        self.span
    }
}

/// A public decorated declaration whose decorators settled to what no typelib
/// can write, so that its importers read it as unknown
struct UnquotableResult {
    span: Span,
    /// What's decorated: a method, getter, setter, def or class
    what: &'static str,
    /// Why it can't be written: a private declaration's kind and name, or the part
    /// that no type expression writes
    why: Result<&'static str, (&'static str, String)>,
}

impl Report for UnquotableResult {
    fn severity(&self) -> Severity {
        Severity::Warning
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        match &self.why {
            Ok(form) => write!(
                w,
                "a {}'s decorators give a type no typelib can write: {form}",
                self.what
            ),
            Err((kind, name)) => write!(
                w,
                "a {}'s decorators give a type naming private {kind} `{name}`",
                self.what
            ),
        }
    }

    fn span(&self) -> Span {
        self.span
    }

    fn notes(&self) -> Vec<(NoteKind, String)> {
        let mut notes = vec![(
            NoteKind::Info,
            "an importer sees it as `Unknown`".to_owned(),
        )];
        if let Err((_, name)) = &self.why {
            notes.push((NoteKind::Help, format!("declare `{name}` with `pub`")));
        }
        notes
    }
}
