//! Flow analysis outputs: recorded facts, problems, undecided checks, sorting,
//! and collation.

use dolang_util::sort::SortDyn;

use super::{Problem, state::Fact};
use crate::{
    diag::Span,
    typeck::{
        cfg::VarId,
        report::Report,
        solver::Residual,
        r#type::{MemberKey, SymbolId, TypeId, UnitId},
    },
};

/// What flow concluded about a unit
#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub(crate) struct Results {
    /// What each variable reference read and each binding bound. A run logs them
    /// as the reporting pass sees them, once for each context; once collated (see
    /// [`collate`]), they're sorted by span and role, one for each.
    pub(crate) facts: Vec<((Span, Role), Seen)>,
    /// What the reporting pass diagnosed, each once
    pub(crate) problems: Vec<Problem>,
    /// The checks it couldn't decide, each once
    pub(crate) unresolved: Vec<(Span, Residual)>,
    /// A value a check at a span turns on whose type the checker can't follow
    /// (see [`Subject`]).
    pub(crate) subjects: Vec<(Span, Subject)>,
}

/// A value typed by a schema family or a mapped schema, which a check that
/// uses it may be left undecided for
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Subject {
    /// The value's span
    pub(crate) value: Span,
    /// What types it, as a diagnostic says it
    pub(crate) what: Box<str>,
}

/// What a fact at a span is about
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Role {
    /// A variable reference, which sees its variable's narrowed type
    Read,
    /// A binding, which sees the value it bound
    Bind,
    /// An expression's type; a `do` block's is its instantiated function type
    Value,
    /// The type an expression was evaluated against, where one was expected of
    /// it
    Expected,
    /// A member use written in source, which sees the class declaring the
    /// member it reached; a union receiver's reaches one in each alternative
    Member,
    /// A call written in source, which sees the signature it reached,
    /// instantiated, and the overload it chose
    Callee,
    /// A module's item, named by a path through the module, which sees the
    /// item's value
    Item,
    /// A name written in a type, which refers to a declaration or a binder. A
    /// path through a module is judged at the name ending it.
    Reference,
    /// A type written in source: an annotation, a return type, a bound or
    /// default, an alias's definition or a supertype
    Annotation,
    /// A class's, alias's, def's or method's name, which sees the declaration:
    /// one of a def's or method's `@def` signatures each sees its own
    Declaration,
}

/// What a reference, binding, expression, member use or call saw, joined over
/// every context. A member use's type is its class's declaration, and a call's
/// is the signature it reached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Seen {
    pub(crate) fact: Fact,
    pub(crate) detail: Detail,
}

/// What else a fact says, by its role
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Detail {
    None,
    /// The variable a reference read or a binding bound, when it has a name
    Var(VarId),
    /// The key of the member a member use reached
    Member(MemberKey),
    /// The index of the overload a call chose among its function's `@def`
    /// signatures
    Overload(u32),
    /// The module an item is named through, and the item's name
    Item(UnitId, SymbolId),
}

impl Seen {
    /// What an expression saw of type `ty`
    pub(crate) fn ty(ty: TypeId) -> Self {
        Self {
            fact: Fact {
                ty,
                unassigned: false,
            },
            detail: Detail::None,
        }
    }

    /// What keeps it apart from what else has its span and role: a member use's
    /// class and member and a call's signature and overload don't join
    fn apart(&self, role: Role) -> Option<(TypeId, Detail)> {
        matches!(role, Role::Member | Role::Callee).then_some((self.fact.ty, self.detail))
    }

    /// Join what was seen at the same span and role
    pub(crate) fn join(&mut self, other: Self, lub: impl FnOnce(TypeId, TypeId) -> TypeId) {
        self.fact.ty = lub(self.fact.ty, other.fact.ty);
        self.fact.unassigned |= other.fact.unassigned;
        // A match's scrutinee is read through a variable without a name at the
        // span of the one it was copied from
        if self.detail == Detail::None {
            self.detail = other.detail;
        }
    }
}

/// Put the problems and undecided checks a unit's runs gave, each run's in turn,
/// in source order. Those at one span keep their order.
pub(crate) fn sort(problems: &mut [Problem], unresolved: &mut [(Span, Residual)]) {
    problems.sort_by_key_dyn(&mut |problem| problem.span());
    unresolved.sort_by_key_dyn(&mut |&(span, _)| span);
}

/// Sort logged facts by span and role, joining those at the same span and role,
/// except what [`Seen::apart`] keeps apart
pub(crate) fn collate(
    facts: &mut Vec<((Span, Role), Seen)>,
    lub: impl Fn(TypeId, TypeId) -> TypeId,
) {
    facts.sort_by_key_dyn(&mut |&((span, role), seen)| (span, role, seen.apart(role)));
    facts.dedup_by(|((span, role), seen), ((kept_span, kept_role), kept)| {
        let same =
            (*span, *role) == (*kept_span, *kept_role) && seen.apart(*role) == kept.apart(*role);
        if same {
            kept.join(*seen, &lub);
        }
        same
    });
}
