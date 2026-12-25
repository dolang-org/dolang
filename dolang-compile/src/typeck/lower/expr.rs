//! Expressions.

use std::mem;

use super::{
    Scope, expr,
    scope::{Entry, Spelled},
    synthetic,
};
use crate::{
    ast::{self, Arg, DictElem, GetVariant, Ident, SpecialMethod, visit::Node},
    source::Span,
    typeck::{
        cfg::{Collection, EscapeKind, Expr, ExprKind, FmtSpec, Item, Member, Step},
        types::{Intrinsic, Literal, MemberKey},
    },
};

impl<'u> Scope<'_, '_, 'u> {
    pub(super) fn expr(&mut self, node: &'u ast::Expr) -> Expr {
        let span = node.span();
        if self.ctx.unannotated {
            self.graph().add_unannotated(self.locate(span));
        }
        let kind = match node {
            ast::Expr::Literal(span) => str_literal(self.text(*span)),
            ast::Expr::Escape(char, _) | ast::Expr::Fold(char, _) => str_literal(&char.to_string()),
            ast::Expr::Int(value, _) | ast::Expr::VerbatimInt(value, _) => {
                ExprKind::Literal(Literal::Int(*value))
            }
            ast::Expr::F64(..) | ast::Expr::VerbatimF64(..) => ExprKind::Float,
            ast::Expr::Bool(value, _) => ExprKind::Literal(Literal::Bool(*value)),
            ast::Expr::Nil(_) => ExprKind::Literal(Literal::Nil),
            ast::Expr::Sym(span) => ExprKind::Literal(Literal::Sym(self.symbol(*span))),
            ast::Expr::EscapeByte(..) => ExprKind::Bin,
            // Raises an error instead of giving a value
            ast::Expr::Stub(_) => ExprKind::Never,
            ast::Expr::BinConcat { exprs, .. } => self.bin_concat(exprs, span),
            ast::Expr::Concat {
                exprs, verbatim, ..
            } => self.concat(exprs, span, *verbatim),
            ast::Expr::Fmt { value, spec, .. } => ExprKind::FmtValue {
                value: Box::new(self.expr(value)),
                spec: self.spec(spec),
            },
            ast::Expr::FmtParam { name, spec, .. } => {
                let name = match name {
                    ast::FmtParamName::Pos(index, _) => Literal::Int(i128::from(*index)),
                    ast::FmtParamName::Named(span) => Literal::Sym(self.symbol(*span)),
                };
                ExprKind::FmtParam {
                    name,
                    spec: self.spec(spec),
                }
            }
            ast::Expr::FmtSeq { exprs, .. } => self.fmt_seq(exprs, span),
            ast::Expr::Group { expr, .. } => return self.expr(expr),
            ast::Expr::Cast {
                expr,
                annot,
                checked,
                ..
            } => ExprKind::Cast {
                value: Box::new(self.expr(expr)),
                ty: self
                    .annotation(annot)
                    .unwrap_or_else(|| self.lower.db.unknown()),
                checked: *checked,
                dynamic: self.dynamic(annot),
            },
            ast::Expr::Ident(ident) => match self.ident(ident) {
                kind @ ExprKind::Var(_) => return self.spill(expr(kind, self.locate(span))),
                kind => kind,
            },
            ast::Expr::Unary { op, expr, .. } => ExprKind::Unary {
                op: *op,
                operand: Box::new(Item::Pos(self.expr(expr))),
            },
            ast::Expr::Logical { .. } => {
                let hoist = mem::replace(&mut self.ctx.hoist, false);
                let join = self.block();
                self.short_circuit(node, join, join, true);
                self.switch(join);
                self.ctx.hoist = hoist;
                return self.spill(expr(ExprKind::Operand, self.locate(span)));
            }
            ast::Expr::Binary { op, exprs, .. } => {
                let left = Item::Pos(self.expr(&exprs[0]));
                let right = Item::Pos(self.expr(&exprs[1]));
                ExprKind::Binary {
                    op: *op,
                    operands: Box::new([left, right]),
                }
            }
            ast::Expr::Range { exprs, .. } => {
                let start = exprs[0].as_ref().map(|expr| self.expr(expr));
                let end = exprs[1].as_ref().map(|expr| self.expr(expr));
                ExprKind::Range {
                    bounds: Box::new([start, end]),
                }
            }
            ast::Expr::Call { arg0, args, .. } => self.call(arg0, args),
            ast::Expr::Lambda { func, .. } => {
                let decl = self.lower.decl(super::DeclKey::closure(func));
                let class = self.ctx.class;
                ExprKind::Lambda(self.function_value(decl, func, true, class, None, span))
            }
            ast::Expr::Get { object, field, .. } if let Some(var) = self.tracked(object, field) => {
                return self.spill(expr(ExprKind::Var(var), self.locate(span)));
            }
            ast::Expr::Get { object, field, .. } => match self.import_path(node) {
                Some(import) => import,
                None => ExprKind::Get {
                    object: Box::new(self.expr(object)),
                    member: self.member(field),
                },
            },
            ast::Expr::Index { exprs, .. } => {
                let object = self.expr(&exprs[0]);
                let index = Item::Pos(self.expr(&exprs[1]));
                ExprKind::Index {
                    object: Box::new(object),
                    index: Box::new(index),
                }
            }
            ast::Expr::Array { elems, .. } => {
                self.collection(Collection::Array, |scope| scope.array_items(elems))
            }
            ast::Expr::Tuple { elems, .. } => {
                self.collection(Collection::Tuple, |scope| scope.array_items(elems))
            }
            ast::Expr::Pack { args, .. } => {
                self.collection(Collection::Pack, |scope| scope.args(args))
            }
            ast::Expr::Dict { elems, .. } => {
                let kind = if DictElem::has_positional(elems) {
                    Collection::Record
                } else {
                    Collection::Dict
                };
                self.collection(kind, |scope| scope.dict_items(elems))
            }
            ast::Expr::Error => ExprKind::Error,
        };
        expr(kind, self.locate(span))
    }

    /// The evaluated parts of a format specification
    fn spec(&mut self, spec: &'u ast::FormatSpec) -> FmtSpec {
        let mut count =
            |count: &'u Option<ast::Expr>| count.as_ref().map(|count| Box::new(self.expr(count)));
        FmtSpec {
            width: count(&spec.width),
            precision: count(&spec.precision),
        }
    }

    /// The parts of a string, with adjacent literal text folded. `interp` lowers
    /// each other part.
    fn text_parts(
        &mut self,
        nodes: &'u [ast::Expr],
        span: Span,
        mut interp: impl FnMut(&mut Self, &'u ast::Expr) -> Expr,
    ) -> (Vec<Expr>, String) {
        let mut parts = Vec::new();
        let mut text = String::new();
        for node in nodes {
            match node {
                ast::Expr::Literal(span) => text.push_str(self.text(*span)),
                ast::Expr::Escape(char, _) | ast::Expr::Fold(char, _) => text.push(*char),
                node => {
                    if !text.is_empty() {
                        parts.push(synthetic(
                            str_literal(&mem::take(&mut text)),
                            self.locate(span),
                        ));
                    }
                    parts.push(interp(self, node));
                }
            }
        }
        (parts, text)
    }

    /// A string built from parts, each converted with `(verbatim)` when it's
    /// written without quotes
    fn concat(&mut self, nodes: &'u [ast::Expr], span: Span, verbatim: bool) -> ExprKind {
        let interp = if verbatim { Self::verbatim } else { Self::expr };
        let (mut parts, text) = self.text_parts(nodes, span, interp);
        if parts.is_empty() {
            return str_literal(&text);
        }
        if !text.is_empty() {
            parts.push(synthetic(str_literal(&text), self.locate(span)));
        }
        ExprKind::Concat(parts.into())
    }

    /// The `(verbatim)` form of an unquoted part, checked to be a `Str`, which a
    /// quoted one already is
    fn verbatim(&mut self, node: &'u ast::Expr) -> Expr {
        if let ast::Expr::Concat { .. } = node {
            return self.expr(node);
        }
        let span = self.locate(node.span());
        let call = ExprKind::Invoke {
            receiver: Box::new(self.expr(node)),
            member: Member {
                key: MemberKey {
                    name: self.lower.symbol("verbatim"),
                    special: true,
                    private: false,
                },
                class: None,
            },
            args: Vec::new().into(),
        };
        let db = self.lower.db;
        let cast = ExprKind::Cast {
            value: Box::new(synthetic(call, span)),
            ty: db.intrinsic(Intrinsic::Str).unwrap_or_else(|| db.unknown()),
            checked: true,
            dynamic: false,
        };
        synthetic(cast, span)
    }

    /// A `t"..."` sequence, in which an interpolation stating no specification is
    /// bound to an empty one
    fn fmt_seq(&mut self, nodes: &'u [ast::Expr], span: Span) -> ExprKind {
        let (mut parts, text) = self.text_parts(nodes, span, |scope, node| match node {
            ast::Expr::Fmt { .. } | ast::Expr::FmtParam { .. } => scope.expr(node),
            node => {
                let value = scope.expr(node);
                let kind = ExprKind::FmtValue {
                    value: Box::new(value),
                    spec: FmtSpec {
                        width: None,
                        precision: None,
                    },
                };
                synthetic(kind, scope.locate(node.span()))
            }
        });
        if !text.is_empty() {
            parts.push(synthetic(str_literal(&text), self.locate(span)));
        }
        ExprKind::Fmt(parts.into())
    }

    /// A binary string, folded to a constant when it has no interpolations
    fn bin_concat(&mut self, nodes: &'u [ast::Expr], span: Span) -> ExprKind {
        let constant = |node: &ast::Expr| {
            matches!(
                node,
                ast::Expr::Literal(_)
                    | ast::Expr::Escape(..)
                    | ast::Expr::Fold(..)
                    | ast::Expr::EscapeByte(..)
            )
        };
        if nodes.iter().all(constant) {
            return ExprKind::Bin;
        }
        let mut parts = Vec::new();
        let mut run = false;
        for node in nodes {
            if constant(node) {
                if !run {
                    parts.push(synthetic(ExprKind::Bin, self.locate(span)));
                }
                run = true;
            } else {
                parts.push(self.expr(node));
                run = false;
            }
        }
        ExprKind::BinConcat {
            parts: parts.into(),
        }
    }

    fn collection(
        &mut self,
        kind: Collection,
        items: impl FnOnce(&mut Self) -> Vec<Item>,
    ) -> ExprKind {
        ExprKind::Collection {
            kind,
            items: items(self).into(),
        }
    }

    fn ident(&mut self, ident: &Ident) -> ExprKind {
        match self.entry(ident.res) {
            Some(Entry::Var(var) | Entry::Item { var: Some(var), .. }) => {
                self.capture(var);
                // Any use of an `(init)`'s receiver but an access of a field that
                // doesn't dispatch may observe its fields
                if self.receiver() == Some(var) {
                    self.emit(Step::Escape {
                        span: self.locate(ident.span),
                        kind: EscapeKind::Use,
                        except: None,
                        supers: self.ctx.partial != Some(ident.span),
                    });
                }
                ExprKind::Var(var)
            }
            Some(Entry::Item {
                module,
                item,
                var: None,
            }) => self.lower.import(module, Some(self.lower.symbol(item))),
            Some(Entry::Modules(modules)) => self
                .module_path(&modules, &[self.text(ident.span)])
                .unwrap_or(ExprKind::Namespace),
            None => ExprKind::Error,
        }
    }

    /// A dotted path through a module to an item of it, or to the module itself
    pub(super) fn import_path(&self, node: &ast::Expr) -> Option<ExprKind> {
        let mut fields = Vec::new();
        let mut node = node;
        let head = loop {
            match node {
                ast::Expr::Get {
                    object,
                    field: GetVariant::Normal(span),
                    ..
                } => {
                    fields.push(self.text(*span));
                    node = object;
                }
                ast::Expr::Ident(ident) => break ident,
                _ => return None,
            }
        };
        let Some(Entry::Modules(modules)) = self.entry(head.res) else {
            return None;
        };
        let path: Vec<&str> = std::iter::once(self.text(head.span))
            .chain(fields.into_iter().rev())
            .collect();
        self.module_path(&modules, &path)
    }

    fn module_path(&self, modules: &[Spelled<'u>], path: &[&str]) -> Option<ExprKind> {
        modules.iter().find_map(|module| {
            let parts: Vec<&str> = module.spelled.split('.').collect();
            let item = match path.strip_prefix(&parts[..])? {
                [] => None,
                [item] => Some(self.lower.symbol(item)),
                _ => return None,
            };
            Some(self.lower.import(module.module, item))
        })
    }

    fn call(&mut self, callee: &'u ast::Expr, args: &'u [Arg]) -> ExprKind {
        if let Some(import) = self.import_path(callee) {
            let callee = expr(import, self.locate(callee.span()));
            return ExprKind::Call {
                callee: Box::new(callee),
                args: self.args(args).into(),
            };
        }
        if let ast::Expr::Get {
            object,
            field:
                field @ GetVariant::SpecialMethod {
                    method: SpecialMethod::Init,
                    ..
                },
            ..
        } = callee
            && let Some(flag) = self.super_flag(object)
        {
            return self.super_init(object, field, callee.span(), args, flag);
        }
        if let ast::Expr::Get { object, field, .. } = callee
            && self.tracked(object, field).is_none()
        {
            let receiver = self.expr(object);
            return ExprKind::Invoke {
                receiver: Box::new(receiver),
                member: self.member(field),
                args: self.args(args).into(),
            };
        }
        let callee = self.expr(callee);
        ExprKind::Call {
            callee: Box::new(callee),
            args: self.args(args).into(),
        }
    }

    pub(super) fn member(&self, field: &GetVariant) -> Member {
        let (span, special, private) = match field {
            GetVariant::Normal(span) => (*span, false, false),
            GetVariant::SpecialMethod { span, .. } => (*span, true, false),
            GetVariant::Private { span, .. } => (*span, false, true),
        };
        self.member_key(span, special, private)
    }

    pub(super) fn member_key(&self, name: Span, special: bool, private: bool) -> Member {
        Member {
            key: MemberKey {
                name: self.symbol(name),
                special,
                private,
            },
            class: if private { self.ctx.class } else { None },
        }
    }
}

/// Whether an expression is a name or a dotted path from one, which lowers to a
/// tree without blocks
pub(super) fn is_path(node: &ast::Expr) -> bool {
    match node {
        ast::Expr::Ident(_) => true,
        ast::Expr::Group { expr, .. } => is_path(expr),
        ast::Expr::Get {
            object,
            field: GetVariant::Normal(_),
            ..
        } => is_path(object),
        _ => false,
    }
}

pub(super) fn strip(node: &ast::Expr) -> &ast::Expr {
    match node {
        ast::Expr::Group { expr, .. } => strip(expr),
        node => node,
    }
}

fn str_literal(text: &str) -> ExprKind {
    ExprKind::Literal(Literal::Str(text.into()))
}
