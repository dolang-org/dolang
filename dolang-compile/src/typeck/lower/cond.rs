//! Short-circuiting conditions and edge narrowing.

use super::{
    Scope, expr,
    expr::{is_path, strip},
    scope::Entry,
};
use crate::{
    ast::{self, Arg, Ident, visit::Node},
    lex::Op,
    typeck::{
        cfg::{Against, Assume, BlockId, Expr, ExprKind, Relation, Step, Terminal, VarId},
        types::Literal,
    },
};

/// The narrowing a condition gives each of its edges
#[derive(Default)]
struct Narrowing {
    truthy: Vec<Assume>,
    falsy: Vec<Assume>,
}

impl<'u> Scope<'_, '_, 'u> {
    /// Push a value, unless it's already on top of the stack
    pub(super) fn push(&self, value: Expr) {
        if !matches!(value.kind, ExprKind::Operand) {
            self.emit(Step::Push(value));
        }
    }

    /// Branch on a condition to `then` or `else_`, narrowing on each edge
    pub(super) fn cond(&mut self, node: &'u ast::Expr, then: BlockId, else_: BlockId) {
        self.short_circuit(node, then, else_, false);
    }

    /// Branch on a condition to `then` or `else_`, testing each operand of a short
    /// circuit once and narrowing on each edge. With `want_result`, the operand
    /// that decided is on the stack at the target; a target both edges share
    /// isn't tested for.
    pub(super) fn short_circuit(
        &mut self,
        node: &'u ast::Expr,
        then: BlockId,
        else_: BlockId,
        want_result: bool,
    ) {
        match node {
            ast::Expr::Group { expr, .. } => self.short_circuit(expr, then, else_, want_result),
            ast::Expr::Unary {
                op: Op::Bang, expr, ..
            } if !want_result => self.short_circuit(expr, else_, then, false),
            ast::Expr::Logical { op, exprs, .. } => {
                let (last, init) = exprs.split_last().expect("a short circuit has operands");
                for operand in init {
                    let long = self.block();
                    let (then, else_) = match op {
                        Op::AmpAmp => (long, else_),
                        _ => (then, long),
                    };
                    self.short_circuit(operand, then, else_, want_result);
                    self.switch(long);
                    if want_result {
                        self.emit(Step::Pop);
                    }
                }
                self.short_circuit(last, then, else_, want_result);
            }
            node if then == else_ => {
                let value = self.expr(node);
                if want_result {
                    self.push(value);
                } else {
                    self.emit(Step::Eval(value));
                }
                self.goto(then);
            }
            node => {
                let narrowing = self.narrowing(node);
                let mut cond = self.expr(node);
                if want_result {
                    let span = cond.span;
                    self.push(cond);
                    self.emit(Step::Dup);
                    cond = expr(ExprKind::Operand, span);
                }
                let then = self.landing(then, narrowing.truthy);
                let else_ = self.landing(else_, narrowing.falsy);
                self.end(Terminal::If { cond, then, else_ });
            }
        }
    }

    /// A block holding an edge's narrowing, on its way to `target`
    pub(super) fn landing(&self, target: BlockId, assumes: Vec<Assume>) -> BlockId {
        if assumes.is_empty() {
            return target;
        }
        let block = self.block();
        let mut landing = self.graph().block_mut(block);
        landing.steps.extend(assumes.into_iter().map(Step::Assume));
        landing.terminal = Terminal::Branch {
            target,
            span: crate::diag::INVALID_SPAN,
        };
        block
    }

    /// The narrowing a condition gives when it's truthy and when it's falsy
    fn narrowing(&mut self, node: &'u ast::Expr) -> Narrowing {
        match node {
            ast::Expr::Group { expr, .. } => self.narrowing(expr),
            // Only `nil` and `false` are always falsy
            ast::Expr::Ident(_) | ast::Expr::Get { .. } => match self.subject(node) {
                Some(var) => Narrowing {
                    truthy: [Literal::Nil, Literal::Bool(false)]
                        .into_iter()
                        .map(|literal| Assume {
                            var,
                            relation: Relation::Exact,
                            negated: true,
                            against: Against::Value(expr(
                                ExprKind::Literal(literal),
                                self.locate(node.span()),
                            )),
                        })
                        .collect(),
                    falsy: Vec::new(),
                },
                None => Narrowing::default(),
            },
            ast::Expr::Call { arg0, args, .. } => {
                let [Arg::Pos(value), Arg::Pos(class)] = &args[..] else {
                    return Narrowing::default();
                };
                let (Some(var), true) = (self.subject(&value.expr), self.is_type(arg0)) else {
                    return Narrowing::default();
                };
                self.relation(var, Relation::Upper, false, |scope| {
                    scope.class_operand(&class.expr).map(Against::Class)
                })
            }
            ast::Expr::Binary {
                op: op @ (Op::EqEq | Op::BangEq),
                exprs,
                ..
            } => {
                let negated = *op == Op::BangEq;
                for (subject, other) in [(&exprs[0], &exprs[1]), (&exprs[1], &exprs[0])] {
                    if let Some(var) = self.subject(subject)
                        && is_literal(other)
                    {
                        return self.relation(var, Relation::Exact, negated, |scope| {
                            Some(Against::Value(scope.expr(other)))
                        });
                    }
                    // `(type x) == C`
                    if let ast::Expr::Call { arg0, args, .. } = strip(subject)
                        && let [Arg::Pos(value)] = &args[..]
                        && self.is_type(arg0)
                        && let Some(var) = self.subject(&value.expr)
                    {
                        return self.relation(var, Relation::Exact, negated, |scope| {
                            scope.class_operand(other).map(Against::Class)
                        });
                    }
                }
                Narrowing::default()
            }
            _ => Narrowing::default(),
        }
    }

    /// Narrowing by one relation, positive on the truthy edge unless `negated`. The
    /// type operand is lowered once for each edge.
    fn relation(
        &mut self,
        var: VarId,
        relation: Relation,
        negated: bool,
        mut against: impl FnMut(&mut Self) -> Option<Against>,
    ) -> Narrowing {
        let (Some(first), Some(second)) = (against(self), against(self)) else {
            return Narrowing::default();
        };
        let assume = |against, negated| Assume {
            var,
            relation,
            negated,
            against,
        };
        Narrowing {
            truthy: vec![assume(first, negated)],
            falsy: vec![assume(second, !negated)],
        }
    }

    /// The variable a narrowing test is about: a name's, or a tracked field's
    fn subject(&self, node: &ast::Expr) -> Option<VarId> {
        match strip(node) {
            ast::Expr::Ident(ident) => self.narrowed(ident),
            ast::Expr::Get { object, field, .. } => self.tracked(object, field),
            _ => None,
        }
    }

    fn narrowed(&self, ident: &Ident) -> Option<VarId> {
        self.var(ident)
    }

    /// Whether a callee is std's `type`
    fn is_type(&self, node: &ast::Expr) -> bool {
        self.is_std(node, "type")
    }

    /// Whether a callee is std's item `name`
    pub(super) fn is_std(&self, node: &ast::Expr, name: &str) -> bool {
        let ast::Expr::Ident(ident) = strip(node) else {
            return false;
        };
        matches!(
            self.entry(ident.res),
            Some(Entry::Item {
                module: "std",
                item,
                ..
            }) if item == name
        )
    }

    /// A class operand to narrow against: a name or a dotted path that involves no
    /// checking rule, since each edge evaluates it again
    fn class_operand(&mut self, node: &'u ast::Expr) -> Option<Expr> {
        if !is_path(node) {
            return None;
        }
        let class = self.expr(node);
        (!class.has_rule()).then_some(class)
    }
}

/// A literal a variable can be compared with to narrow it
fn is_literal(node: &ast::Expr) -> bool {
    matches!(
        strip(node),
        ast::Expr::Nil(_)
            | ast::Expr::Bool(..)
            | ast::Expr::Int(..)
            | ast::Expr::Sym(_)
            | ast::Expr::Literal(_)
    )
}
