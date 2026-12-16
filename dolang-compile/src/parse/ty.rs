use super::{
    ExprMode, Parser, Result, Scope,
    diag::{
        BracketType, DuplicateImplicit, ExtraQuant, ImplicitInSchema, ImplicitWithoutArrow,
        InvalidConstType, KeyedInclusion, KeyedStarStar, NonConstExpr, OptionalQuant,
        QuantifiedImplicit, QuantifiedInclusion, QuantifiedNonFunction, SyntaxDiag,
    },
    stream::ExpectKind,
};
use crate::{
    RestKind,
    ast::{
        Annot, Binder, BinderDefault, BinderKind, Binders, Const, FamilyAlt, FamilyCase, Ident,
        Implicit, Implicits, RetType, TypeExpr, TypeFamily, TypeKey, TypeParam, TypeParamKind,
        TypeQuant, visit::Node,
    },
    lex::{Keyword, Mode, Op, Token, TokenInfo},
    source::Span,
};

/// What a list of type parameters belongs to
#[derive(Clone, Copy, PartialEq, Eq)]
enum Params {
    /// A function type's, in `()`
    Func,
    /// A schema's, in `{}`
    Schema,
    /// An array type's, in `[]`
    Array,
    /// Type arguments, in `[]`
    Args,
    /// A vertical schema introduced by `$`.
    Vertical,
    /// The items of a family case written on one line, each value compact
    Line,
}

impl Params {
    fn close(self) -> ExpectKind {
        match self {
            Params::Func => ExpectKind::RightParen,
            Params::Schema => ExpectKind::RightBrace,
            Params::Array | Params::Args => ExpectKind::RightBracket,
            // A line isn't delimited; it ends where the case does
            Params::Vertical | Params::Line => ExpectKind::Dedent,
        }
    }

    fn is_close(self, info: &TokenInfo) -> bool {
        matches!(
            (self, info),
            (Params::Func, TokenInfo::RightParen)
                | (Params::Schema, TokenInfo::RightBrace)
                | (Params::Array | Params::Args, TokenInfo::RightBracket)
                | (Params::Vertical, TokenInfo::Dedent)
                | (Params::Line, TokenInfo::Dedent | TokenInfo::FatArrow)
        )
    }
}

/// Returns the kind of rest a parameter's or binder's sigil introduces, if it is
/// one.
/// What precedes an item's element: a quantifier, or `**`, which begins an element
/// of its own
enum Prefix {
    Quant(TypeQuant),
    StarStar(Span),
}

impl Prefix {
    fn span(&self) -> Span {
        match self {
            Prefix::Quant(quant) => quant.span(),
            Prefix::StarStar(span) => *span,
        }
    }
}

fn rest_sigil(info: &TokenInfo) -> Option<RestKind> {
    match info {
        TokenInfo::Ellipsis => Some(RestKind::Mixed),
        TokenInfo::Op(Op::Star) => Some(RestKind::Pos),
        TokenInfo::Op(Op::StarStar) => Some(RestKind::Key),
        _ => None,
    }
}

/// A parenthesized type expression, whose meaning is not known until a `->`
/// either follows it, making it a function type's parameters, or does not,
/// making it a grouped type
enum Group {
    Type(TypeExpr),
    Params {
        params: Vec<TypeParam>,
        implicits: Implicits,
        paren_span: Span,
    },
}

/// How a layout type ended. A consumed block's dedent also ends its item,
/// even when the lexer does not emit a statement separator after it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LayoutEnd {
    Compact,
    Space,
    Block,
}

impl Parser<'_> {
    /// An alias RHS may introduce layout, unlike a compact annotation.
    pub(super) fn parse_type_alias_body(&mut self, scope: &mut Scope) -> Result<(TypeExpr, bool)> {
        let (ty, end) = self.parse_type_layout_value(scope)?;
        Ok((ty, end == LayoutEnd::Block))
    }

    /// Parse a type and an optional vertical schema application. The ending
    /// records whether whitespace or a completed block separates the next item.
    fn parse_type_layout_value(&mut self, scope: &mut Scope) -> Result<(TypeExpr, LayoutEnd)> {
        if let Some(token!(TokenInfo::Dollar)) = self.peek()? {
            let dollar_span = self.advance();
            self.expect(scope, &[ExpectKind::Indent])?;
            return Ok((
                self.parse_type_layout_body(scope, dollar_span, true)?,
                LayoutEnd::Block,
            ));
        }
        let ty = self.parse_type_compact(scope)?;
        let separated = if let Some(token!(TokenInfo::ArgSep)) = self.peek()? {
            self.advance();
            true
        } else {
            false
        };
        if !separated {
            return Ok((ty, LayoutEnd::Compact));
        }
        let next = self.peek()?;
        let ellipsis_span = if let Some(token!(TokenInfo::Ellipsis)) = next {
            Some(self.advance())
        } else {
            None
        };
        if ellipsis_span.is_none() && !matches!(next, Some(token!(TokenInfo::Dollar))) {
            return Ok((ty, LayoutEnd::Space));
        }
        let dollar_span = self.expect(scope, &[ExpectKind::Dollar])?;
        self.expect(scope, &[ExpectKind::Indent])?;
        let schema = self.parse_type_layout_body(scope, dollar_span, false)?;
        let arg = TypeParam {
            dash_span: None,
            kind: TypeParamKind::Pos {
                quant: ellipsis_span.map(TypeQuant::Include),
                ty: schema,
            },
            delim_span: None,
        };
        let ty = match ty {
            TypeExpr::App {
                base,
                mut args,
                bracket_span,
            } => {
                args.push(arg);
                TypeExpr::App {
                    base,
                    args,
                    bracket_span,
                }
            }
            base => TypeExpr::App {
                base: Box::new(base),
                args: vec![arg],
                bracket_span: None,
            },
        };
        Ok((ty, LayoutEnd::Block))
    }

    /// The opening indentation has already been consumed.
    fn parse_type_layout_body(
        &mut self,
        scope: &mut Scope,
        dollar_span: Span,
        allow_union: bool,
    ) -> Result<TypeExpr> {
        let depth = self.indent_depth();
        match self.parse_type_layout_body_inner(scope, dollar_span, allow_union) {
            Ok(ty) => Ok(ty),
            Err(_) => {
                self.resync_indent(depth);
                Ok(TypeExpr::Error)
            }
        }
    }

    fn parse_type_layout_body_inner(
        &mut self,
        scope: &mut Scope,
        dollar_span: Span,
        allow_union: bool,
    ) -> Result<TypeExpr> {
        while matches!(self.peek()?, Some(token!(TokenInfo::StmtSep))) {
            self.advance();
        }
        if allow_union && matches!(self.peek()?, Some(token!(TokenInfo::Op(Op::Bar)))) {
            let mut ty = self.parse_type_layout_union(scope)?;
            if let TypeExpr::Union {
                dollar_span: span, ..
            } = &mut ty
            {
                *span = Some(dollar_span);
            }
            self.expect(scope, &[ExpectKind::Dedent])?;
            return Ok(ty);
        }
        let params = self.parse_type_layout_items(scope)?;
        Ok(TypeExpr::Schema {
            params,
            brace_span: None,
            dollar_span: Some(dollar_span),
        })
    }

    /// Parse the items of a vertical schema through the `Dedent` that closes it.
    fn parse_type_layout_items(&mut self, scope: &mut Scope) -> Result<Vec<TypeParam>> {
        let mut params = Vec::new();
        let mut line_start = true;
        loop {
            match self.peek()? {
                Some(token!(TokenInfo::Dedent)) if !params.is_empty() => {
                    self.advance();
                    break;
                }
                Some(token!(TokenInfo::StmtSep)) => {
                    self.advance();
                    line_start = true;
                }
                None => return Err(self.syntax_error(scope, None, "expected schema item")),
                token => {
                    let dash_span = if let Some(token!(TokenInfo::Op(Op::Minus))) = token {
                        if !line_start {
                            let token = self.peek()?;
                            return Err(self.syntax_error(
                                scope,
                                token,
                                "expected positional type item",
                            ));
                        }
                        let dash = self.advance();
                        let sep = self.expect(scope, &[ExpectKind::ArgSep])?;
                        self.add_indent(sep.end);
                        Some(dash)
                    } else {
                        None
                    };
                    let (mut param, end) =
                        self.parse_type_layout_item(scope, Params::Vertical, dash_span.is_some())?;
                    param.dash_span = dash_span;
                    let positional = matches!(
                        param.kind,
                        TypeParamKind::Pos {
                            quant: None | Some(TypeQuant::Opt(_) | TypeQuant::Star(_)),
                            ..
                        }
                    );
                    if !line_start && !positional {
                        let token = Some(Token {
                            info: TokenInfo::Colon,
                            span: param.span(),
                        });
                        return Err(self.syntax_error(
                            scope,
                            token,
                            "only positional type items may be bin-packed",
                        ));
                    }
                    params.push(param);
                    line_start = end == LayoutEnd::Block;
                    if dash_span.is_some() {
                        self.expect_item_end(scope)?;
                        while matches!(self.peek()?, Some(token!(TokenInfo::StmtSep))) {
                            self.advance();
                        }
                        self.expect(scope, &[ExpectKind::Dedent])?;
                        line_start = true;
                    } else if end != LayoutEnd::Block && (!positional || end == LayoutEnd::Compact)
                    {
                        self.expect_item_end(scope)?;
                    }
                }
            }
        }
        Ok(params)
    }

    /// Parse a schema family, after its `@` and at its `match`.
    pub(super) fn parse_family(
        &mut self,
        scope: &mut Scope,
        pub_span: Option<Span>,
        at_span: Span,
    ) -> Result<TypeFamily> {
        let match_span = self.expect(scope, &[ExpectKind::Keyword(Keyword::Match)])?;
        self.expect(scope, &[ExpectKind::ArgSep])?;
        let ident = match decay_ident!(self.next()?) {
            Some(token!(TokenInfo::Ident, span)) => Ident::new(span),
            other => return Err(self.syntax_error(scope, other, "expected family name")),
        };
        let binders = self.parse_binders(scope)?;
        if let Some(token!(TokenInfo::ArgSep)) = self.peek()? {
            self.advance();
        }
        let token = self.peek()?;
        if !matches!(token, Some(token!(TokenInfo::Indent))) {
            return Err(self.syntax_error(scope, token, "expected an indented block of cases"));
        }
        self.advance();
        let depth = self.indent_depth();
        let mut cases = Vec::new();
        if self.parse_family_cases(scope, &mut cases).is_err() {
            self.resync_indent(depth);
        }
        Ok(TypeFamily {
            ident,
            binders,
            cases,
            match_span,
            at_span,
            pub_span,
            node: None,
        })
    }

    /// Parse the cases of a family through the `Dedent` that closes its block.
    fn parse_family_cases(&mut self, scope: &mut Scope, cases: &mut Vec<FamilyCase>) -> Result<()> {
        loop {
            match self.peek()? {
                Some(token!(TokenInfo::StmtSep)) => {
                    self.advance();
                }
                Some(token!(TokenInfo::Dedent)) if !cases.is_empty() => {
                    self.advance();
                    return Ok(());
                }
                Some(token!(TokenInfo::Op(Op::Bar))) => cases.push(self.parse_family_run(scope)?),
                Some(token!(TokenInfo::FatArrow)) | None => {
                    let token = self.peek()?;
                    return Err(self.syntax_error(scope, token, "expected case"));
                }
                _ => cases.push(self.parse_family_line(scope)?),
            }
        }
    }

    /// Parse a run of `|` alternatives and the result that ends it, which starts a line
    /// of its own at the `|`, since it belongs to the run and not to an item.
    fn parse_family_run(&mut self, scope: &mut Scope) -> Result<FamilyCase> {
        let mut alts = Vec::new();
        loop {
            while matches!(self.peek()?, Some(token!(TokenInfo::StmtSep))) {
                self.advance();
            }
            match self.peek()? {
                Some(token!(TokenInfo::Op(Op::Bar))) => alts.push(self.parse_family_alt(scope)?),
                Some(token!(TokenInfo::FatArrow)) => break,
                token => {
                    return Err(self.syntax_error(
                        scope,
                        token,
                        "expected `|` alternative or `=>` ending the alternatives",
                    ));
                }
            }
        }
        let result = self.parse_family_result(scope)?;
        Ok(FamilyCase {
            alts,
            result: Some(result),
        })
    }

    /// Parse an alternative at its `|`: its binders and its items in vertical layout.
    fn parse_family_alt(&mut self, scope: &mut Scope) -> Result<FamilyAlt> {
        let bar_span = self.advance();
        let sep = self.expect(scope, &[ExpectKind::ArgSep])?;
        self.add_indent(sep.end);
        let binders = self.parse_family_binders(scope)?;
        let params = self.parse_type_layout_items(scope)?;
        Ok(FamilyAlt {
            bar_span: Some(bar_span),
            binders,
            body: family_body(params),
            result_res: Vec::new(),
        })
    }

    /// Parse a case written on one line: its binders, its items, which may all be
    /// keyed, and its result.
    fn parse_family_line(&mut self, scope: &mut Scope) -> Result<FamilyCase> {
        let binders = self.parse_family_binders(scope)?;
        let mut params = Vec::new();
        loop {
            let (param, end) = self.parse_type_layout_item(scope, Params::Line, false)?;
            params.push(param);
            let mut separated = end != LayoutEnd::Compact;
            while let Some(token!(TokenInfo::ArgSep)) = self.peek()? {
                self.advance();
                separated = true;
            }
            match self.peek()? {
                None
                | Some(token!(TokenInfo::StmtSep | TokenInfo::Dedent | TokenInfo::FatArrow)) => {
                    break;
                }
                token if !separated => {
                    return Err(self.syntax_error(scope, token, "expected end of item"));
                }
                _ => {}
            }
        }
        let result = if matches!(self.peek()?, Some(token!(TokenInfo::FatArrow))) {
            Some(self.parse_family_result(scope)?)
        } else {
            None
        };
        Ok(FamilyCase {
            alts: vec![FamilyAlt {
                bar_span: None,
                binders,
                body: family_body(params),
                result_res: Vec::new(),
            }],
            result,
        })
    }

    /// Parse `@[...]` binders for an alternative, if there are any.
    fn parse_family_binders(&mut self, scope: &mut Scope) -> Result<Option<(Span, Box<Binders>)>> {
        if !matches!(self.peek()?, Some(token!(TokenInfo::At))) {
            return Ok(None);
        }
        let at_span = self.advance();
        let Some(binders) = self.parse_binders(scope)? else {
            let token = self.peek()?;
            return Err(self.syntax_error(scope, token, "expected `[` after `@` in a case"));
        };
        if let Some(token!(TokenInfo::ArgSep)) = self.peek()? {
            self.advance();
        }
        // What an unconstrained binder is doesn't depend on the case
        for default in binders
            .binders
            .iter()
            .filter_map(|binder| binder.default.as_ref())
        {
            self.fail = true;
            self.diags.push(SyntaxDiag::new(
                default.equal_span | default.ty.span(),
                "a case's binder can't have a default",
            ));
        }
        Ok(Some((at_span, binders)))
    }

    /// Parse a case's `=> F[...]` at its `=>`, through the end of its item.
    fn parse_family_result(&mut self, scope: &mut Scope) -> Result<(Span, TypeExpr)> {
        let arrow_span = self.advance();
        self.expect(scope, &[ExpectKind::ArgSep])?;
        let ty = self.with_inline_shell(|this| this.parse_type_compact(scope))?;
        self.expect_item_end(scope)?;
        Ok((arrow_span, ty))
    }

    fn parse_type_layout_item(
        &mut self,
        scope: &mut Scope,
        list: Params,
        dashed: bool,
    ) -> Result<(TypeParam, LayoutEnd)> {
        let (prefix, token) = self.parse_type_quant()?;
        if let Some(ref token @ token!(TokenInfo::Op(Op::Lt | Op::Gt))) = token {
            self.fail = true;
            self.diags.push(ImplicitInSchema(token.span));
            if let Some(prefix) = &prefix {
                self.diags.push(QuantifiedImplicit(prefix.span()));
            }
            self.advance();
        }
        let (kind, end) = self.parse_type_element(scope, list, prefix, dashed)?;
        if dashed && matches!(kind, TypeParamKind::Key { .. }) {
            return Err(self.syntax_error(scope, token, "expected positional type after `-`"));
        }
        Ok((
            TypeParam {
                dash_span: None,
                kind,
                delim_span: None,
            },
            end,
        ))
    }

    fn parse_type_layout_key_value(&mut self, scope: &mut Scope) -> Result<(TypeExpr, LayoutEnd)> {
        if matches!(self.peek()?, Some(token!(TokenInfo::Indent))) {
            self.advance();
            let ty = self.parse_type_layout_union(scope)?;
            self.expect(scope, &[ExpectKind::Dedent])?;
            return Ok((ty, LayoutEnd::Block));
        }
        self.expect(scope, &[ExpectKind::ArgSep])?;
        self.parse_type_layout_value(scope)
    }

    /// A run of alternatives, without consuming the enclosing indentation.
    fn parse_type_layout_union(&mut self, scope: &mut Scope) -> Result<TypeExpr> {
        let mut members = Vec::new();
        let mut bars = Vec::new();
        loop {
            if matches!(self.peek()?, Some(token!(TokenInfo::StmtSep))) {
                self.advance();
                continue;
            }
            if !matches!(self.peek()?, Some(token!(TokenInfo::Op(Op::Bar)))) {
                break;
            }
            bars.push(self.advance());
            let sep = self.expect(scope, &[ExpectKind::ArgSep])?;
            self.add_indent(sep.end);
            members.push(self.parse_type_layout_value(scope)?.0);
            self.expect_item_end(scope)?;
            while matches!(self.peek()?, Some(token!(TokenInfo::StmtSep))) {
                self.advance();
            }
            self.expect(scope, &[ExpectKind::Dedent])?;
        }
        if members.is_empty() {
            let token = self.peek()?;
            return Err(self.syntax_error(scope, token, "expected `|` union alternative"));
        }
        Ok(TypeExpr::Union {
            members,
            bars,
            dollar_span: None,
        })
    }

    /// Parse a `@` annotation if one is next.
    pub(super) fn parse_annot(&mut self, scope: &mut Scope) -> Result<Option<Box<Annot>>> {
        self.parse_annot_with_ellipsis(scope, false)
            .map(|(annot, _)| annot)
    }

    pub(super) fn parse_annot_with_ellipsis(
        &mut self,
        scope: &mut Scope,
        allow_ellipsis: bool,
    ) -> Result<(Option<Box<Annot>>, Option<Span>)> {
        match self.peek()? {
            Some(token!(TokenInfo::At)) => {
                let at_span = self.advance();
                let (annot, ellipsis) = self.parse_annot_type(scope, at_span, allow_ellipsis)?;
                Ok((Some(annot), ellipsis))
            }
            _ => Ok((None, None)),
        }
    }

    /// Parse an annotation's type, after its consumed `@` or `!@`.
    pub(super) fn parse_annot_type(
        &mut self,
        scope: &mut Scope,
        at_span: Span,
        allow_ellipsis: bool,
    ) -> Result<(Box<Annot>, Option<Span>)> {
        let mut ellipsis = None;
        if let Some(token!(TokenInfo::ArgSep)) = self.peek()? {
            self.advance();
        }
        let ty = self.with_inline_shell(|this| {
            if allow_ellipsis && matches!(this.peek()?, Some(token!(TokenInfo::Ellipsis))) {
                ellipsis = Some(this.advance());
            }
            this.parse_type_compact(scope)
        })?;
        Ok((Box::new(Annot { at_span, ty }), ellipsis))
    }

    /// Parse a `->` return type if one is next.
    pub(super) fn parse_ret_type(&mut self, scope: &mut Scope) -> Result<Option<Box<RetType>>> {
        let Some(token!(TokenInfo::Arrow)) = self.peek()? else {
            return Ok(None);
        };
        let arrow_span = self.advance();
        let ty = self.with_inline_shell(|this| {
            this.expect(scope, &[ExpectKind::ArgSep])?;
            this.parse_type_compact(scope)
        })?;
        Ok(Some(Box::new(RetType { arrow_span, ty })))
    }

    /// Parse the binders in `[]` after a declared name if they are next.
    pub(super) fn parse_binders(&mut self, scope: &mut Scope) -> Result<Option<Box<Binders>>> {
        let Some(token!(TokenInfo::LeftBracket)) = self.peek()? else {
            return Ok(None);
        };
        let open = self.advance();
        self.with_mode(Mode::FullExpr, |this| {
            let mut binders = Vec::new();
            let close = loop {
                if let Some(token!(TokenInfo::RightBracket)) = this.peek()?
                    && !binders.is_empty()
                {
                    break this.advance();
                }
                let (kind, ident) = match this.next()? {
                    Some(token!(TokenInfo::DittoKey, span)) => (
                        BinderKind::Key {
                            colon_span: span.before_left_char(),
                        },
                        span,
                    ),
                    Some(token) if let Some(kind) = rest_sigil(&token.info) => {
                        let ident = this.expect(scope, &[ExpectKind::Ident])?;
                        (
                            BinderKind::Rest {
                                kind,
                                sigil_span: token.span,
                            },
                            ident,
                        )
                    }
                    token => match decay_ident!(token) {
                        Some(token!(TokenInfo::Ident, span)) => (BinderKind::Pos, span),
                        token => return Err(this.syntax_error(scope, token, "expected binder")),
                    },
                };
                let bound = this.parse_annot(scope)?;
                let default = if let Some(token!(TokenInfo::Equal)) = this.peek()? {
                    let equal_span = this.advance();
                    if matches!(kind, BinderKind::Rest { .. }) {
                        return Err(this.syntax_error(
                            scope,
                            Some(Token {
                                info: TokenInfo::Equal,
                                span: equal_span,
                            }),
                            "a rest binder cannot have a default",
                        ));
                    }
                    Some(Box::new(BinderDefault {
                        equal_span,
                        ty: this.parse_type_full(scope)?,
                    }))
                } else {
                    None
                };
                let delim_span = this.consume_comma()?;
                binders.push(Binder {
                    kind,
                    ident: Ident::new(ident),
                    bound,
                    default,
                    delim_span,
                    node: None,
                });
                if delim_span.is_none() {
                    break this.expect(scope, &[ExpectKind::RightBracket])?;
                }
            };
            Ok(Some(Box::new(Binders {
                binders,
                bracket_span: open | close,
            })))
        })
    }

    /// Parse a compact type, which whitespace ends in shell-like contexts.
    pub(super) fn parse_type_compact(&mut self, scope: &mut Scope) -> Result<TypeExpr> {
        let group = self.parse_type_compact_or_params(scope)?;
        Ok(self.finish_params(group))
    }

    /// Parse a full type, as found within `[]`, `()` and `{}`.
    fn parse_type_full(&mut self, scope: &mut Scope) -> Result<TypeExpr> {
        if let Some(token!(TokenInfo::At)) = self.peek()? {
            return self.parse_type_quantified(scope);
        }
        let leading = match self.peek()? {
            Some(token!(TokenInfo::Op(Op::Bar))) => Some(self.advance()),
            _ => None,
        };
        let first = self.parse_type_compact_or_params(scope)?;
        if leading.is_none()
            && let Some(token!(TokenInfo::Arrow)) = self.peek()?
        {
            let arrow_span = self.advance();
            let (params, implicits, paren_span) = match first {
                Group::Params {
                    params,
                    implicits,
                    paren_span,
                } => (params, implicits, Some(paren_span)),
                Group::Type(ty) => (
                    vec![TypeParam {
                        dash_span: None,
                        kind: TypeParamKind::Pos { quant: None, ty },
                        delim_span: None,
                    }],
                    Implicits::default(),
                    None,
                ),
            };
            let ret = self.parse_type_full(scope)?;
            return Ok(TypeExpr::Func {
                params,
                input: implicits.input,
                output: implicits.output,
                paren_span,
                arrow_span,
                ret: Box::new(ret),
            });
        }
        let first = self.finish_params(first);
        if leading.is_none() && !matches!(self.peek()?, Some(token!(TokenInfo::Op(Op::Bar)))) {
            return Ok(first);
        }
        let mut bars: Vec<Span> = leading.into_iter().collect();
        let mut members = vec![first];
        while let Some(token!(TokenInfo::Op(Op::Bar))) = self.peek()? {
            bars.push(self.advance());
            members.push(self.parse_type_compact(scope)?);
        }
        if let Some(token @ token!(TokenInfo::Arrow)) = self.peek()? {
            return Err(self.syntax_error(
                scope,
                Some(token),
                "a union must be parenthesized to be a parameter type",
            ));
        }
        Ok(TypeExpr::Union {
            members,
            bars,
            dollar_span: None,
        })
    }

    /// Parse a quantified function type, `@[binders]` and then a function signature.
    fn parse_type_quantified(&mut self, scope: &mut Scope) -> Result<TypeExpr> {
        let at_span = self.advance();
        let Some(binders) = self.parse_binders(scope)? else {
            let token = self.next()?;
            return Err(self.syntax_error(scope, token, "expected `[` after `@` in type"));
        };
        let func = self.parse_type_full(scope)?;
        let mut inner = &func;
        while let TypeExpr::Group { ty, .. } = inner {
            inner = ty;
        }
        if !matches!(inner, TypeExpr::Func { .. } | TypeExpr::Error) {
            self.fail = true;
            self.diags
                .push(QuantifiedNonFunction(at_span | binders.bracket_span));
            return Ok(TypeExpr::Error);
        }
        Ok(TypeExpr::Quantified {
            at_span,
            binders,
            func: Box::new(func),
        })
    }

    fn parse_type_compact_or_params(&mut self, scope: &mut Scope) -> Result<Group> {
        let mut group = self.parse_type_primary(scope)?;
        // In shell-like contexts, whitespace before `[` lexes as a separator, which
        // ends the type
        while let Some(token!(TokenInfo::LeftBracket)) = self.peek()? {
            let left = self.advance();
            let base = self.finish_params(group);
            let (args, bracket_span) = self.parse_type_args(scope, left)?;
            group = Group::Type(TypeExpr::App {
                base: Box::new(base),
                args,
                bracket_span: Some(bracket_span),
            });
        }
        Ok(group)
    }

    fn parse_type_primary(&mut self, scope: &mut Scope) -> Result<Group> {
        let ty = match decay_ident!(self.peek()?) {
            Some(token!(TokenInfo::Ident)) => {
                let head = self.advance();
                let mut fields = Vec::new();
                while let Some(token!(TokenInfo::Op(Op::Dot))) = self.peek()? {
                    self.advance();
                    match decay_field!(self.next()?) {
                        Some(token!(TokenInfo::Ident, span)) => fields.push(span),
                        other => {
                            return Err(self.syntax_error(
                                scope,
                                other,
                                "expected name after `.` in type",
                            ));
                        }
                    }
                }
                TypeExpr::Name {
                    head,
                    fields,
                    res: None,
                }
            }
            Some(token!(TokenInfo::LeftParen)) => {
                let left = self.advance();
                let (params, implicits, paren_span) =
                    self.parse_type_params(scope, Params::Func, left)?;
                return Ok(Group::Params {
                    params,
                    implicits,
                    paren_span,
                });
            }
            Some(token!(TokenInfo::LeftBrace)) => {
                let left = self.advance();
                let (params, _, brace_span) =
                    self.parse_type_params(scope, Params::Schema, left)?;
                TypeExpr::Schema {
                    params,
                    brace_span: Some(brace_span),
                    dollar_span: None,
                }
            }
            Some(token!(TokenInfo::LeftBracket)) => {
                let left = self.advance();
                let (params, _, bracket_span) =
                    self.parse_type_params(scope, Params::Array, left)?;
                let elem = match params.as_slice() {
                    [
                        TypeParam {
                            kind: TypeParamKind::Pos { quant: None, ty },
                            delim_span: None,
                            ..
                        },
                    ] => Some(ty.span()),
                    _ => None,
                };
                self.fail = true;
                self.diags.push(BracketType {
                    span: bracket_span,
                    elem,
                });
                TypeExpr::Error
            }
            Some(
                token!(
                    TokenInfo::Sym
                        | TokenInfo::DQuote
                        | TokenInfo::RawQuote
                        | TokenInfo::BQuote
                        | TokenInfo::TQuote
                        | TokenInfo::Sign
                        | TokenInfo::Int(_)
                        | TokenInfo::F64
                        | TokenInfo::Bool(_)
                        | TokenInfo::Keyword(Keyword::Nil)
                ),
            ) => {
                let expr = self.parse_expr_primary(scope, ExprMode::Full)?;
                match expr.fold(self.file) {
                    Some(
                        Const::Sym(_) | Const::Str(_) | Const::Int(_) | Const::Bool(_) | Const::Nil,
                    ) => {}
                    Some(_) => {
                        self.fail = true;
                        self.diags.push(InvalidConstType(expr.span()));
                    }
                    None => {
                        self.fail = true;
                        self.diags.push(NonConstExpr(expr.span()));
                    }
                }
                TypeExpr::Const {
                    expr: Box::new(expr),
                }
            }
            _ => {
                let token = self.next()?;
                return Err(self.syntax_error(scope, token, "expected type"));
            }
        };
        Ok(Group::Type(ty))
    }

    /// Parse type arguments after the opening `[`. They're the items of a schema.
    pub(super) fn parse_type_args(
        &mut self,
        scope: &mut Scope,
        open: Span,
    ) -> Result<(Vec<TypeParam>, Span)> {
        let (args, _, span) = self.parse_type_params(scope, Params::Args, open)?;
        Ok((args, span))
    }

    /// Parse the parameters of a function type or a schema after the opening
    /// delimiter.
    fn parse_type_params(
        &mut self,
        scope: &mut Scope,
        list: Params,
        open: Span,
    ) -> Result<(Vec<TypeParam>, Implicits, Span)> {
        self.with_mode(Mode::FullExpr, |this| {
            let mut params = Vec::new();
            let mut implicits = Implicits::default();
            let close = loop {
                if let Some(token) = this.peek()?
                    && list.is_close(&token.info)
                {
                    break this.advance();
                }
                let (prefix, _) = this.parse_type_quant()?;
                // An implicit is an item of its own rather than an element a
                // quantifier applies to, and a list holds at most one of each.
                if let Some(token) = this.peek()?
                    && matches!(token.info, TokenInfo::Op(Op::Lt) | TokenInfo::Op(Op::Gt))
                {
                    let input = matches!(token.info, TokenInfo::Op(Op::Lt));
                    let sigil_span = this.advance();
                    if let Some(prefix) = &prefix {
                        this.fail = true;
                        this.diags.push(QuantifiedImplicit(prefix.span()));
                    }
                    // A schema describes data, and an ambient channel is not data
                    if list != Params::Func {
                        this.fail = true;
                        this.diags.push(ImplicitInSchema(sigil_span));
                    }
                    let ty = this.parse_type_full(scope)?;
                    let slot = if input {
                        &mut implicits.input
                    } else {
                        &mut implicits.output
                    };
                    if slot.is_some() {
                        this.fail = true;
                        this.diags.push(DuplicateImplicit(sigil_span));
                    } else {
                        *slot = Some(Box::new(Implicit { sigil_span, ty }));
                    }
                    if this.consume_comma()?.is_none() {
                        break this.expect(scope, &[list.close()])?;
                    }
                    continue;
                }
                let (kind, _) = this.parse_type_element(scope, list, prefix, false)?;
                let delim_span = this.consume_comma()?;
                params.push(TypeParam {
                    dash_span: None,
                    kind,
                    delim_span,
                });
                if delim_span.is_none() {
                    break this.expect(scope, &[list.close()])?;
                }
            };
            Ok((params, implicits, open | close))
        })
    }

    /// Parse an item's quantifier, reporting and dropping any that another follows,
    /// and retain the next token for the item parser.
    fn parse_type_quant(&mut self) -> Result<(Option<Prefix>, Option<Token>)> {
        let mut prefix = None;
        loop {
            let token = self.peek()?;
            let next = match token {
                Some(token!(TokenInfo::Question)) => Prefix::Quant(TypeQuant::Opt(self.advance())),
                Some(token!(TokenInfo::Op(Op::Star))) => {
                    Prefix::Quant(TypeQuant::Star(self.advance()))
                }
                Some(token!(TokenInfo::Ellipsis)) => {
                    Prefix::Quant(TypeQuant::Include(self.advance()))
                }
                Some(token!(TokenInfo::Op(Op::StarStar))) => Prefix::StarStar(self.advance()),
                _ => return Ok((prefix, token)),
            };
            if let Some(prev) = prefix {
                let span = prev.span();
                self.fail = true;
                match (prev, &next) {
                    (_, Prefix::Quant(TypeQuant::Include(_))) => {
                        self.diags.push(QuantifiedInclusion(span))
                    }
                    (
                        Prefix::Quant(TypeQuant::Opt(_)),
                        Prefix::Quant(TypeQuant::Star(_)) | Prefix::StarStar(_),
                    ) => self.diags.push(OptionalQuant(span)),
                    _ => self.diags.push(ExtraQuant(span)),
                }
            }
            prefix = Some(next);
        }
    }

    /// Whether the next token ends an item, so a rest may stand alone.
    fn at_item_end(&mut self, list: Params) -> Result<bool> {
        let token = self.peek()?;
        Ok(match token {
            None | Some(token!(TokenInfo::Comma)) => true,
            Some(token!(TokenInfo::ArgSep | TokenInfo::StmtSep))
                if matches!(list, Params::Vertical | Params::Line) =>
            {
                true
            }
            Some(token) => list.is_close(&token.info),
        })
    }

    fn parse_type_element_value(
        &mut self,
        scope: &mut Scope,
        list: Params,
        key: bool,
    ) -> Result<(TypeExpr, LayoutEnd)> {
        match list {
            Params::Vertical if key => self.parse_type_layout_key_value(scope),
            Params::Vertical => self.parse_type_layout_value(scope),
            Params::Line => {
                if key {
                    self.expect(scope, &[ExpectKind::ArgSep])?;
                }
                if let token @ Some(token!(TokenInfo::Dollar)) = self.peek()? {
                    return Err(self.syntax_error(
                        scope,
                        token,
                        "a case without `|` ends at its line; start it with `|` for vertical layout",
                    ));
                }
                let ty = self.parse_type_compact(scope)?;
                match self.peek()? {
                    Some(token!(TokenInfo::ArgSep)) => {
                        self.advance();
                        Ok((ty, LayoutEnd::Space))
                    }
                    _ => Ok((ty, LayoutEnd::Compact)),
                }
            }
            _ => Ok((self.parse_type_full(scope)?, LayoutEnd::Compact)),
        }
    }

    /// Parse the element a quantifier applies to in a delimited or vertical list.
    fn parse_type_element(
        &mut self,
        scope: &mut Scope,
        list: Params,
        prefix: Option<Prefix>,
        dashed: bool,
    ) -> Result<(TypeParamKind, LayoutEnd)> {
        let quant = match prefix {
            Some(Prefix::StarStar(star_star_span)) => {
                if self.at_item_end(list)? {
                    let kind = TypeParamKind::AnyKey {
                        star_star_span,
                        ty: None,
                    };
                    return Ok((kind, LayoutEnd::Compact));
                }
                // `**V` repeats a symbol key, so a key of its own is a mistake for `*`
                let star = Some(Prefix::Quant(TypeQuant::Star(star_star_span)));
                return Ok(match self.parse_type_element(scope, list, star, dashed)? {
                    (TypeParamKind::Pos { ty, .. }, end) => (
                        TypeParamKind::AnyKey {
                            star_star_span,
                            ty: Some(ty),
                        },
                        end,
                    ),
                    (kind, end) => {
                        self.fail = true;
                        self.diags.push(KeyedStarStar(star_star_span));
                        (kind, end)
                    }
                });
            }
            Some(Prefix::Quant(quant)) => {
                // `*` and `...` may stand alone, admitting any item of their kind
                if self.at_item_end(list)? {
                    match quant {
                        TypeQuant::Star(star_span) => {
                            return Ok((TypeParamKind::AnyPos { star_span }, LayoutEnd::Compact));
                        }
                        TypeQuant::Include(ellipsis_span) => {
                            return Ok((TypeParamKind::Open { ellipsis_span }, LayoutEnd::Compact));
                        }
                        TypeQuant::Opt(_) => {}
                    }
                }
                Some(quant)
            }
            None => None,
        };
        // Among type arguments, `:Name` is `Name: Name`
        if list == Params::Args
            && let Some(token!(TokenInfo::DittoKey, name)) = self.peek()?
        {
            self.advance();
            let kind = TypeParamKind::Key {
                quant: self.keyed_quant(quant),
                key: TypeKey::Sym(name),
                colon_span: name.before_left_char(),
                ty: TypeExpr::Name {
                    head: name,
                    fields: Vec::new(),
                    res: None,
                },
            };
            return Ok((kind, LayoutEnd::Compact));
        }
        if let Some(token!(TokenInfo::Key, span)) = self.peek()? {
            self.advance();
            let (ty, end) = self.parse_type_element_value(scope, list, true)?;
            return Ok((
                TypeParamKind::Key {
                    quant: self.keyed_quant(quant),
                    key: TypeKey::Sym(span),
                    colon_span: span.after_right_char(),
                    ty,
                },
                end,
            ));
        }
        let (ty, end) = if dashed && matches!(self.peek()?, Some(token!(TokenInfo::Op(Op::Bar)))) {
            (self.parse_type_layout_union(scope)?, LayoutEnd::Block)
        } else {
            self.parse_type_element_value(scope, list, false)?
        };
        match self.peek()? {
            Some(token @ token!(TokenInfo::Colon)) => {
                if list == Params::Func {
                    return Err(self.syntax_error(
                        scope,
                        Some(token),
                        "a parameter key must be a name",
                    ));
                }
                let colon_span = self.advance();
                let (value, end) = self.parse_type_element_value(scope, list, true)?;
                Ok((
                    // A key type may be mapped over packs, as in `...(K): V`
                    TypeParamKind::Key {
                        quant,
                        key: TypeKey::Type(Box::new(ty)),
                        colon_span,
                        ty: value,
                    },
                    end,
                ))
            }
            _ => Ok((TypeParamKind::Pos { quant, ty }, end)),
        }
    }

    /// The quantifier of an element keyed by a symbol, reporting and dropping an
    /// inclusion, which would repeat one key
    fn keyed_quant(&mut self, quant: Option<TypeQuant>) -> Option<TypeQuant> {
        match quant {
            Some(TypeQuant::Include(span)) => {
                self.fail = true;
                self.diags.push(KeyedInclusion(span));
                None
            }
            quant => quant,
        }
    }

    /// Interpret a parenthesized list that `->` does not follow: a grouped type, or
    /// a tuple or `Pack` type.
    fn finish_params(&mut self, group: Group) -> TypeExpr {
        match group {
            Group::Type(ty) => ty,
            Group::Params {
                mut params,
                implicits,
                paren_span,
            } => {
                // An implicit describes a function, so it leaves no other type
                if implicits.input.is_some() || implicits.output.is_some() {
                    self.fail = true;
                    self.diags.push(ImplicitWithoutArrow(paren_span));
                    return TypeExpr::Error;
                }
                if let [
                    TypeParam {
                        kind: TypeParamKind::Pos { quant: None, .. },
                        delim_span: None,
                        ..
                    },
                ] = params.as_slice()
                    && let Some(TypeParam {
                        kind: TypeParamKind::Pos { ty, .. },
                        ..
                    }) = params.pop()
                {
                    TypeExpr::Group {
                        ty: Box::new(ty),
                        paren_span,
                    }
                } else {
                    TypeExpr::Parens { params, paren_span }
                }
            }
        }
    }
}

/// The body of a family alternative from its items: `{}` alone stands for no items.
fn family_body(mut params: Vec<TypeParam>) -> TypeExpr {
    if let [
        TypeParam {
            dash_span: None,
            kind:
                TypeParamKind::Pos {
                    quant: None,
                    ty:
                        TypeExpr::Schema {
                            params: items,
                            brace_span: Some(_),
                            dollar_span: None,
                        },
                },
            ..
        },
    ] = params.as_slice()
        && items.is_empty()
    {
        let TypeParamKind::Pos { ty, .. } = params.pop().expect("one item").kind else {
            unreachable!()
        };
        return ty;
    }
    TypeExpr::Schema {
        params,
        brace_span: None,
        dollar_span: None,
    }
}
