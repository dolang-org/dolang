//! Arguments, collection items, and comprehensions.

use std::{mem, rc::Rc};

use super::{Scope, expr, scope::Frame};
use crate::{
    ast::{Arg, ArrayElem, DictElem, ExprBody, For, If, Key, Match, Pair, Single, visit::Node},
    source::Span,
    typeck::cfg::{Expr, ExprKind, Item, VarFlags},
};

impl<'u> Scope<'_, '_, 'u> {
    pub(super) fn args(&mut self, args: &'u [Arg]) -> Vec<Item> {
        args.iter()
            .map(|arg| match arg {
                Arg::Pos(Single { expr, .. }) => Item::Pos(self.expr(expr)),
                Arg::Key(Key { key_span, expr, .. }) => {
                    Item::Key(self.symbol(*key_span), self.expr(expr))
                }
                Arg::DynamicKey(Pair { key, value, .. }) => {
                    let key = self.expr(key);
                    Item::Pair(key, self.expr(value))
                }
                Arg::Expand(expand) => Item::Spread(self.expr(&expand.expr)),
                Arg::For(node) => self.item_for(node, Self::args),
                Arg::If(node) => self.item_if(node, Self::args),
                Arg::Match(node) => self.item_match(node, Self::args),
            })
            .collect()
    }

    pub(super) fn array_items(&mut self, elems: &'u [ArrayElem]) -> Vec<Item> {
        elems
            .iter()
            .map(|elem| match elem {
                ArrayElem::Single(Single { expr, .. }) => Item::Pos(self.expr(expr)),
                ArrayElem::Expand(expand) => Item::Spread(self.expr(&expand.expr)),
                ArrayElem::For(node) => self.item_for(node, Self::array_items),
                ArrayElem::If(node) => self.item_if(node, Self::array_items),
                ArrayElem::Match(node) => self.item_match(node, Self::array_items),
            })
            .collect()
    }

    pub(super) fn dict_items(&mut self, elems: &'u [DictElem]) -> Vec<Item> {
        elems
            .iter()
            .map(|elem| match elem {
                DictElem::Single(Single { expr, .. }) => Item::Pos(self.expr(expr)),
                DictElem::Key(Key { key_span, expr, .. }) => {
                    Item::Key(self.symbol(*key_span), self.expr(expr))
                }
                DictElem::Pair(Pair { key, value, .. }) => {
                    let key = self.expr(key);
                    Item::Pair(key, self.expr(value))
                }
                DictElem::Expand(expand) => Item::Spread(self.expr(&expand.expr)),
                DictElem::For(node) => self.item_for(node, Self::dict_items),
                DictElem::If(node) => self.item_if(node, Self::dict_items),
                DictElem::Match(node) => self.item_match(node, Self::dict_items),
            })
            .collect()
    }

    /// In a comprehension's body, put a value that depends on where it's evaluated
    /// in a variable, assigned where the body runs: a variable read, which sees the
    /// body's narrowing, or a short circuit's result, which can't cross from the
    /// body's operand stack to the collection's. Everything else stays in the tree,
    /// where the rule's expected type reaches it.
    pub(super) fn spill(&self, value: Expr) -> Expr {
        if !self.ctx.hoist {
            return value;
        }
        let span = value.span;
        let var = self.synthetic();
        self.graph().var_mut(var).flags.insert(VarFlags::BOTTOM);
        self.assign(var, value);
        expr(ExprKind::Copy(var), span)
    }

    /// Lower a comprehension body's items in `frame`, marking its bindings as
    /// starting at bottom, since the collection reads them only where the body ran
    fn body_items<T>(
        &mut self,
        frame: &Rc<Frame<'u>>,
        elems: &'u [T],
        items: fn(&mut Self, &'u [T]) -> Vec<Item>,
    ) -> Vec<Item> {
        let hoist = mem::replace(&mut self.ctx.hoist, true);
        let items = self.in_frame(frame, |scope| items(scope, elems));
        self.ctx.hoist = hoist;
        for var in frame.vars() {
            self.graph().var_mut(var).flags.insert(VarFlags::BOTTOM);
        }
        items
    }

    /// A new scope for a comprehension body
    fn body_frame<T>(&self, body: &'u ExprBody<T>) -> Rc<Frame<'u>> {
        self.lower.frame(
            self.ctx.func,
            Some(self.ctx.frame.clone()),
            &body.vars,
            &[],
            None,
        )
    }

    /// A comprehension's loop. Its body runs once, from the loop's head to its
    /// exit: nothing in it assigns, so no state crosses iterations.
    fn item_for<T>(
        &mut self,
        node: &'u For<ExprBody<T>>,
        items: fn(&mut Self, &'u [T]) -> Vec<Item>,
    ) -> Item {
        let hoist = mem::replace(&mut self.ctx.hoist, false);
        let frame = self.body_frame(&node.body);
        let (_, body, exit) = self.next_head(node, &frame);
        self.switch(body);
        let items = self.body_items(&frame, &node.body.elems, items);
        self.goto(exit);
        self.switch(exit);
        self.ctx.hoist = hoist;
        Item::For {
            items: items.into(),
            span: self.locate(node.for_span),
        }
    }

    /// A comprehension's filter, lowered as an `if` statement whose branches
    /// assign their items' values
    fn item_if<T>(
        &mut self,
        node: &'u If<ExprBody<T>>,
        items: fn(&mut Self, &'u [T]) -> Vec<Item>,
    ) -> Item {
        let hoist = mem::replace(&mut self.ctx.hoist, false);
        let complete = node.else_branch.is_some();
        let join = self.block();
        let mut arms = Vec::new();
        self.if_chain(
            node,
            join,
            complete,
            Self::body_frame,
            |scope, branch, frame, then| {
                scope.switch(then);
                let then_items = scope.body_items(&frame, &branch.body.elems, items);
                arms.push((then_items, branch.span));
                scope.goto(join);
            },
        );
        let else_ = match &node.else_branch {
            Some((body, _)) => {
                let frame = self.body_frame(body);
                let else_ = self.body_items(&frame, &body.elems, items);
                self.goto(join);
                self.switch(join);
                else_
            }
            None => Vec::new(),
        };
        let item = self.item_branches(arms, else_);
        self.ctx.hoist = hoist;
        item
    }

    /// A comprehension's `match`, lowered as [`Self::item_if`] lowers an `if`:
    /// each arm's items are an arm of an [`Item::If`], except that those of a
    /// last arm matching anything are its `else_`
    fn item_match<T>(
        &mut self,
        node: &'u Match<ExprBody<T>>,
        items: fn(&mut Self, &'u [T]) -> Vec<Item>,
    ) -> Item {
        let hoist = mem::replace(&mut self.ctx.hoist, false);
        let join = self.block();
        let mut arms = Vec::new();
        self.match_arms(
            node,
            join,
            false,
            Self::body_frame,
            |scope, arm, frame, then| {
                scope.switch(then);
                let then_items = scope.body_items(&frame, &arm.body.elems, items);
                arms.push((then_items, arm.pattern.span()));
                scope.goto(join);
            },
        );
        let else_ = match arms.len() {
            2.. if node.catch_all() => arms.pop().map(|(items, _)| items).unwrap_or_default(),
            _ => Vec::new(),
        };
        let item = self.item_branches(arms, else_);
        self.ctx.hoist = hoist;
        item
    }

    /// Finish a comprehension `if` or `match` after its tests: one
    /// [`Item::If`] of the arms' items, each with the span of its test, and the
    /// `else_` items
    fn item_branches(&mut self, arms: Vec<(Vec<Item>, Span)>, else_: Vec<Item>) -> Item {
        assert!(
            !arms.is_empty(),
            "a comprehension `if` or `match` has a first arm"
        );
        let arms = arms
            .into_iter()
            .map(|(items, span)| (items.into(), self.locate(span)))
            .collect();
        Item::If {
            arms,
            else_: else_.into(),
        }
    }
}
