//! Annotate the elaborated tree without changing its semantic resolutions.

use std::cell::{Cell, OnceCell};

use dolang_util::alias;
use rustc_hash::FxHashMap;

use super::{Id, Kind, Node, Table, comment::Blocks};
use crate::{
    ImplicitKind, PreludeImport,
    ast::{visit::Node as AstNode, *},
    doc,
    source::{File, Offset, Span},
};

pub(crate) fn index(
    root: &mut Root,
    prelude: &mut [PreludeImport],
    file: &File<'_>,
    comments: &[Span],
) -> Table {
    let blocks = Blocks::new(file, comments);
    let mut index = Index {
        file,
        blocks,
        table: Table::new(),
        adopted: Vec::new(),
    };
    let root_id = index.table.push(Node::new(
        None,
        Kind::Root,
        Some(Span {
            start: 0,
            end: u32::try_from(file.content().len()).expect("source file is too large"),
        }),
        index.blocks.root(),
    ));
    let mut scope = Scope {
        outer: None,
        kind: ScopeKind::Lexical {
            vars: Cell::from_mut(root.0.body.vars.as_mut_slice()).as_slice_of_cells(),
            types: OnceCell::new(),
            prelude: Vec::new(),
        },
        parent: Some(root_id),
        loop_target: None,
        return_target: None,
    };
    for import in prelude {
        match import {
            PreludeImport::Items { module, items } => {
                for item in items {
                    let kind = Kind::PreludeItem(alias::Box::new(doc::PreludeItem {
                        module: module.as_str().into(),
                        item: item.item.as_str().into(),
                        name: item.bind.as_str().into(),
                        type_only: item.type_only,
                    }));
                    let node = if item.type_only {
                        item.type_used
                            .then(|| index.table.push(Node::new(scope.parent, kind, None, None)))
                    } else {
                        index.prelude(&scope, &mut item.res, kind);
                        item.res.and_then(|res| res.node)
                    };
                    if let ScopeKind::Lexical { prelude, .. } = &mut scope.kind {
                        prelude.push(node);
                    }
                }
            }
            PreludeImport::ModuleAsIs {
                module, bind, res, ..
            }
            | PreludeImport::ModuleRenamed {
                module, bind, res, ..
            } => {
                index.prelude(
                    &scope,
                    res,
                    Kind::PreludeModule(alias::Box::new(doc::PreludeModule {
                        module: module.as_str().into(),
                        name: bind.as_str().into(),
                    })),
                );
            }
        }
    }
    index.block(&scope, &mut root.0.body.stmts);
    index.table.link();
    index.table
}

struct Index<'a> {
    file: &'a File<'a>,
    blocks: Blocks,
    table: Table,
    /// Each binder of a quantified type a form adopted, with the node it was
    /// indexed under, which abandoning the form restores
    adopted: Vec<(Id, Option<Id>)>,
}

/// A frame of the traversal, which is a binder group or a lexical scope exactly where
/// type resolution pushed one
struct Scope<'s> {
    // Frames live on the recursive call stack. Cells borrow the AST's existing
    // variable storage, so annotating an outer binding needs no parallel table.
    outer: Option<&'s Scope<'s>>,
    kind: ScopeKind<'s>,
    parent: Option<Id>,
    loop_target: Option<Id>,
    return_target: Option<Id>,
}

enum ScopeKind<'s> {
    Lexical {
        vars: &'s [Cell<Var>],
        /// The name and node of each type-only declaration of the block's statements,
        /// numbered as [`Stmt::type_decls`] numbers them. Set once they are declared.
        types: OnceCell<Vec<(Span, Option<Id>)>>,
        prelude: Vec<Option<Id>>,
    },
    /// The name and node of each binder of a declaration. Only type names count this
    /// frame, so it does not count toward `Res::depth`.
    Binders(Vec<(Span, Option<Id>)>),
}

impl Scope<'_> {
    fn nested<'s>(&'s self, vars: &'s mut [Var], parent: Option<Id>) -> Scope<'s> {
        Scope {
            outer: Some(self),
            kind: ScopeKind::Lexical {
                vars: Cell::from_mut(vars).as_slice_of_cells(),
                types: OnceCell::new(),
                prelude: Vec::new(),
            },
            parent: parent.or(self.parent),
            loop_target: self.loop_target,
            return_target: self.return_target,
        }
    }

    fn binding(&self, res: Res) -> Option<&Cell<Var>> {
        match &self.kind {
            ScopeKind::Lexical { vars, .. } if res.depth == 0 => vars.get(res.index),
            ScopeKind::Lexical { .. } => self.outer?.binding(Res {
                depth: res.depth - 1,
                ..res
            }),
            ScopeKind::Binders(_) => self.outer?.binding(res),
        }
    }

    /// The node of what a type name resolves to, where `name` is the name's head.
    fn type_node(&self, file: &File<'_>, res: TypeRes, name: &str) -> Option<Id> {
        let mut scope = self;
        for _ in 0..res.depth {
            scope = scope.outer?;
        }
        let target = match (&scope.kind, res.entry) {
            (ScopeKind::Lexical { prelude, .. }, TypeEntry::Prelude(index)) => {
                return prelude.get(index).copied().flatten();
            }
            (ScopeKind::Binders(slots), TypeEntry::Binder(index)) => slots.get(index).copied(),
            (ScopeKind::Lexical { types, .. }, TypeEntry::Type(index)) => {
                types.get().and_then(|types| types.get(index)).copied()
            }
            (ScopeKind::Lexical { vars, .. }, TypeEntry::Var(index)) => {
                let var = vars.get(index)?.get();
                match var.origin {
                    Origin::Source(span) | Origin::SelfParam(span) | Origin::Import(span) => {
                        Some((span, var.node))
                    }
                    // A prelude binding has no source name to compare
                    _ => return var.node,
                }
            }
            _ => None,
        };
        let Some((span, node)) = target else {
            debug_assert!(false, "{res:?} names no entry of its frame");
            return None;
        };
        debug_assert_eq!(file.str(span), name, "{res:?} names another entry");
        node
    }

    fn node(&self, res: Res) -> Option<Id> {
        self.binding(res)?.get().node
    }

    fn bind(&self, res: Res, node: Id) {
        if let Some(var) = self.binding(res) {
            var.update(|mut var| {
                var.node = Some(node);
                var
            });
        }
    }
}

/// Split what an item binds into a name or a sub-pattern.
fn split_bind(bind: &mut PatBind) -> (Option<&mut Ident>, Option<&mut Pattern>) {
    match bind {
        PatBind::Ident(ident) => (Some(ident), None),
        PatBind::Nested { pattern, .. } => (None, Some(pattern)),
    }
}

/// Call `f` on each name a pattern binds, at any level
fn pattern_idents(pattern: &mut Pattern, f: &mut impl FnMut(&mut Ident)) {
    match pattern {
        Pattern::Constant { .. } => {}
        Pattern::TypeTest(test) => pattern_idents(&mut test.pattern, f),
        Pattern::Ident(PatIdent { ident, .. }) => f(ident),
        Pattern::Alt(alt) => {
            for pattern in &mut alt.alts {
                pattern_idents(pattern, f);
            }
        }
        Pattern::Unpack(params) => {
            for param in params {
                match param {
                    PatItem::Pos { bind, .. }
                    | PatItem::Key { bind, .. }
                    | PatItem::ConstKey { bind, .. } => match bind {
                        PatBind::Ident(ident) => f(ident),
                        PatBind::Nested { pattern, .. } => pattern_idents(pattern, f),
                    },
                    PatItem::Rest { ident, .. } => {
                        if let Some(ident) = ident {
                            f(ident)
                        }
                    }
                }
            }
        }
    }
}

impl Index<'_> {
    fn param_kind(param: &PatItem) -> (Kind, Span) {
        let (kind, key_span, ident, ty, default) = match param {
            PatItem::Pos { bind, ty, default } => (
                Kind::PositionalParam {
                    name: bind.span(),
                    default: default.as_ref().map(|default| default.expr.span()),
                },
                None,
                Some(bind.span()),
                ty,
                default,
            ),
            PatItem::Key {
                key_span,
                colon_span,
                bind,
                ty,
                default,
            } => (
                Kind::KeyParam {
                    key: *key_span,
                    name: bind.span(),
                    default: default.as_ref().map(|default| default.expr.span()),
                },
                // The `:` is part of how the parameter is written, and in the
                // `:name` form it is where the parameter starts.
                Some(*key_span | *colon_span),
                Some(bind.span()),
                ty,
                default,
            ),
            PatItem::ConstKey {
                key_expr,
                bind,
                ty,
                default,
                ..
            } => {
                let key = key_expr.span();
                (
                    Kind::KeyParam {
                        key,
                        name: bind.span(),
                        default: default.as_ref().map(|default| default.expr.span()),
                    },
                    Some(key),
                    Some(bind.span()),
                    ty,
                    default,
                )
            }
            PatItem::Rest {
                kind,
                sigil_span,
                ident,
                ty,
                type_ellipsis_span,
            } => (
                Kind::RestParam {
                    kind: *kind,
                    name: ident.as_ref().map(|ident| ident.span),
                    type_ellipsis: *type_ellipsis_span,
                },
                Some(*sigil_span),
                ident.as_ref().map(|ident| ident.span),
                ty,
                &None,
            ),
        };
        // A `?` comes before the key, starting the parameter
        let question = match param {
            PatItem::Pos { bind, .. }
            | PatItem::Key { bind, .. }
            | PatItem::ConstKey { bind, .. } => bind.optional(),
            PatItem::Rest { .. } => None,
        };
        let ty_span = ty.as_ref().map(|ty| ty.span());
        let default_span = default.as_ref().map(|default| default.expr.span());
        let span = [question, key_span, ident, ty_span, default_span]
            .into_iter()
            .flatten()
            .reduce(|acc, span| acc | span)
            .unwrap_or(Span::INVALID);
        (kind, span)
    }

    /// Push a node in `scope`. A declaration claims the comment block above it as
    /// a whole — decorators included, since they are written between the comment
    /// and the keyword.
    fn push(&mut self, scope: &Scope<'_>, kind: Kind, span: Span) -> Id {
        let anchor = kind.definition().is_some().then_some(span.start);
        self.push_to(scope.parent, kind, span, anchor)
    }

    /// Push a node, documented by the comment block directly above `anchor`, if
    /// any. Nested nodes can start together, so only one of them may give an
    /// anchor there.
    fn push_to(
        &mut self,
        parent: Option<Id>,
        kind: Kind,
        span: Span,
        anchor: Option<Offset>,
    ) -> Id {
        let doc = anchor.and_then(|anchor| self.blocks.attached(self.file, anchor));
        self.table.push(Node::new(parent, kind, Some(span), doc))
    }

    fn reference(&mut self, scope: &Scope<'_>, ident: &mut Ident) {
        if let Some(res) = &mut ident.res {
            res.node = scope.node(*res);
        }
    }

    fn declaration(&mut self, scope: &Scope<'_>, ident: &mut Ident, kind: Kind, span: Span) -> Id {
        if let Some(id) = ident.res.and_then(|res| res.node) {
            return id;
        }
        let id = self.push(scope, kind, span);
        if let Some(res) = &mut ident.res {
            res.node = Some(id);
            scope.bind(*res, id);
        }
        id
    }

    fn prelude(&mut self, scope: &Scope<'_>, res: &mut Option<Res>, kind: Kind) {
        let Some(res) = res else { return };
        // An import the code never reads is not emitted, but a type may still name it
        if !scope.binding(*res).is_some_and(|var| {
            let var = var.get();
            var.is_emitted() || var.flags.contains(VarFlags::TYPE_USED)
        }) {
            return;
        }
        if let Some(id) = scope.node(*res) {
            res.node = Some(id);
            return;
        }
        // A prelude binding has no source text to span or document
        let id = self.table.push(Node::new(scope.parent, kind, None, None));
        res.node = Some(id);
        scope.bind(*res, id);
    }

    /// Resolve an annotation, and record it as describing `parent`.
    fn annot(&mut self, scope: &Scope<'_>, parent: Option<Id>, annot: &mut Option<Box<Annot>>) {
        if let Some(annot) = annot {
            self.ty(scope, &mut annot.ty);
            if let Some(parent) = parent {
                self.type_node(parent, &annot.ty);
            }
        }
    }

    /// Resolve the names within a type.
    fn ty(&mut self, scope: &Scope<'_>, ty: &mut TypeExpr) {
        let file = self.file;
        ty.each_name(&mut |name| match name {
            NameMut::Name(head, res, _) => {
                if let Some(res) = res {
                    res.node = scope.type_node(file, *res, file.str(head));
                }
            }
            // The binders are indexed under the enclosing node until the form they
            // quantify is, which adopts them
            NameMut::Quantified(binders, func) => {
                let group = self.binders(scope, scope.parent, Some(binders));
                self.ty(&group, func);
            }
        });
    }

    /// Record a resolved type as describing `parent`, unless it could not be read.
    fn type_node(&mut self, parent: Id, ty: &TypeExpr) {
        self.abandoning(|this| {
            let id = this.begin_type(parent, ty.span(), None);
            let expr = this.type_expr(id, ty)?;
            Some(this.finish_type(
                id,
                Kind::Type {
                    expr,
                    type_only: false,
                },
            ))
        });
    }

    /// Record a resolved superclass as a type describing `class`, unless it could not
    /// be read.
    fn super_node(&mut self, class: Id, super_ref: &ClassSuper) {
        let head = super_ref.ident.span;
        let name = super_ref.fields.last().map_or(head, |field| head | *field);
        let span = super_ref
            .bracket_span
            .map_or(name, |bracket_span| name | bracket_span);
        let name_kind = Kind::NameType {
            head,
            target: super_ref
                .ident
                .res
                .and_then(|res| res.node)
                .or_else(|| super_ref.res.and_then(|res| res.node)),
        };
        self.abandoning(|this| {
            let id = this.begin_type(class, span, None);
            let expr = if super_ref.bracket_span.is_some() {
                let app = this.begin_type(id, span, None);
                let base = this.push_to(Some(app), name_kind, name, None);
                let args = this.type_items(app, &super_ref.args, false)?;
                this.finish_type(app, Kind::AppType { base, args })
            } else {
                this.push_to(Some(id), name_kind, name, None)
            };
            Some(this.finish_type(
                id,
                Kind::Type {
                    expr,
                    type_only: super_ref.type_only,
                },
            ))
        });
    }

    /// Run a conversion of a type into nodes, and if it fails, drop whatever nodes it
    /// pushed. Nothing is linked yet, so that is a plain truncation.
    fn abandoning(&mut self, convert: impl FnOnce(&mut Self) -> Option<Id>) -> Option<Id> {
        let len = self.table.len();
        let adopted = self.adopted.len();
        let id = convert(self);
        if id.is_none() {
            for (binder, parent) in self.adopted.drain(adopted..).rev() {
                self.table[binder].parent = parent;
            }
            self.table.truncate(len);
        }
        id
    }

    /// Push a type node whose kind [`Index::finish_type`] gives once its parts, which
    /// are its children, are converted. Only a schema item or union member written
    /// on its own line is documented, so only those give an `anchor`.
    fn begin_type(&mut self, parent: Id, span: Span, anchor: Option<Offset>) -> Id {
        self.push_to(
            Some(parent),
            Kind::ConstType(doc::TypeConst::Nil),
            span,
            anchor,
        )
    }

    fn finish_type(&mut self, id: Id, kind: Kind) -> Id {
        self.table[id].kind = kind;
        id
    }

    /// Convert a resolved type into nodes under `parent`, giving the node of its form,
    /// or `None` if it could not be read. A caller abandons what a failure pushed.
    fn type_expr(&mut self, parent: Id, ty: &TypeExpr) -> Option<Id> {
        self.type_expr_at(parent, ty, None)
    }

    /// Like [`Index::type_expr`], documenting the form by the block above `anchor`.
    fn type_expr_at(&mut self, parent: Id, ty: &TypeExpr, anchor: Option<Offset>) -> Option<Id> {
        let id = match ty {
            // Parentheses that only group are not a form of their own, but the form
            // covers them
            TypeExpr::Group { ty: inner, .. } => {
                let id = self.type_expr_at(parent, inner, anchor)?;
                self.table[id].span = Some(ty.span());
                return Some(id);
            }
            TypeExpr::Error => return None,
            _ => self.begin_type(parent, ty.span(), anchor),
        };
        let kind = match ty {
            TypeExpr::Name { head, res, .. } => Kind::NameType {
                head: *head,
                target: res.and_then(|res| res.node),
            },
            TypeExpr::Const { expr } => Kind::ConstType(match expr.fold(self.file)? {
                Const::Sym(span) => doc::TypeConst::Sym(self.file.str(span).into()),
                Const::Str(value) => doc::TypeConst::Str(value.into()),
                Const::Int(value) => doc::TypeConst::Int(value),
                Const::Bool(value) => doc::TypeConst::Bool(value),
                Const::Nil => doc::TypeConst::Nil,
                Const::Bin(_) | Const::F64(_) | Const::Error => return None,
            }),
            TypeExpr::App { base, args, .. } => Kind::AppType {
                base: self.type_expr(id, base)?,
                args: self.type_items(id, args, false)?,
            },
            TypeExpr::Schema { params, .. } => Kind::SchemaType {
                items: self.type_items(id, params, true)?,
            },
            TypeExpr::Parens { params, .. } => Kind::ParensType {
                items: self.type_items(id, params, true)?,
            },
            TypeExpr::Union { members, bars, .. } => {
                // A member is documented above its bar. Without a leading bar, the
                // first member has none, and starts where the union does.
                let unbarred = members.len() - bars.len();
                Kind::UnionType {
                    members: members
                        .iter()
                        .enumerate()
                        .map(|(index, member)| {
                            let bar = index.checked_sub(unbarred).map(|index| bars[index]);
                            self.type_expr_at(id, member, bar.map(|bar| bar.start))
                        })
                        .collect::<Option<_>>()?,
                }
            }
            TypeExpr::Func {
                params,
                input,
                output,
                ret,
                paren_span,
                ..
            } => Kind::FuncType {
                // An unparenthesized parameter starts where the function type does
                items: self.type_items(id, params, paren_span.is_some())?,
                input: self.implicit_type(id, input)?,
                output: self.implicit_type(id, output)?,
                ret: self.type_expr(id, ret)?,
            },
            TypeExpr::Quantified { binders, func, .. } => {
                let binders: alias::Box<[Id]> = binders
                    .binders
                    .iter()
                    .map(|binder| binder.node)
                    .collect::<Option<_>>()?;
                for &binder in &binders {
                    let parent = self.table[binder].parent.replace(id);
                    self.adopted.push((binder, parent));
                }
                Kind::QuantType {
                    binders,
                    func: self.type_expr(id, func)?,
                }
            }
            TypeExpr::Group { .. } | TypeExpr::Error => unreachable!(),
        };
        Some(self.finish_type(id, kind))
    }

    /// Convert an implicit parameter's type. The outer `None` means the type
    /// could not be read, the inner that the implicit is absent.
    fn implicit_type(
        &mut self,
        parent: Id,
        implicit: &Option<Box<Implicit>>,
    ) -> Option<Option<Id>> {
        match implicit {
            Some(implicit) => Some(Some(self.type_expr(parent, &implicit.ty)?)),
            None => Some(None),
        }
    }

    /// Convert schema items, each documented by the block above it if `documented`.
    fn type_items(
        &mut self,
        parent: Id,
        params: &[TypeParam],
        documented: bool,
    ) -> Option<alias::Box<[Id]>> {
        params
            .iter()
            .map(|param| {
                let (quant, ty, start) = match &param.kind {
                    TypeParamKind::Pos { quant, ty } => (quant.as_ref(), Some(ty), None),
                    TypeParamKind::Key { quant, key, ty, .. } => {
                        let span = match key {
                            TypeKey::Sym(span) => *span,
                            TypeKey::Type(key_ty) => key_ty.span(),
                        };
                        (quant.as_ref(), Some(ty), Some(span))
                    }
                    TypeParamKind::AnyPos { star_span } => (None, None, Some(*star_span)),
                    TypeParamKind::AnyKey { star_star_span, ty } => {
                        (None, ty.as_ref(), Some(*star_star_span))
                    }
                    TypeParamKind::Open { ellipsis_span } => (None, None, Some(*ellipsis_span)),
                };
                // The colon precedes the name in the `:Name` shorthand
                let colon_span = match &param.kind {
                    TypeParamKind::Key { colon_span, .. } => Some(*colon_span),
                    _ => None,
                };
                let span = [
                    param.dash_span,
                    quant.map(|quant| quant.span()),
                    start,
                    colon_span,
                ]
                .into_iter()
                .flatten()
                .chain(ty.map(|ty| ty.span()))
                .reduce(|acc, span| acc | span)
                .expect("a type item has a source span");
                let id = self.begin_type(parent, span, documented.then_some(span.start));
                let quant = quant.map(|quant| match quant {
                    TypeQuant::Opt(_) => crate::TypeQuant::Opt,
                    TypeQuant::Star(_) => crate::TypeQuant::Star,
                    TypeQuant::Include(_) => crate::TypeQuant::Include,
                });
                let kind = match &param.kind {
                    TypeParamKind::Pos { .. } => doc::TypeItemKind::Pos { quant },
                    TypeParamKind::Key { key, .. } => doc::TypeItemKind::Key {
                        quant,
                        key: start.expect("a key has a span"),
                        key_ty: match key {
                            TypeKey::Type(key_ty) => Some(self.type_expr(id, key_ty)?),
                            TypeKey::Sym(_) => None,
                        },
                    },
                    TypeParamKind::AnyPos { .. } => doc::TypeItemKind::AnyPos,
                    TypeParamKind::AnyKey { .. } => doc::TypeItemKind::AnyKey,
                    TypeParamKind::Open { .. } => doc::TypeItemKind::Open,
                };
                let ty = match ty {
                    Some(ty) => Some(self.type_expr(id, ty)?),
                    None => None,
                };
                Some(self.finish_type(id, Kind::TypeItem { kind, ty }))
            })
            .collect()
    }

    /// Index a case of the family `parent`: its alternatives, each with its binders and
    /// body, and its result, which links to the binders of the first alternative. An
    /// alternative is documented above its `|`, or above the line of a case without
    /// one. A case that can't be read leaves no nodes.
    fn case(&mut self, scope: &Scope<'_>, parent: Id, case: &mut FamilyCase) {
        let len = self.table.len();
        let id = self.begin_type(parent, case.span(), None);
        let mut read = true;
        for (index, alt) in case.alts.iter_mut().enumerate() {
            let span = alt.span();
            let alt_id = self.begin_type(id, span, Some(span.start));
            let binders = alt.binders.as_mut().map(|(_, binders)| &mut **binders);
            let group = self.binders(scope, Some(alt_id), binders);
            self.ty(&group, &mut alt.body);
            if index == 0
                && let Some((_, result)) = &mut case.result
            {
                self.ty(&group, result);
            }
            read &= self
                .abandoning(|this| {
                    let body = this.type_expr(alt_id, &alt.body)?;
                    Some(this.finish_type(alt_id, Kind::Alternative { body }))
                })
                .is_some();
        }
        if read {
            read = self
                .abandoning(|this| {
                    let result = match &case.result {
                        Some((_, result)) => Some(this.type_expr(id, result)?),
                        None => None,
                    };
                    Some(this.finish_type(id, Kind::Case { result }))
                })
                .is_some();
        }
        if !read {
            for alt in &mut case.alts {
                let binders = alt.binders.as_mut().map(|(_, binders)| &mut **binders);
                for binder in binders.into_iter().flat_map(|binders| &mut binders.binders) {
                    binder.node = None;
                }
            }
            self.table.truncate(len);
        }
    }

    /// Index the binders of a function, method, class or alias, and give the binder
    /// group its types resolve in.
    fn binders<'s>(
        &mut self,
        scope: &'s Scope<'s>,
        parent: Option<Id>,
        binders: Option<&mut Binders>,
    ) -> Scope<'s> {
        let binders = binders.map_or(&mut [][..], |binders| &mut binders.binders[..]);
        // Every binder is in scope of each bound and default, so declare them all first
        let mut slots = Vec::with_capacity(binders.len());
        for binder in binders.iter_mut() {
            let name = binder.ident.span;
            let id = parent.map(|parent| {
                let (kind, sigil) = match binder.kind {
                    BinderKind::Pos => (crate::BinderKind::Pos, None),
                    BinderKind::Key { colon_span } => (crate::BinderKind::Key, Some(colon_span)),
                    BinderKind::Rest { kind, sigil_span } => {
                        (crate::BinderKind::Rest(kind), Some(sigil_span))
                    }
                };
                let span = [
                    sigil,
                    Some(name),
                    binder.bound.as_ref().map(|bound| bound.span()),
                    binder.default.as_ref().map(|default| default.ty.span()),
                ]
                .into_iter()
                .flatten()
                .reduce(|left, right| left | right)
                .unwrap();
                let id = self.push_to(
                    Some(parent),
                    Kind::Binder {
                        name,
                        kind,
                        bound: None,
                        default: None,
                    },
                    span,
                    Some(span.start),
                );
                binder.node = Some(id);
                id
            });
            slots.push((name, id));
        }
        let group = Scope {
            outer: Some(scope),
            kind: ScopeKind::Binders(slots),
            parent: scope.parent,
            loop_target: scope.loop_target,
            return_target: scope.return_target,
        };
        for binder in binders.iter_mut() {
            if let Some(bound) = &mut binder.bound {
                self.ty(&group, &mut bound.ty);
            }
            if let Some(default) = &mut binder.default {
                self.ty(&group, &mut default.ty);
            }
            let Some(id) = binder.node else { continue };
            let bound = binder
                .bound
                .as_ref()
                .and_then(|bound| self.abandoning(|this| this.type_expr(id, &bound.ty)));
            let default = binder
                .default
                .as_ref()
                .and_then(|default| self.abandoning(|this| this.type_expr(id, &default.ty)));
            let Kind::Binder {
                bound: node_bound,
                default: node_default,
                ..
            } = &mut self.table[id].kind
            else {
                unreachable!()
            };
            *node_bound = bound;
            *node_default = default;
        }
        group
    }

    fn block(&mut self, scope: &Scope<'_>, stmts: &mut [Stmt]) {
        let file = self.file;
        // Whether each implementation is `pub`, by name, which its overloads follow
        let impls: FxHashMap<&str, bool> = stmts
            .iter()
            .filter_map(|stmt| match stmt {
                Stmt::Def(def) if !def.is_type_only() => {
                    Some((file.str(def.ident.span), def.pub_span.is_some()))
                }
                _ => None,
            })
            .collect();
        for stmt in stmts.iter_mut() {
            self.predeclare(scope, stmt, &impls);
        }
        if let ScopeKind::Lexical { types, .. } = &scope.kind {
            let mut decls = Vec::new();
            for stmt in stmts.iter() {
                stmt.type_decls(&mut |decl| decls.push((decl.name(), decl.node())));
            }
            let set = types.set(decls);
            debug_assert!(set.is_ok(), "a lexical scope holds one block");
        }
        for stmt in stmts.iter_mut() {
            self.stmt(scope, stmt);
        }
    }

    fn predeclare(&mut self, scope: &Scope<'_>, stmt: &mut Stmt, impls: &FxHashMap<&str, bool>) {
        match stmt {
            Stmt::NlGuard(guard) => self.predeclare(scope, &mut guard.body, impls),
            Stmt::Def(def) if def.is_type_only() => {
                let name = def.ident.span;
                let is_pub = impls.get(self.file.str(name)).copied().unwrap_or(false);
                let id = self.push(
                    scope,
                    Kind::Function {
                        name,
                        is_pub,
                        type_only: true,
                    },
                    def.span(),
                );
                def.node = Some(id);
            }
            Stmt::Def(def) => {
                let name = def.ident.span;
                let span = def.span();
                self.declaration(
                    scope,
                    &mut def.ident,
                    Kind::Function {
                        name,
                        is_pub: def.pub_span.is_some(),
                        type_only: false,
                    },
                    span,
                );
            }
            Stmt::Class(class) if class.is_protocol() => {
                let name = class.ident.span;
                let id = self.push(
                    scope,
                    Kind::Class {
                        name,
                        is_pub: class.pub_span.is_some(),
                        type_only: true,
                    },
                    class.span(),
                );
                class.node = Some(id);
            }
            Stmt::Class(class) => {
                let name = class.ident.span;
                let span = class.span();
                self.declaration(
                    scope,
                    &mut class.ident,
                    Kind::Class {
                        name,
                        is_pub: class.pub_span.is_some(),
                        type_only: false,
                    },
                    span,
                );
            }
            Stmt::Import(import) => self.import(scope, import),
            Stmt::TypeAlias(alias) => {
                let name = alias.ident.span;
                let id = self.push(
                    scope,
                    Kind::Alias {
                        name,
                        is_pub: alias.pub_span.is_some(),
                        opaque: matches!(alias.body, AliasBody::Opaque(_)),
                    },
                    alias.span(),
                );
                alias.node = Some(id);
            }
            Stmt::TypeFamily(family) => {
                let id = self.push(
                    scope,
                    Kind::Family {
                        name: family.ident.span,
                        is_pub: family.pub_span.is_some(),
                    },
                    family.span(),
                );
                family.node = Some(id);
            }
            _ => {}
        }
    }

    fn import(&mut self, scope: &Scope<'_>, import: &mut Import) {
        let is_pub = import.pub_span.is_some();
        for element in &mut import.elements {
            let element_span = element.span();
            match element {
                ImportElement::ModuleAsIs {
                    module,
                    bind,
                    type_only,
                    ..
                } => {
                    let name = self.file.str(*module).split('.').next().unwrap();
                    let name = Span {
                        start: module.start,
                        end: module.start + name.len() as u32,
                    };
                    let kind = Kind::ImportModule {
                        module: *module,
                        name,
                        is_pub,
                        type_only: type_only.is_some(),
                    };
                    if let Some(type_only) = type_only {
                        let id = self.push(scope, kind, element_span);
                        type_only.node = Some(id);
                    } else {
                        self.declaration(scope, bind, kind, element_span);
                    }
                }
                ImportElement::ModuleRenamed {
                    module,
                    bind,
                    type_only,
                    ..
                } => {
                    let kind = Kind::ImportModule {
                        module: *module,
                        name: bind.span,
                        is_pub,
                        type_only: type_only.is_some(),
                    };
                    if let Some(type_only) = type_only {
                        let id = self.push(scope, kind, element_span);
                        type_only.node = Some(id);
                    } else {
                        self.declaration(scope, bind, kind, element_span);
                    }
                }
                ImportElement::Items { module, items, .. } => {
                    for item in items {
                        let item_span = item.span();
                        let (span, bind, type_only) = match item {
                            ImportItem::AsIs {
                                bind, type_only, ..
                            } => (bind.span, bind, type_only),
                            ImportItem::Renamed {
                                item,
                                bind,
                                type_only,
                                ..
                            } => (*item, bind, type_only),
                        };
                        let kind = Kind::ImportItem {
                            module: *module,
                            item: span,
                            name: bind.span,
                            is_pub,
                            type_only: type_only.is_some(),
                        };
                        match type_only {
                            // Only types name the item, so there is no variable to
                            // carry its node
                            Some(type_only) => {
                                let id = self.push(scope, kind, item_span);
                                type_only.node = Some(id);
                            }
                            None => {
                                self.declaration(scope, bind, kind, item_span);
                            }
                        }
                    }
                }
            }
        }
    }

    fn decorators(&mut self, parent: Id, decorators: &mut [Decorator]) {
        for decorator in decorators {
            let target = match &decorator.expr {
                Expr::Ident(ident) => ident.res.and_then(|res| res.node),
                _ => None,
            };
            let callee = (decorator.call()).and_then(|(ident, _)| ident.res?.node);
            self.table.push(Node::new(
                Some(parent),
                Kind::Decorator { target, callee },
                Some(decorator.expr.span()),
                None,
            ));
        }
    }

    fn function(
        &mut self,
        scope: &Scope<'_>,
        func: &mut Function,
        parent: Option<Id>,
        named: bool,
        method: bool,
    ) {
        let mut inner = scope.nested(&mut func.body.vars, parent);
        if named {
            inner.loop_target = None;
            inner.return_target = parent;
        }
        for (i, param) in func.params.iter_mut().enumerate() {
            self.param(&inner, param, true, false, method && i == 0, None);
        }
        self.items_classes(&inner, &mut func.params);
        for (kind, implicit) in [
            (ImplicitKind::In, &mut func.input),
            (ImplicitKind::Out, &mut func.output),
        ] {
            let Some(implicit) = implicit else { continue };
            self.ty(&inner, &mut implicit.ty);
            // An implicit binds no name, so it is only ever a node of its own,
            // as an anonymous rest parameter is
            let id = self.push(
                &inner,
                Kind::ImplicitParam { kind },
                implicit.sigil_span | implicit.ty.span(),
            );
            self.type_node(id, &implicit.ty);
        }
        if let Some(ret) = &mut func.ret {
            self.ty(&inner, &mut ret.ty);
            if let Some(parent) = parent {
                self.type_node(parent, &ret.ty);
            }
        }
        self.block(&inner, &mut func.body.stmts);
    }

    /// Index a parameter, or a name bound by a pattern written like one.
    ///
    /// `extent` is the declaring statement, for a pattern that is one: a name
    /// bound by `let` extends over the whole `let`, however many names share
    /// it, whereas a loop or handler variable extends over itself alone —
    /// there the enclosing construct is a node of its own.
    fn param(
        &mut self,
        scope: &Scope<'_>,
        param: &mut PatItem,
        signature: bool,
        is_pub: bool,
        is_self: bool,
        extent: Option<Span>,
    ) {
        let (kind, span) = Self::param_kind(param);
        let (ident, nested) = match param {
            PatItem::Pos { bind, default, .. } | PatItem::Key { bind, default, .. } => {
                if let Some(default) = default {
                    self.expr(scope, &mut default.expr);
                }
                split_bind(bind)
            }
            PatItem::ConstKey {
                bind,
                key_expr,
                default,
                ..
            } => {
                self.expr(scope, key_expr);
                if let Some(default) = default {
                    self.expr(scope, &mut default.expr);
                }
                split_bind(bind)
            }
            PatItem::Rest { ident, .. } => (ident.as_mut(), None),
        };
        let id = if let Some(ident) = ident {
            let kind = if is_self {
                Kind::SelfParam { name: ident.span }
            } else if signature {
                kind
            } else {
                Kind::Bind {
                    name: ident.span,
                    is_pub,
                }
            };
            let span = if signature {
                span
            } else {
                extent.unwrap_or(ident.span)
            };
            Some(self.declaration(scope, ident, kind, span))
        } else if signature {
            Some(self.push(scope, kind, span))
        } else {
            None
        };
        // A sub-pattern's own bindings are names in the body, never parameters
        if let Some(pattern) = nested {
            self.pattern(scope, pattern, is_pub, extent.filter(|_| !signature));
        }
        let (PatItem::Pos { ty, .. }
        | PatItem::Key { ty, .. }
        | PatItem::ConstKey { ty, .. }
        | PatItem::Rest { ty, .. }) = param;
        self.annot(scope, id, ty);
    }

    /// Index the classes of a pattern's type tests, which run in `scope`, the
    /// current scope, wherever the pattern binds
    fn pattern_classes(&mut self, scope: &Scope<'_>, pattern: &mut Pattern) {
        match pattern {
            Pattern::Constant { .. } | Pattern::Ident(_) => {}
            Pattern::TypeTest(test) => {
                self.reference(scope, &mut test.class.ident);
                self.pattern_classes(scope, &mut test.pattern);
            }
            Pattern::Unpack(items) => self.items_classes(scope, items),
            Pattern::Alt(alt) => {
                for pattern in &mut alt.alts {
                    self.pattern_classes(scope, pattern);
                }
            }
        }
    }

    /// [`Self::pattern_classes`] for the sub-patterns of unpacked items
    fn items_classes(&mut self, scope: &Scope<'_>, items: &mut [PatItem]) {
        for item in items {
            if let PatItem::Pos { bind, .. }
            | PatItem::Key { bind, .. }
            | PatItem::ConstKey { bind, .. } = item
                && let PatBind::Nested { pattern, .. } = bind
            {
                self.pattern_classes(scope, pattern);
            }
        }
    }

    /// Index the bindings of a pattern, which land in `scope`
    fn pattern(
        &mut self,
        scope: &Scope<'_>,
        pattern: &mut Pattern,
        is_pub: bool,
        extent: Option<Span>,
    ) {
        match pattern {
            Pattern::Constant { .. } => {}
            Pattern::TypeTest(test) => self.pattern(scope, &mut test.pattern, is_pub, extent),
            Pattern::Ident(PatIdent { ident, ty, default }) => {
                if let Some(default) = default {
                    self.expr(scope, &mut default.expr);
                }
                let span = extent.unwrap_or_else(|| match ty {
                    Some(ty) => ident.span | ty.span(),
                    None => ident.span,
                });
                let id = self.declaration(
                    scope,
                    ident,
                    Kind::Bind {
                        name: ident.span,
                        is_pub,
                    },
                    span,
                );
                self.annot(scope, Some(id), ty);
            }
            Pattern::Unpack(params) => {
                for param in params {
                    self.param(scope, param, false, is_pub, false, extent);
                }
            }
            Pattern::Alt(alt) => {
                let (first, rest) = alt.alts.split_first_mut().expect("an alternative");
                self.pattern(scope, first, is_pub, extent);
                // The other alternatives bind the first's variables, so their
                // names refer to its declarations
                for pattern in rest {
                    pattern_idents(pattern, &mut |ident| self.reference(scope, ident));
                    self.pattern(scope, pattern, is_pub, extent);
                }
            }
        }
    }

    fn stmt(&mut self, scope: &Scope<'_>, stmt: &mut Stmt) {
        match stmt {
            Stmt::NlGuard(guard) => self.stmt(scope, &mut guard.body),
            Stmt::Prim(prim) => self.prim(scope, prim),
            Stmt::Let(node) => {
                let span = node.span();
                self.prim(scope, &mut node.rhs);
                if let Some((body, else_span)) = &mut node.else_branch {
                    let else_span = *else_span | body.span();
                    self.branch(scope, &mut **body, None, Kind::Else, else_span, Self::block);
                }
                self.pattern_classes(scope, &mut node.bind);
                self.pattern(scope, &mut node.bind, node.pub_span.is_some(), Some(span));
            }
            Stmt::Bind(node) => {
                let span = node.span();
                self.expr(scope, &mut node.expr);
                if let Some((body, else_span)) = &mut node.else_branch {
                    let else_span = *else_span | body.span();
                    self.branch(scope, &mut **body, None, Kind::Else, else_span, Self::block);
                }
                self.pattern_classes(scope, &mut node.bind);
                self.pattern(scope, &mut node.bind, false, Some(span));
            }
            Stmt::Assign(node) => {
                self.lvalue(scope, &mut node.lhs);
                self.prim(scope, &mut node.rhs);
            }
            Stmt::Import(_) => {}
            // The body is resolved once every alias of the block is declared, since it
            // may name a later one
            Stmt::TypeAlias(alias) => {
                if let Some(id) = alias.node {
                    let group = self.binders(scope, Some(id), alias.binders.as_deref_mut());
                    if let AliasBody::Type(ty) = &mut alias.body {
                        self.ty(&group, ty);
                        self.type_node(id, ty);
                    }
                }
            }
            Stmt::TypeFamily(family) => {
                if let Some(id) = family.node {
                    let group = self.binders(scope, Some(id), family.binders.as_deref_mut());
                    for case in &mut family.cases {
                        self.case(&group, id, case);
                    }
                }
            }
            Stmt::Def(def) => {
                let id = def.ident.res.and_then(|res| res.node).or(def.node);
                for decorator in &mut def.decorators {
                    self.expr(scope, &mut decorator.expr);
                }
                if let Some(id) = id {
                    self.decorators(id, &mut def.decorators);
                }
                let group = self.binders(scope, id, def.binders.as_deref_mut());
                self.function(&group, &mut def.func, id, true, false);
            }
            Stmt::Class(class) => self.class(scope, class),
            Stmt::Return(ret) => {
                let span = ret.span();
                self.push(
                    scope,
                    Kind::Return {
                        target: scope.return_target,
                    },
                    span,
                );
                if let Some(expr) = &mut ret.expr {
                    self.expr(scope, expr);
                }
            }
            Stmt::Break(span, _) => {
                self.push(
                    scope,
                    Kind::Break {
                        target: scope.loop_target,
                    },
                    *span,
                );
            }
            Stmt::Continue(span, _) => {
                self.push(
                    scope,
                    Kind::Continue {
                        target: scope.loop_target,
                    },
                    *span,
                );
            }
            Stmt::Throw(node) => self.expr(scope, &mut node.expr),
            Stmt::Loop(node) => {
                let span = node.span();
                self.branch(scope, &mut node.body, None, Kind::Loop, span, Self::block);
            }
            Stmt::While(node) => {
                let span = node.span();
                self.expr(scope, &mut node.expr);
                self.branch(
                    scope,
                    &mut node.body,
                    node.bind.as_mut().map(|bind| &mut bind.pattern),
                    Kind::While,
                    span,
                    Self::block,
                );
            }
            Stmt::For(node) => {
                let span = node.span();
                if let Some(expr) = &mut node.expr {
                    self.expr(scope, expr);
                }
                self.branch(
                    scope,
                    &mut node.body,
                    Some(&mut node.bind),
                    Kind::For,
                    span,
                    Self::block,
                );
            }
        }
    }

    fn class(&mut self, scope: &Scope<'_>, class: &mut Class) {
        let id = class.ident.res.and_then(|res| res.node).or(class.node);
        for decorator in &mut class.decorators {
            self.expr(scope, &mut decorator.expr);
        }
        if let Some(id) = id {
            self.decorators(id, &mut class.decorators);
        }
        let mut group = self.binders(scope, id, class.binders.as_deref_mut());
        // The class's binder group is also the document parent of its members
        group.parent = id.or(scope.parent);
        let scope = &group;
        let file = self.file;
        for super_ref in &mut class.super_refs {
            // A type-only supertype resolves as a type name, and any other as a value
            match &mut super_ref.res {
                Some(res) => {
                    res.node = scope.type_node(file, *res, file.str(super_ref.ident.span));
                }
                None => self.reference(scope, &mut super_ref.ident),
            }
            for ty in super_ref.args.iter_mut().flat_map(TypeParam::tys_mut) {
                self.ty(scope, ty);
            }
            if let Some(id) = id {
                self.super_node(id, super_ref);
            }
        }
        // Whether each implementation is `pub`, in declaration order, which its
        // overloads follow (first implementation after the overload, or last before).
        // A protocol's own member is its overloads' implementation.
        let mut impls: FxHashMap<&str, Vec<(usize, bool)>> = FxHashMap::default();
        for (index, member) in class.body.members.iter().enumerate() {
            if let ClassMember::Method(method) = member
                && method.at_span.is_none()
                && method.special.is_none()
            {
                impls
                    .entry(file.str(method.name_span))
                    .or_default()
                    .push((index, method.pub_span.is_some()));
            }
        }
        for (index, member) in class.body.members.iter_mut().enumerate() {
            match member {
                ClassMember::Method(method) => {
                    let span = method.span();
                    let kind = if method.special.is_some() {
                        // The parentheses are how a protocol name is written,
                        // so they are part of the name: the source says
                        // `(init)` and never `init`.  They sit directly
                        // around it, so the name reaches them by adjacency.
                        Kind::SpecialMethod {
                            name: method.name_span.before_left_char()
                                | method.name_span.after_right_char(),
                            type_only: method.at_span.is_some(),
                        }
                    } else {
                        let is_pub = if method.at_span.is_some() {
                            impls
                                .get(file.str(method.name_span))
                                .and_then(|list| {
                                    list.iter()
                                        .find(|&&(impl_idx, _)| impl_idx > index)
                                        .or_else(|| list.last())
                                        .map(|&(_, is_pub)| is_pub)
                                })
                                .unwrap_or(false)
                        } else {
                            method.pub_span.is_some()
                        };
                        Kind::Method {
                            name: method.name_span,
                            is_pub,
                            type_only: method.at_span.is_some(),
                        }
                    };
                    let id = self.push(scope, kind, span);
                    method.node = Some(id);
                    for decorator in &mut method.decorators {
                        self.expr(scope, &mut decorator.expr);
                    }
                    self.decorators(id, &mut method.decorators);
                    let group = self.binders(scope, Some(id), method.binders.as_deref_mut());
                    let receiver = method.scope != MemberScope::Static;
                    self.function(&group, &mut method.func, Some(id), true, receiver);
                }
                ClassMember::Field(field) => {
                    // Every name in a `field x y` shares the declaration, so
                    // they share its extent and its documentation too.
                    let span = field.span();
                    for decorator in &mut field.decorators {
                        self.expr(scope, &mut decorator.expr);
                    }
                    match &mut field.init {
                        FieldInit::None => {}
                        FieldInit::Expr(expr) | FieldInit::Const(expr, _) => self.expr(scope, expr),
                        FieldInit::Thunk(func) => self.function(scope, func, None, true, true),
                    }
                    if let Some(annot) = &mut field.ty {
                        self.ty(scope, &mut annot.ty);
                    }
                    for name in &mut field.fields {
                        let id = self.push(
                            scope,
                            Kind::Field {
                                name: name.ident.span,
                                is_pub: field.pub_span.is_some(),
                            },
                            span,
                        );
                        name.node = Some(id);
                        // The names share the annotation, but each is described by it
                        if let Some(annot) = &field.ty {
                            self.type_node(id, &annot.ty);
                        }
                        self.decorators(id, &mut field.decorators);
                    }
                }
            }
        }
    }

    fn prim(&mut self, scope: &Scope<'_>, prim: &mut PrimStmt) {
        match prim {
            PrimStmt::Expr(expr) => self.expr(scope, expr),
            PrimStmt::If(node) => self.if_body(scope, node, false, Self::block),
            PrimStmt::Match(node) => self.match_body(scope, node, Self::block),
            PrimStmt::Try(node) => {
                // A handler is a node of its own, so the `try` covers its own
                // body alone: sibling constructs stay disjoint.
                let span = node.try_span | node.body.span();
                let id = self.push(scope, Kind::Try, span);
                self.function(scope, &mut node.body, Some(id), false, false);
                for handler in &mut node.handlers {
                    let span = handler.span();
                    if let Some(expr) = &mut handler.class_expr {
                        self.expr(scope, expr);
                    }
                    let id = self.push(scope, Kind::Catch, span);
                    self.function(scope, &mut handler.func, Some(id), false, false);
                }
                if let Some((func, span)) = &mut node.finally {
                    let span = *span | func.span();
                    let id = self.push(scope, Kind::Finally, span);
                    self.function(scope, func, Some(id), false, false);
                }
            }
        }
    }

    fn branch<T: Body>(
        &mut self,
        scope: &Scope<'_>,
        body: &mut T,
        mut pattern: Option<&mut Pattern>,
        kind: Kind,
        span: Span,
        visit: fn(&mut Self, &Scope<'_>, &mut [T::Element]),
    ) {
        let is_loop = matches!(kind, Kind::While | Kind::Loop | Kind::For);
        // A `for` matches its pattern in its body, as a `let` in it would; a
        // condition is tested before its branch is entered
        let is_for = matches!(kind, Kind::For | Kind::ForElem);
        if !is_for && let Some(pattern) = pattern.as_deref_mut() {
            self.pattern_classes(scope, pattern);
        }
        let id = self.push(scope, kind, span);
        let (vars, elems) = body.parts();
        let mut inner = scope.nested(vars, Some(id));
        if is_loop {
            inner.loop_target = Some(id);
        }
        if let Some(pattern) = pattern {
            if is_for {
                self.pattern_classes(&inner, pattern);
            }
            self.pattern(&inner, pattern, false, None);
        }
        visit(self, &inner, elems);
    }

    fn if_body<T: Body>(
        &mut self,
        scope: &Scope<'_>,
        node: &mut If<T>,
        elem: bool,
        visit: fn(&mut Self, &Scope<'_>, &mut [T::Element]),
    ) {
        for branch in
            std::iter::once(&mut node.tbranch).chain(node.elif_branches.iter_mut().map(|(b, _)| b))
        {
            let span = branch.span();
            self.expr(scope, &mut branch.expr);
            self.branch(
                scope,
                &mut branch.body,
                branch.bind.as_mut().map(|b| &mut b.pattern),
                if elem { Kind::IfElem } else { Kind::If },
                span,
                visit,
            );
        }
        if let Some((body, span)) = &mut node.else_branch {
            let span = *span | body.span();
            self.branch(scope, body, None, Kind::Else, span, visit);
        }
    }

    /// A `match` of either form, whose bodies `visit` indexes
    fn match_body<T: Body>(
        &mut self,
        scope: &Scope<'_>,
        node: &mut Match<T>,
        visit: fn(&mut Self, &Scope<'_>, &mut [T::Element]),
    ) {
        self.expr(scope, &mut node.scrutinee);
        for arm in &mut node.arms {
            let span = arm.span();
            let id = self.push(scope, Kind::Arm, span);
            self.pattern_classes(scope, &mut arm.pattern);
            let (vars, elems) = arm.body.parts();
            let inner = scope.nested(vars, Some(id));
            self.pattern(&inner, &mut arm.pattern, false, None);
            if let Some(guard) = &mut arm.guard {
                self.expr(&inner, &mut guard.expr);
                if let Some(bind) = &mut guard.bind {
                    self.pattern_classes(&inner, &mut bind.pattern);
                    self.pattern(&inner, &mut bind.pattern, false, None);
                }
            }
            visit(self, &inner, elems);
        }
    }

    fn for_elem<T: Element>(&mut self, scope: &Scope<'_>, node: &mut For<ExprBody<T>>) {
        let span = node.span();
        if let Some(expr) = &mut node.expr {
            self.expr(scope, expr);
        }
        self.branch(
            scope,
            &mut node.body,
            Some(&mut node.bind),
            Kind::ForElem,
            span,
            Self::elements,
        );
    }

    fn elements<T: Element>(&mut self, scope: &Scope<'_>, elems: &mut [T]) {
        for elem in elems {
            elem.index(self, scope);
        }
    }

    fn lvalue(&mut self, scope: &Scope<'_>, value: &mut LValue) {
        match value {
            LValue::Ident(ident) => self.reference(scope, ident),
            LValue::Field { object, .. } | LValue::PrivateField { object, .. } => {
                self.expr(scope, object)
            }
            LValue::Index { exprs, .. } => {
                for expr in exprs.iter_mut() {
                    self.expr(scope, expr);
                }
            }
        }
    }

    fn expr(&mut self, scope: &Scope<'_>, expr: &mut Expr) {
        match expr {
            Expr::Ident(ident) => self.reference(scope, ident),
            Expr::Group { expr, .. } | Expr::Unary { expr, .. } => self.expr(scope, expr),
            Expr::Cast { expr, annot, .. } => {
                self.expr(scope, expr);
                self.ty(scope, &mut annot.ty);
            }
            Expr::Binary { exprs, .. } | Expr::Index { exprs, .. } => {
                for expr in exprs.iter_mut() {
                    self.expr(scope, expr);
                }
            }
            Expr::Logical { exprs, .. } => {
                for expr in exprs {
                    self.expr(scope, expr);
                }
            }
            Expr::Range { exprs, .. } => {
                for expr in exprs.iter_mut().flatten() {
                    self.expr(scope, expr);
                }
            }
            Expr::Lambda {
                func,
                binders,
                do_span,
            } => {
                let span = func.span();
                let span = do_span.map_or(span, |do_span| do_span | span);
                let id = self.push(scope, Kind::Lambda, span);
                // Only written binders make a group, as type name resolution has it
                match binders {
                    Some((_, binders)) => {
                        let group = self.binders(scope, Some(id), Some(binders));
                        self.function(&group, func, Some(id), false, false);
                    }
                    None => self.function(scope, func, Some(id), false, false),
                }
            }
            Expr::Call { arg0, args, .. } => {
                self.expr(scope, arg0);
                for arg in args {
                    arg.index(self, scope);
                }
            }
            Expr::Get { object, .. } => self.expr(scope, object),
            Expr::Array { elems, .. } | Expr::Tuple { elems, .. } => {
                for elem in elems {
                    elem.index(self, scope);
                }
            }
            Expr::Pack { args, .. } => {
                for arg in args {
                    arg.index(self, scope);
                }
            }
            Expr::Dict { elems, .. } => {
                for elem in elems {
                    elem.index(self, scope);
                }
            }
            Expr::Concat { exprs, .. }
            | Expr::FmtSeq { exprs, .. }
            | Expr::BinConcat { exprs, .. } => {
                for expr in exprs.iter_mut() {
                    self.expr(scope, expr);
                }
            }
            Expr::Fmt { value, spec, .. } => {
                self.expr(scope, value);
                for expr in [&mut spec.width, &mut spec.precision].into_iter().flatten() {
                    self.expr(scope, expr);
                }
            }
            Expr::FmtParam { spec, .. } => {
                for expr in [&mut spec.width, &mut spec.precision].into_iter().flatten() {
                    self.expr(scope, expr);
                }
            }
            Expr::Escape(..)
            | Expr::Fold(..)
            | Expr::EscapeByte(..)
            | Expr::Stub(_)
            | Expr::Literal(_)
            | Expr::Int(..)
            | Expr::VerbatimInt(..)
            | Expr::F64(..)
            | Expr::VerbatimF64(..)
            | Expr::Bool(..)
            | Expr::Nil(_)
            | Expr::Sym(_)
            | Expr::Error => {}
        }
    }
}

/// The body of a construct, whether statements or the elements of a literal.
///
/// The [`AstNode`] bound is what lets a construct's extent be taken from
/// the tree rather than guessed at from the keyword that introduces it.
trait Body: AstNode {
    type Element;
    fn parts(&mut self) -> (&mut [Var], &mut [Self::Element]);
}
impl Body for Block {
    type Element = Stmt;
    fn parts(&mut self) -> (&mut [Var], &mut [Stmt]) {
        (&mut self.vars, &mut self.stmts)
    }
}
impl<T: AstNode> Body for ExprBody<T> {
    type Element = T;
    fn parts(&mut self) -> (&mut [Var], &mut [T]) {
        (&mut self.vars, &mut self.elems)
    }
}

trait Element: AstNode {
    fn index(&mut self, index: &mut Index<'_>, scope: &Scope<'_>);
}
impl Element for Arg {
    fn index(&mut self, index: &mut Index<'_>, scope: &Scope<'_>) {
        match self {
            Self::Pos(node) => index.expr(scope, &mut node.expr),
            Self::Key(node) => index.expr(scope, &mut node.expr),
            Self::Expand(node) => index.expr(scope, &mut node.expr),
            Self::DynamicKey(node) => {
                index.expr(scope, &mut node.key);
                index.expr(scope, &mut node.value);
            }
            Self::For(node) => index.for_elem(scope, node),
            Self::If(node) => index.if_body(scope, node, true, Index::elements),
            Self::Match(node) => index.match_body(scope, node, Index::elements),
        }
    }
}
impl Element for ArrayElem {
    fn index(&mut self, index: &mut Index<'_>, scope: &Scope<'_>) {
        match self {
            Self::Single(node) => index.expr(scope, &mut node.expr),
            Self::Expand(node) => index.expr(scope, &mut node.expr),
            Self::For(node) => index.for_elem(scope, node),
            Self::If(node) => index.if_body(scope, node, true, Index::elements),
            Self::Match(node) => index.match_body(scope, node, Index::elements),
        }
    }
}
impl Element for DictElem {
    fn index(&mut self, index: &mut Index<'_>, scope: &Scope<'_>) {
        match self {
            Self::Single(node) => index.expr(scope, &mut node.expr),
            Self::Key(node) => index.expr(scope, &mut node.expr),
            Self::Pair(node) => {
                index.expr(scope, &mut node.key);
                index.expr(scope, &mut node.value);
            }
            Self::Expand(node) => index.expr(scope, &mut node.expr),
            Self::For(node) => index.for_elem(scope, node),
            Self::If(node) => index.if_body(scope, node, true, Index::elements),
            Self::Match(node) => index.match_body(scope, node, Index::elements),
        }
    }
}
