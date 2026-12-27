//! A textual dump of a graph, for tests and debugging. Variables are shown by
//! their source names, with synthetic ones numbered.

use std::fmt::{self, Write};

use super::{
    Against, BlockId, Collection, Expr, ExprKind, FmtSpec, FuncId, FuncKind, Ir, Item, Member,
    Origin, Pattern, PatternItem, PatternKey, Relation, Step, Tag, Target, Terminal, VarFlags,
    VarId,
};
use crate::typeck::types::{Database, Literal, SymbolId, UnitId};

impl Ir {
    /// Dump the graph
    #[expect(dead_code, reason = "called while debugging")]
    pub(crate) fn dump(&self, db: &Database) -> String {
        let dump = Dump::new(self, db);
        let mut out = String::new();
        dump.write(&mut out).expect("writing to a string succeeds");
        out
    }

    /// A variable's name in a dump
    pub(crate) fn var_name(&self, var: VarId, db: &Database) -> String {
        match self.var(var).origin {
            Origin::Source(_, name) => db.symbol(name).to_owned(),
            Origin::Result => format!("result{}", self.var(var).owner.index()),
            Origin::Field(key) => {
                let hash = if key.private { "#" } else { "" };
                format!("{hash}{}", db.symbol(key.name))
            }
            Origin::Super(class) => match db.declaration(class).source.name {
                Some(name) => format!("super {}", db.symbol(name)),
                None => format!("super decl{}", class.index()),
            },
            Origin::Synthetic | Origin::Expect { .. } | Origin::Signature => {
                format!("t{}", var.index())
            }
        }
    }
}

pub(super) struct Dump<'a> {
    ir: &'a Ir,
    db: &'a Database,
}

impl<'a> Dump<'a> {
    pub(super) fn new(ir: &'a Ir, db: &'a Database) -> Self {
        Self { ir, db }
    }
}

impl Dump<'_> {
    fn write(&self, out: &mut String) -> fmt::Result {
        for (id, _) in self.ir.funcs() {
            self.func(out, id)?;
            writeln!(out)?;
        }
        for (id, _) in self.ir.blocks() {
            self.block(out, id)?;
        }
        Ok(())
    }

    /// A function's header, without a line ending
    pub(super) fn func(&self, out: &mut String, id: FuncId) -> fmt::Result {
        let func = self.ir.func(id);
        write!(out, "f{}", id.index())?;
        match func.kind {
            FuncKind::Module(_) => write!(out, " module")?,
            FuncKind::Decl(decl) => write!(out, " decl{}", decl.index())?,
            FuncKind::DefaultInit(class) => write!(out, " default init decl{}", class.index())?,
            FuncKind::ClassDefaults(class) => write!(out, " class defaults decl{}", class.index())?,
        }
        if let Some(parent) = func.parent {
            write!(out, " in f{}", parent.index())?;
        }
        write!(
            out,
            ": entry b{}, exit b{}",
            func.entry.index(),
            func.exit.index()
        )?;
        write!(out, ", params ")?;
        self.pattern(out, &func.params)?;
        if let Some(signature) = &func.signature {
            write!(out, ", signature (")?;
            for (index, &param) in signature.params.iter().enumerate() {
                if index != 0 {
                    write!(out, ", ")?;
                }
                self.slot(out, param)?;
            }
            if !signature.params.is_empty() {
                write!(out, ", ")?;
            }
            write!(out, "<")?;
            self.slot(out, signature.input)?;
            write!(out, ", >")?;
            self.slot(out, signature.output)?;
            write!(out, ") -> ")?;
            self.slot(out, signature.result)?;
        }
        if !func.captures.is_empty() {
            write!(out, ", captures")?;
            for &var in &func.captures {
                write!(out, " ")?;
                self.var(out, var)?;
                if self.ir.var(var).flags.contains(VarFlags::VOLATILE) {
                    write!(out, "!")?;
                } else if self.ir.var(var).flags.contains(VarFlags::UNCACHED) {
                    write!(out, "~")?;
                }
            }
        }
        if !func.escapes.is_empty() {
            write!(out, ", escapes")?;
            for &var in &func.escapes {
                write!(out, " ")?;
                self.var(out, var)?;
            }
        }
        let bottom: Vec<_> = func
            .vars
            .iter()
            .filter(|&&var| self.ir.var(var).flags.contains(VarFlags::BOTTOM))
            .collect();
        if !bottom.is_empty() {
            write!(out, ", bottom")?;
            for &var in bottom {
                write!(out, " ")?;
                self.var(out, var)?;
            }
        }
        Ok(())
    }

    /// A block's header line, then a line for each step and its terminal
    pub(super) fn block(&self, out: &mut String, id: BlockId) -> fmt::Result {
        let block = self.ir.block(id);
        write!(out, "b{} f{}", id.index(), block.func.index())?;
        if let Some(handler) = block.handler {
            write!(out, " handler b{}", handler.index())?;
        }
        if block.depth != 0 {
            write!(out, " depth {}", block.depth)?;
        }
        writeln!(out, ":")?;
        for step in &block.steps {
            write!(out, "  ")?;
            self.step(out, step)?;
            writeln!(out)?;
        }
        write!(out, "  ")?;
        self.terminal(out, &block.terminal)?;
        writeln!(out)
    }

    fn var(&self, out: &mut String, var: VarId) -> fmt::Result {
        write!(out, "{}", self.ir.var_name(var, self.db))
    }

    /// A signature's variable, or `_` for an annotated item
    fn slot(&self, out: &mut String, var: Option<VarId>) -> fmt::Result {
        match var {
            Some(var) => self.var(out, var),
            None => write!(out, "_"),
        }
    }

    fn step(&self, out: &mut String, step: &Step) -> fmt::Result {
        match step {
            Step::Let { pattern, value, .. } => {
                write!(out, "let ")?;
                self.pattern(out, pattern)?;
                write!(out, " = ")?;
                self.expr(out, value)
            }
            Step::Assign(target) => {
                match target {
                    Target::Var { var, .. } => self.var(out, *var)?,
                    Target::Field { object, member, .. } => {
                        self.expr(out, object)?;
                        self.member(out, member)?;
                    }
                    Target::Index { object, args, .. } => {
                        self.expr(out, object)?;
                        write!(out, "[")?;
                        self.expr(out, args[0].pos())?;
                        write!(out, "]")?;
                    }
                    Target::Import { module, item, .. } => self.import(out, module, Some(*item))?,
                }
                write!(out, " = ")?;
                self.expr(out, target.value())
            }
            Step::Default { var, value } => {
                write!(out, "default ")?;
                self.var(out, *var)?;
                write!(out, " = ")?;
                self.expr(out, value)
            }
            Step::Eval(value) => {
                write!(out, "eval ")?;
                self.expr(out, value)
            }
            Step::Push(value) => {
                write!(out, "push ")?;
                self.expr(out, value)
            }
            Step::Dup => write!(out, "dup"),
            Step::Pop => write!(out, "pop"),
            Step::Capture(funcs) => {
                write!(out, "capture")?;
                for &func in funcs {
                    write!(out, " f{}(", func.index())?;
                    for (index, &var) in self.ir.func(func).escapes.iter().enumerate() {
                        if index > 0 {
                            write!(out, " ")?;
                        }
                        self.var(out, var)?;
                    }
                    write!(out, ")")?;
                }
                Ok(())
            }
            Step::Cache(vars) => {
                write!(out, "cache")?;
                for &var in vars {
                    write!(out, " ")?;
                    self.var(out, var)?;
                }
                Ok(())
            }
            Step::Escape {
                kind,
                except,
                supers,
                ..
            } => {
                write!(out, "escape {kind:?}")?;
                if !supers {
                    write!(out, " partial")?;
                }
                if let Some(var) = except {
                    write!(out, " except ")?;
                    self.var(out, *var)?;
                }
                Ok(())
            }
            Step::Assume(assume) => {
                write!(out, "assume ")?;
                self.var(out, assume.var)?;
                let relation = match (assume.relation, assume.negated) {
                    (Relation::Upper, false) => "<:",
                    (Relation::Upper, true) => "!<:",
                    (Relation::Exact, false) => "==",
                    (Relation::Exact, true) => "!=",
                };
                write!(out, " {relation} ")?;
                match &assume.against {
                    Against::Class(class) => {
                        write!(out, "class ")?;
                        self.expr(out, class)
                    }
                    Against::Value(value) => self.expr(out, value),
                    Against::Decl(decl) => write!(out, "class{}", decl.index()),
                    Against::Shape(items) => {
                        write!(out, "shape ")?;
                        self.pattern_items(out, items)
                    }
                }
            }
        }
    }

    fn terminal(&self, out: &mut String, terminal: &Terminal) -> fmt::Result {
        match terminal {
            Terminal::Branch { target, .. } => write!(out, "goto b{}", target.index()),
            Terminal::If { cond, then, else_ } => {
                write!(out, "if ")?;
                self.expr(out, cond)?;
                write!(out, " then b{} else b{}", then.index(), else_.index())
            }
            Terminal::Unpack {
                pattern,
                value,
                then,
                else_,
                ..
            } => {
                write!(out, "unpack ")?;
                self.pattern(out, pattern)?;
                write!(out, " = ")?;
                self.expr(out, value)?;
                write!(out, " then b{} else b{}", then.index(), else_.index())
            }
            Terminal::Catch { clauses, otherwise } => {
                write!(out, "catch")?;
                for (class, block) in clauses {
                    write!(out, " ")?;
                    self.expr(out, class)?;
                    write!(out, " -> b{},", block.index())?;
                }
                write!(out, " else b{}", otherwise.index())
            }
            Terminal::Next {
                iter,
                pattern,
                body,
                exit,
                ..
            } => {
                write!(out, "next ")?;
                self.pattern(out, pattern)?;
                write!(out, " in ")?;
                match iter {
                    Some(iter) => self.var(out, *iter)?,
                    None => write!(out, "<input>")?,
                }
                write!(out, " then b{} else b{}", body.index(), exit.index())
            }
            Terminal::Return => write!(out, "return"),
            Terminal::Throw(value) => {
                write!(out, "throw ")?;
                self.expr(out, value)
            }
            Terminal::Leave { entry, tag } => {
                write!(out, "leave to b{} then ", entry.index())?;
                match tag {
                    Tag::Goto(block) => write!(out, "b{}", block.index()),
                    Tag::Rethrow => write!(out, "rethrow"),
                }
            }
            Terminal::EndFinally => write!(out, "end finally"),
            Terminal::Guard { next, targets } => {
                write!(out, "guard b{}", next.index())?;
                for target in targets {
                    write!(out, " | b{}", target.index())?;
                }
                Ok(())
            }
            Terminal::Escape(_) => write!(out, "escape"),
            Terminal::ReturnFrom { func, value } => {
                write!(out, "return from f{} ", func.index())?;
                self.expr(out, value)
            }
            Terminal::ElseFallthrough { kind, .. } => write!(out, "elsefall {}", kind.keyword()),
            Terminal::Unreachable => write!(out, "unreachable"),
        }
    }

    fn pattern(&self, out: &mut String, pattern: &Pattern) -> fmt::Result {
        let (items, group) = match pattern {
            Pattern::Bind(var) => return self.var(out, *var),
            Pattern::Unpack { items, group } => (items, group),
        };
        self.pattern_items(out, items)?;
        write!(out, " g{}", group.index())
    }

    fn pattern_items(&self, out: &mut String, items: &[PatternItem]) -> fmt::Result {
        write!(out, "(")?;
        for (index, item) in items.iter().enumerate() {
            if index != 0 {
                write!(out, ", ")?;
            }
            match &item.key {
                PatternKey::Pos => {}
                PatternKey::Key(name) => write!(out, "{}: ", self.db.symbol(*name))?,
                PatternKey::ConstKey(key) => {
                    write!(out, "(")?;
                    self.expr(out, key)?;
                    write!(out, "): ")?;
                }
                PatternKey::Rest(kind) => write!(out, "{kind:?}...")?,
            }
            match item.var {
                Some(var) => self.var(out, var)?,
                None => write!(out, "_")?,
            }
        }
        write!(out, ")")
    }

    fn import(&self, out: &mut String, module: &UnitId, item: Option<SymbolId>) -> fmt::Result {
        write!(out, "<unit{}>", module.index())?;
        if let Some(item) = item {
            write!(out, "::{}", self.db.symbol(item))?;
        }
        Ok(())
    }

    fn member(&self, out: &mut String, member: &Member) -> fmt::Result {
        let name = self.db.symbol(member.key.name);
        match (member.key.special, member.key.private) {
            (true, _) => write!(out, ".({name})"),
            (false, true) => write!(out, ".#{name}"),
            (false, false) => write!(out, ".{name}"),
        }
    }

    fn exprs(&self, out: &mut String, exprs: &[Expr]) -> fmt::Result {
        for (index, expr) in exprs.iter().enumerate() {
            if index != 0 {
                write!(out, ", ")?;
            }
            self.expr(out, expr)?;
        }
        Ok(())
    }

    fn items(&self, out: &mut String, items: &[Item]) -> fmt::Result {
        for (index, item) in items.iter().enumerate() {
            if index != 0 {
                write!(out, ", ")?;
            }
            match item {
                Item::Pos(value) => self.expr(out, value)?,
                Item::Key(name, value) => {
                    write!(out, "{}: ", self.db.symbol(*name))?;
                    self.expr(out, value)?;
                }
                Item::Pair(key, value) => {
                    self.expr(out, key)?;
                    write!(out, " => ")?;
                    self.expr(out, value)?;
                }
                Item::Spread(value) => {
                    write!(out, "...")?;
                    self.expr(out, value)?;
                }
                Item::For { items, .. } => {
                    write!(out, "for {{")?;
                    self.items(out, items)?;
                    write!(out, "}}")?;
                }
                Item::If { arms, else_ } => {
                    for (index, (items, _)) in arms.iter().enumerate() {
                        let keyword = if index == 0 { "if" } else { " else if" };
                        write!(out, "{keyword} {{")?;
                        self.items(out, items)?;
                        write!(out, "}}")?;
                    }
                    write!(out, " else {{")?;
                    self.items(out, else_)?;
                    write!(out, "}}")?;
                }
            }
        }
        Ok(())
    }

    fn literal(&self, out: &mut String, literal: &Literal) -> fmt::Result {
        match literal {
            Literal::Nil => write!(out, "nil"),
            Literal::Bool(value) => write!(out, "{value}"),
            Literal::Int(value) => write!(out, "{value}"),
            Literal::Str(value) => write!(out, "{value:?}"),
            Literal::Sym(name) => write!(out, ":{}:", self.db.symbol(*name)),
        }
    }

    fn expr(&self, out: &mut String, expr: &Expr) -> fmt::Result {
        match &expr.kind {
            ExprKind::Literal(literal) => self.literal(out, literal),
            ExprKind::Float => write!(out, "<float>"),
            ExprKind::Bin => write!(out, "<bin>"),
            ExprKind::Concat(parts) => {
                write!(out, "concat(")?;
                self.exprs(out, parts)?;
                write!(out, ")")
            }
            ExprKind::BinConcat { parts, .. } => {
                write!(out, "bin_concat(")?;
                self.exprs(out, parts)?;
                write!(out, ")")
            }
            ExprKind::Fmt(parts) => {
                write!(out, "fmt(")?;
                self.exprs(out, parts)?;
                write!(out, ")")
            }
            ExprKind::FmtValue { value, spec, .. } => {
                write!(out, "fmt_value(")?;
                self.expr(out, value)?;
                self.spec(out, spec, true)?;
                write!(out, ")")
            }
            ExprKind::FmtParam { name, spec, .. } => {
                write!(out, "fmt_param(")?;
                self.literal(out, name)?;
                self.spec(out, spec, true)?;
                write!(out, ")")
            }
            ExprKind::Var(var) | ExprKind::Copy(var) => self.var(out, *var),
            ExprKind::Class(decl) => write!(out, "class{}", decl.index()),
            ExprKind::Settled(decl) => write!(out, "settled{}", decl.index()),
            ExprKind::Import { module, item } => self.import(out, module, *item),
            ExprKind::Lambda(func) => write!(out, "f{}", func.index()),
            ExprKind::Call { callee, args, .. } => {
                self.expr(out, callee)?;
                write!(out, "(")?;
                self.items(out, args)?;
                write!(out, ")")
            }
            ExprKind::Invoke {
                receiver,
                member,
                args,
                ..
            } => {
                self.expr(out, receiver)?;
                self.member(out, member)?;
                write!(out, "(")?;
                self.items(out, args)?;
                write!(out, ")")
            }
            ExprKind::Get { object, member, .. } => {
                self.expr(out, object)?;
                self.member(out, member)
            }
            ExprKind::Index { object, index, .. } => {
                self.expr(out, object)?;
                write!(out, "[")?;
                self.expr(out, index.pos())?;
                write!(out, "]")
            }
            ExprKind::Unary { op, operand, .. } => {
                write!(out, "({op}")?;
                self.expr(out, operand.pos())?;
                write!(out, ")")
            }
            ExprKind::Binary { op, operands, .. } => {
                write!(out, "(")?;
                self.expr(out, operands[0].pos())?;
                write!(out, " {op} ")?;
                self.expr(out, operands[1].pos())?;
                write!(out, ")")
            }
            ExprKind::Range { bounds, .. } => {
                write!(out, "(")?;
                if let Some(start) = &bounds[0] {
                    self.expr(out, start)?;
                }
                write!(out, "..")?;
                if let Some(end) = &bounds[1] {
                    self.expr(out, end)?;
                }
                write!(out, ")")
            }
            ExprKind::Collection { kind, items, .. } => {
                let kind = match kind {
                    Collection::Array => "array",
                    Collection::Dict => "dict",
                    Collection::Record => "record",
                    Collection::Tuple => "tuple",
                    Collection::Pack => "pack",
                };
                write!(out, "{kind}[")?;
                self.items(out, items)?;
                write!(out, "]")
            }
            ExprKind::Operand => write!(out, "<pop>"),
            ExprKind::Never => write!(out, "never"),
            ExprKind::Namespace => write!(out, "<namespace>"),
            ExprKind::TypeTest { value, class } => {
                write!(out, "type_test(")?;
                self.expr(out, value)?;
                write!(out, ", {class:?})")
            }
            ExprKind::Cast {
                value, ty, checked, ..
            } => {
                write!(out, "{}(", if *checked { "cast" } else { "assert" })?;
                self.expr(out, value)?;
                write!(out, ", {ty:?})")
            }
            ExprKind::Error => write!(out, "<error>"),
        }
    }

    /// The evaluated parts of a specification, as keyword arguments following others
    /// if `after`
    fn spec(&self, out: &mut String, spec: &FmtSpec, mut after: bool) -> fmt::Result {
        for (name, count) in [("width", &spec.width), ("precision", &spec.precision)] {
            if let Some(count) = count {
                if after {
                    write!(out, ", ")?;
                }
                write!(out, "{name}: ")?;
                self.expr(out, count)?;
                after = true;
            }
        }
        Ok(())
    }
}
