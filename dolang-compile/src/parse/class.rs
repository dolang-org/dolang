use super::{
    Parser, Result, Scope,
    cmd::StmtContext,
    diag::{ProtocolFieldDefault, RedundantTypeOnly},
    stream::ExpectKind,
};
use crate::{
    ast::{
        Block, Class, ClassBody, ClassMember, ClassSuper, Decorator, Expr, FieldDecl, FieldInit,
        FieldName, Function, Ident, MemberScope, PrimStmt, SpecialMethod, Stmt,
    },
    lex::{Keyword, Op, Token, TokenInfo},
    source::Span,
};

impl Parser<'_> {
    pub(super) fn special_method(
        &mut self,
        scope: &mut Scope<'_>,
        span: Span,
    ) -> Result<SpecialMethod> {
        Ok(match self.file.str(span) {
            "init" => SpecialMethod::Init,
            "call" => SpecialMethod::Call,
            "unpack" => SpecialMethod::Unpack,
            "spread" => SpecialMethod::Spread,
            "iter" => SpecialMethod::Iter,
            "sink" => SpecialMethod::Sink,
            "next" => SpecialMethod::Next,
            "put" => SpecialMethod::Put,
            "str" => SpecialMethod::Str,
            "dbg" => SpecialMethod::Dbg,
            "verbatim" => SpecialMethod::Verbatim,
            "fmt" => SpecialMethod::Fmt,
            "add" => SpecialMethod::Add,
            "radd" => SpecialMethod::Radd,
            "sub" => SpecialMethod::Sub,
            "rsub" => SpecialMethod::Rsub,
            "mul" => SpecialMethod::Mul,
            "rmul" => SpecialMethod::Rmul,
            "div" => SpecialMethod::Div,
            "rdiv" => SpecialMethod::Rdiv,
            "ediv" => SpecialMethod::Ediv,
            "rediv" => SpecialMethod::Rediv,
            "mod" => SpecialMethod::Mod,
            "rmod" => SpecialMethod::Rmod,
            "band" => SpecialMethod::Band,
            "rband" => SpecialMethod::Rband,
            "bor" => SpecialMethod::Bor,
            "rbor" => SpecialMethod::Rbor,
            "bxor" => SpecialMethod::Bxor,
            "rbxor" => SpecialMethod::Rbxor,
            "shl" => SpecialMethod::Shl,
            "rshl" => SpecialMethod::Rshl,
            "shr" => SpecialMethod::Shr,
            "rshr" => SpecialMethod::Rshr,
            "neg" => SpecialMethod::Neg,
            "bnot" => SpecialMethod::Bnot,
            "eq" => SpecialMethod::Eq,
            "req" => SpecialMethod::Req,
            "ne" => SpecialMethod::Ne,
            "rne" => SpecialMethod::Rne,
            "lt" => SpecialMethod::Lt,
            "bool" => SpecialMethod::Bool,
            "index" => SpecialMethod::Index,
            "assign" => SpecialMethod::Assign,
            "get" => SpecialMethod::Get,
            "set" => SpecialMethod::Set,
            "hash" => SpecialMethod::Hash,
            _ => {
                return Err(self.syntax_error(
                    scope,
                    Some(Token {
                        info: TokenInfo::Ident,
                        span,
                    }),
                    "invalid special method",
                ));
            }
        })
    }

    fn parse_field(
        &mut self,
        scope: &mut Scope,
        pub_span: Option<Span>,
        decorators: Vec<Decorator>,
        protocol: bool,
    ) -> Result<FieldDecl> {
        use self::Ident;
        use TokenInfo::*;

        let field_span = self.expect(scope, &[ExpectKind::Keyword(self::Keyword::Field)])?;
        self.expect(scope, &[ExpectKind::ArgSep])?;

        let mut fields = Vec::new();
        let mut ty = None;

        loop {
            match decay_ident!(self.next()?) {
                Some(token!(Ident, span)) => fields.push(span),
                other => return Err(self.syntax_error(scope, other, "expected field name")),
            }

            if let Some(token!(ArgSep)) = self.peek()? {
                self.advance();
            }
            // One annotation after the names covers all of them
            if let Some(token!(At)) = self.peek()? {
                ty = self.parse_annot(scope)?;
                if let Some(token!(ArgSep)) = self.peek()? {
                    self.advance();
                }
                match self.peek()? {
                    Some(token!(Equal)) | None | Some(token!(StmtSep | Dedent)) => break,
                    other => {
                        return Err(self.syntax_error(
                            scope,
                            other,
                            "expected `=` or end of field declaration after type",
                        ));
                    }
                }
            }

            match self.peek()? {
                Some(token!(Equal)) | None | Some(token!(StmtSep | Dedent)) => break,
                _ => continue,
            }
        }

        let rhs = if let Some(token!(Equal)) = self.peek()? {
            let equal_span = self.expect(scope, &[ExpectKind::Equal])?;
            if protocol {
                self.fail = true;
                self.diags.push(ProtocolFieldDefault(equal_span));
            }
            self.expect(scope, &[ExpectKind::ArgSep])?;
            let rhs = match self.peek()? {
                Some(token!(Ellipsis, span)) => {
                    self.advance();
                    if let Some(token!(ArgSep)) = self.peek()? {
                        self.advance();
                    }
                    match self.peek()? {
                        None | Some(token!(StmtSep | Dedent)) => {}
                        other => {
                            return Err(self.syntax_error(
                                scope,
                                other,
                                "`...` must be the whole value of a `field`",
                            ));
                        }
                    }
                    Expr::Stub(span)
                }
                _ => self.parse_cmd_or_expr(scope, StmtContext::Block)?,
            };
            let init = if let Some(fold) = rhs.fold(self.file) {
                FieldInit::Const(rhs, fold)
            } else {
                FieldInit::Thunk(Function {
                    params: vec![],
                    input: None,
                    output: None,
                    ret: None,
                    bars: None,
                    stub_span: None,
                    body: Block {
                        check: None,
                        stmts: vec![Stmt::Prim(PrimStmt::Expr(rhs))],
                        vars: vec![],
                        repl: None,
                    },
                })
            };
            Some((equal_span, init))
        } else {
            None
        };

        if let Some((equal_span, init)) = rhs {
            return Ok(FieldDecl {
                decorators,
                fields: fields
                    .into_iter()
                    .map(|span| FieldName {
                        ident: Ident::new(span),
                        node: None,
                        private_sym: None,
                    })
                    .collect(),
                ty,
                init,
                field_span,
                equal_span: Some(equal_span),
                pub_span,
                scope: MemberScope::Instance,
            });
        }

        Ok(FieldDecl {
            decorators,
            fields: fields
                .into_iter()
                .map(|span| FieldName {
                    ident: Ident::new(span),
                    node: None,
                    private_sym: None,
                })
                .collect(),
            ty,
            init: FieldInit::None,
            field_span,
            equal_span: None,
            pub_span,
            scope: MemberScope::Instance,
        })
    }

    fn parse_class_member(&mut self, scope: &mut Scope, protocol: bool) -> Result<ClassMember> {
        use self::Keyword::*;
        use TokenInfo::*;

        let decorators = self.parse_decorators(scope)?;

        let pub_span = if let Some(token!(Keyword(Pub))) = self.peek()? {
            let span = self.advance();
            self.expect(scope, &[ExpectKind::ArgSep])?;
            Some(span)
        } else {
            None
        };

        let at_span = self.parse_decl_marker(scope, true)?;

        match self.peek()? {
            Some(token!(Keyword(Class), span)) => {
                // Consume the whole rejected declaration for member-level recovery.
                self.parse_class(scope, pub_span, decorators, at_span)?;
                Err(self.syntax_error(
                    scope,
                    Some(Token {
                        info: Keyword(Class),
                        span,
                    }),
                    crate::diag::CLASS_TOP_LEVEL,
                ))
            }
            Some(token!(Keyword(Field))) => Ok(ClassMember::Field(
                self.parse_field(scope, pub_span, decorators, protocol)?,
            )),
            Some(token!(Keyword(Def))) => Ok(ClassMember::Method(
                self.parse_method(scope, pub_span, decorators, protocol, at_span)?,
            )),
            Some(token!(Dedent)) | None => {
                Err(self.syntax_error(scope, None, "expected statement"))
            }
            other => Err(self.syntax_error(
                scope,
                other,
                "class body only supports `field` and `def` declarations",
            )),
        }
    }

    fn parse_class_block(&mut self, scope: &mut Scope, protocol: bool) -> Result<ClassBody> {
        use TokenInfo::*;

        let mut members = Vec::new();

        loop {
            let done = (|| -> Result<bool> {
                match self.peek()? {
                    None | Some(token!(Dedent)) => return Ok(true),
                    Some(token!(StmtSep)) => {
                        self.advance();
                    }
                    _ => members.push(self.parse_class_member(scope, protocol)?),
                }
                if let Some(token!(ArgSep)) = self.peek()? {
                    self.advance();
                }
                Ok(false)
            })();
            match done {
                Ok(true) => break,
                Ok(false) => continue,
                Err(_) => {
                    self.lex.set_error();
                    while !matches!(self.peek()?, None | Some(token!(StmtSep | Dedent))) {
                        self.advance();
                    }
                }
            }
        }

        Ok(ClassBody { members })
    }

    pub(super) fn parse_class(
        &mut self,
        scope: &mut Scope,
        pub_span: Option<Span>,
        decorators: Vec<Decorator>,
        at_span: Option<Span>,
    ) -> Result<Class> {
        let class_span = self.expect(scope, &[ExpectKind::Keyword(Keyword::Class)])?;
        self.expect(scope, &[ExpectKind::ArgSep])?;
        let protocol = at_span.is_some();

        // Class name can be either `Name` (Ident) or `Name:` (Key) if there's a superclass
        // The span of a Key token excludes the `:`, so we can use it directly for the identifier
        let (ident, binders, colon_span) = match self.next()? {
            Some(token!(TokenInfo::Ident, span)) => {
                // Binders end the name, so a `:` after them is a token of its own
                let binders = self.parse_binders(scope)?;
                let colon_span = match self.peek()? {
                    Some(token!(TokenInfo::Colon)) if binders.is_some() => Some(self.advance()),
                    _ => None,
                };
                (Ident::new(span), binders, colon_span)
            }
            Some(token!(TokenInfo::Key, span)) => {
                (Ident::new(span), None, Some(span.after_right_char()))
            }
            other => {
                return Err(self.syntax_error(scope, other, "expected class name after `class`"));
            }
        };

        // Superclasses are space-separated dotted names
        let mut super_refs = vec![];
        if colon_span.is_some() {
            loop {
                match self.peek()? {
                    None
                    | Some(token!(TokenInfo::StmtSep | TokenInfo::Indent | TokenInfo::Dedent)) => {
                        break;
                    }
                    Some(token!(TokenInfo::ArgSep)) => {
                        self.advance();
                    }
                    _ => super_refs.push(self.parse_class_super(scope, protocol, false)?),
                }
            }
        }

        let do_span = if colon_span.is_some() && super_refs.is_empty() {
            while let Some(token!(TokenInfo::StmtSep)) = self.peek()? {
                self.advance();
            }
            self.expect(scope, &[ExpectKind::Indent])?;
            self.parse_class_supers_vertical(scope, protocol, &mut super_refs)?;
            while let Some(token!(TokenInfo::StmtSep)) = self.peek()? {
                self.advance();
            }
            let span = self.expect(scope, &[ExpectKind::Keyword(Keyword::Do)])?;
            if let Some(token!(TokenInfo::ArgSep)) = self.peek()? {
                self.advance();
            }
            Some(span)
        } else {
            None
        };

        let body = match self.peek()? {
            // A class without a body may end the block it is in
            Some(token!(TokenInfo::Dedent)) => ClassBody { members: vec![] },
            _ => match self.next()? {
                Some(token!(TokenInfo::Indent)) => {
                    let block = self.parse_class_block(scope, protocol)?;
                    self.expect(scope, &[ExpectKind::Dedent])?;
                    block
                }
                None | Some(token!(TokenInfo::StmtSep)) => ClassBody { members: vec![] },
                other => {
                    return Err(self.syntax_error(
                        scope,
                        other,
                        "expected indent or newline after class declaration",
                    ));
                }
            },
        };

        Ok(Class {
            class_span,
            decorators,
            at_span,
            ident,
            binders,
            colon_span,
            super_refs,
            do_span,
            body,
            pub_span,
            node: None,
        })
    }

    /// Parse the supertype list through its closing dedent.
    fn parse_class_supers_vertical(
        &mut self,
        scope: &mut Scope,
        protocol: bool,
        supers: &mut Vec<ClassSuper>,
    ) -> Result<()> {
        let mut line_start = true;
        let mut dashed = false;
        loop {
            match self.peek()? {
                Some(token!(TokenInfo::ArgSep)) => {
                    self.advance();
                }
                Some(token!(TokenInfo::StmtSep)) => {
                    self.advance();
                    line_start = true;
                    dashed = false;
                }
                token @ Some(token!(TokenInfo::Dedent)) => {
                    if supers.is_empty() {
                        return Err(self.syntax_error(
                            scope,
                            token,
                            "expected at least one supertype",
                        ));
                    }
                    self.advance();
                    return Ok(());
                }
                token @ Some(token!(TokenInfo::Indent)) => {
                    return Err(self.syntax_error(
                        scope,
                        token,
                        "unexpected indent in supertype list",
                    ));
                }
                token @ None => {
                    return Err(self.syntax_error(
                        scope,
                        token,
                        "expected `do` after supertype list",
                    ));
                }
                token @ Some(token!(TokenInfo::Op(Op::Minus))) => {
                    if !line_start {
                        return Err(self.syntax_error(
                            scope,
                            token,
                            "dash supertype items must start a line",
                        ));
                    }
                    let minus_span = self.advance();
                    self.expect(scope, &[ExpectKind::ArgSep])?;
                    let mut super_ref = self.parse_class_super(scope, protocol, true)?;
                    super_ref.minus_span = Some(minus_span);
                    supers.push(super_ref);
                    line_start = false;
                    dashed = true;
                }
                token if dashed => {
                    return Err(self.syntax_error(
                        scope,
                        token,
                        "dash supertype items must be alone on a line",
                    ));
                }
                token @ Some(token!(TokenInfo::Key | TokenInfo::Colon)) => {
                    return Err(self.syntax_error(
                        scope,
                        token,
                        "supertype lists have no keyed items",
                    ));
                }
                _ => {
                    supers.push(self.parse_class_super(scope, protocol, true)?);
                    line_start = false;
                }
            }
        }
    }

    fn parse_class_super(
        &mut self,
        scope: &mut Scope,
        protocol: bool,
        vertical: bool,
    ) -> Result<ClassSuper> {
        let at_span = match self.peek()? {
            Some(token!(TokenInfo::At)) => {
                let span = self.advance();
                if protocol {
                    self.fail = true;
                    self.diags.push(RedundantTypeOnly(span));
                }
                Some(span)
            }
            _ => None,
        };
        if vertical && matches!(self.peek()?, Some(token!(TokenInfo::Key))) {
            let token = self.next()?;
            return Err(self.syntax_error(scope, token, "supertype lists have no keyed items"));
        }
        let ident = match decay_ident!(self.next()?) {
            Some(token!(TokenInfo::Ident, span)) => Ident::new(span),
            other => return Err(self.syntax_error(scope, other, "expected superclass name")),
        };
        let mut fields = Vec::new();
        while let Some(token!(TokenInfo::Op(Op::Dot))) = self.peek()? {
            self.advance();
            let field = match decay_field!(self.next()?) {
                Some(token!(TokenInfo::Ident, span)) => span,
                other => {
                    return Err(self.syntax_error(
                        scope,
                        other,
                        "expected field name after `.` in superclass reference",
                    ));
                }
            };
            fields.push(field);
        }
        let (args, bracket_span) = match self.peek()? {
            Some(token!(TokenInfo::LeftBracket)) => {
                let open = self.advance();
                let (args, bracket_span) = self.parse_type_args(scope, open)?;
                (args, Some(bracket_span))
            }
            _ => (vec![], None),
        };
        Ok(ClassSuper {
            minus_span: None,
            at_span,
            type_only: protocol || at_span.is_some(),
            ident,
            fields,
            args,
            bracket_span,
            res: None,
        })
    }
}
