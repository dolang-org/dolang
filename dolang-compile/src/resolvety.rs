//! Resolve the names within types, and warn about types that cannot mean what they say.
//!
//! This runs only when documenting or type checking, after elaboration. It must not change anything
//! lowering reads, so it records resolutions on type names alone and marks bindings
//! only as named by a type. A resolution counts frames outward, each a binder group or
//! a lexical scope, and the document index pushes the same frames, so its depth means
//! the same to both.

use std::{
    cell::{Cell, RefCell},
    fmt::{self, Write},
    iter,
};

use dolang_util::intern::BinTable;
use rustc_hash::FxHashSet;

use crate::{
    ast::{
        AliasBody, Annot, Arg, ArrayElem, Binders, Block, Class, ClassMember, Decorator, DictElem,
        Expr, ExprBody, FamilyCase, FieldInit, For, Function, Ident, If, ImportElement, LValue,
        Match, NameMut, NameRef, Origin, PatBind, PatIdent, PatItem, Pattern, PrimStmt, Res, Root,
        Stmt, TypeDecl, TypeEntry, TypeExpr, TypeParam, TypeRes, Var, VarFlags, implicit_tys_mut,
        visit::Node,
    },
    diag::{AnnotationKind, Severity},
    source::{Annotate, Diagnose, Diags, File, Span},
    sym,
};

#[derive(Clone, Copy)]
enum DiagKind {
    UnboundType,
    DottedNonImport,
    UnusedBinder,
    UnusedTypeImport,
    OverloadWithoutImpl,
    RepeatedMethod,
    TypeShadowsValue,
    AliasShadowsEarly,
    ValueShadowsType,
}

struct SimpleDiag {
    kind: DiagKind,
    span: Span,
}

impl SimpleDiag {
    fn new(kind: DiagKind, span: Span) -> Self {
        Self { kind, span }
    }
}

impl Diagnose for SimpleDiag {
    fn severity(&self) -> Severity {
        match self.kind {
            DiagKind::UnboundType | DiagKind::OverloadWithoutImpl | DiagKind::RepeatedMethod => {
                Severity::Error
            }
            DiagKind::DottedNonImport
            | DiagKind::UnusedBinder
            | DiagKind::UnusedTypeImport
            | DiagKind::TypeShadowsValue
            | DiagKind::AliasShadowsEarly
            | DiagKind::ValueShadowsType => Severity::Warning,
        }
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        let msg = match self.kind {
            DiagKind::UnboundType => "unbound type name",
            DiagKind::DottedNonImport => "a dotted type name must begin with an import",
            DiagKind::UnusedBinder => "unused binder",
            DiagKind::UnusedTypeImport => "unused type import",
            DiagKind::OverloadWithoutImpl => "checker-only def has no implementation",
            DiagKind::RepeatedMethod => "method is already declared; declare overloads with `@def`",
            DiagKind::TypeShadowsValue => "type name shadows a value of the same name",
            DiagKind::AliasShadowsEarly => {
                "type name refers to its block's alias, not the outer type it shadows"
            }
            DiagKind::ValueShadowsType => "value name shadows a type of the same name",
        };
        write!(w, "{msg}")
    }

    fn span(&self) -> Span {
        self.span
    }
}

/// A name in a result that alternatives share, unbound under only some of them
#[derive(Clone)]
struct UnboundUnderAlts {
    span: Span,
    /// The `|` of each alternative that leaves it unbound
    bars: Vec<Span>,
}

impl Diagnose for UnboundUnderAlts {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "unbound type name under some alternatives")
    }

    fn span(&self) -> Span {
        self.span
    }

    fn annotations(&self) -> Box<dyn Iterator<Item = Box<dyn Annotate>>> {
        Box::new(
            self.bars
                .clone()
                .into_iter()
                .map(|bar| Box::new(UnboundUnderAlt(bar)) as Box<dyn Annotate>),
        )
    }
}

struct UnboundUnderAlt(Span);

impl Annotate for UnboundUnderAlt {
    fn kind(&self) -> AnnotationKind {
        AnnotationKind::Context
    }

    fn span(&self) -> Span {
        self.0
    }

    fn message(&self, _file: &File<'_>, w: &mut dyn Write) -> fmt::Result {
        write!(w, "not bound by this alternative")
    }
}

pub(crate) fn check(
    root: &mut Root,
    prelude: &mut [crate::PreludeImport],
    file: &File<'_>,
    symtab: &sym::Table,
    bintab: &BinTable,
    diags: &Diags,
) {
    // A later module or runtime item can also replace a type-only default.
    let mut type_only = FxHashSet::default();
    for import in prelude.iter() {
        match import {
            crate::PreludeImport::Items { items, .. } => {
                for item in items {
                    if item.type_only {
                        type_only.insert(item.bind.as_str());
                    } else {
                        type_only.remove(item.bind.as_str());
                    }
                }
            }
            crate::PreludeImport::ModuleAsIs { bind, .. }
            | crate::PreludeImport::ModuleRenamed { bind, .. } => {
                type_only.remove(bind.as_str());
            }
        }
    }
    let mut check = Check {
        type_only,
        used: crate::prelude_items(prelude)
            .map(|_| Cell::new(false))
            .collect(),
        prelude: crate::prelude_items(prelude).collect(),
        file,
        symtab,
        bintab,
        diags,
        unbound: RefCell::new(None),
    };
    check.function(None, &mut root.0);
    let used: Vec<_> = check.used.iter().map(Cell::get).collect();
    drop(check);
    let mut used = used.into_iter();
    for import in prelude {
        if let crate::PreludeImport::Items { items, .. } = import {
            for item in items {
                item.type_used = used.next().unwrap();
            }
        }
    }
}

struct Check<'a> {
    prelude: Vec<(&'a str, &'a crate::PreludeItem)>,
    type_only: FxHashSet<&'a str>,
    used: Vec<Cell<bool>>,
    file: &'a File<'a>,
    symtab: &'a sym::Table,
    bintab: &'a BinTable,
    diags: &'a Diags,
    /// While resolving a result that alternatives share, the unbound names, which are
    /// reported once all of them have been tried
    unbound: RefCell<Option<Vec<Span>>>,
}

/// How a block's own statements declare one of its variables
#[derive(Clone, Copy, PartialEq, Eq)]
enum Decl {
    /// A `def` or `class`, which is visible throughout the block
    Hoisted,
    /// An import, which is also visible throughout the block
    Import,
}

/// How a block's own statements declare its variables
#[derive(Default)]
struct Decls {
    decls: Vec<Option<Decl>>,
    /// The modules a block's imports bind, by the index of the variable each binds.
    /// Modules are not nested, so `security.unix` and `security.nfs4` bind the one
    /// variable `security` and only their whole paths say what it holds.
    modules: Vec<(usize, ModulePath)>,
}

/// The path of a module bound to a variable, relative to the variable's own name
#[derive(Clone, Copy)]
enum ModulePath {
    /// The variable is the head of a dotted path, which this spans in full
    Dotted(Span),
    /// The variable is the whole path, as for `import math: m`
    Bind,
}

impl Decls {
    fn decl(&self, index: usize) -> Option<Decl> {
        self.decls.get(index).copied().flatten()
    }

    /// Whether an import bound a module to the variable at `index`, which constrains
    /// what a dotted type name reaching that variable may say.
    fn imports_module(&self, index: usize) -> bool {
        self.modules.iter().any(|(bound, _)| *bound == index)
    }

    /// Whether `path` names a type in a module bound to the variable at `index`.
    fn names_module(&self, file: &File<'_>, index: usize, path: &[&str]) -> bool {
        self.modules
            .iter()
            .filter(|(bound, _)| *bound == index)
            .any(|(_, module)| match module {
                ModulePath::Dotted(span) => names_type_in(file.str(*span), path),
                ModulePath::Bind => path.len() == 2,
            })
    }
}

/// Whether the dotted module path `module` is what holds the type `path` names. Modules
/// are not nested, so the path must be the module's own components and then one name.
pub(crate) fn names_type_in(module: &str, path: &[&str]) -> bool {
    let components = module.split('.');
    components.clone().count() + 1 == path.len()
        && components.eq(path[..path.len() - 1].iter().copied())
}

struct Frame<'s> {
    outer: Option<&'s Frame<'s>>,
    kind: FrameKind<'s>,
}

enum FrameKind<'s> {
    /// A lexical scope, holding the variables elaboration left in it and the type-only
    /// declarations of its statements
    Scope {
        vars: &'s [Cell<Var>],
        decls: Decls,
        /// The type-only declarations, numbered as [`Stmt::type_decls`] numbers them.
        /// They are visible only within the block's statements, where they are found
        /// before its variables.
        types: Vec<TypeName>,
        /// Whether names are being resolved within the block's statements, where its
        /// declarations are visible before they appear
        in_body: Cell<bool>,
    },
    /// The binders of a declaration
    Binders { names: Vec<TypeName> },
}

/// A name declared for types alone: a binder, or a type-only declaration of a block
struct TypeName {
    span: Span,
    /// The whole dotted path of a type-only module import, of which `span` is only the
    /// head. Modules are not nested, so `security.unix` and `security.nfs4` are separate
    /// imports that happen to share the head they bind, and only the whole path says
    /// which module a dotted type name comes from. For a renamed import, this is
    /// the local name instead.
    module: Option<Span>,
    /// A type-only import rather than a binder
    import: bool,
    /// The declaration of an alias, which is visible throughout its block but shadows
    /// an outer name even before it appears
    alias: Option<Span>,
    /// Whether an unused name should be diagnosed.
    warn_unused: bool,
    used: Cell<bool>,
}

impl TypeName {
    fn new(decl: TypeDecl<'_>) -> Self {
        let (module, import, alias, used) = match decl {
            // A type name spells the module's path, or the name it is renamed to
            TypeDecl::ModuleAsIs { module, is_pub, .. } => (Some(module), true, None, is_pub),
            TypeDecl::ModuleRenamed { bind, is_pub, .. } => (Some(bind.span), true, None, is_pub),
            // An exported name may be used elsewhere
            TypeDecl::ItemAsIs { is_pub, .. } | TypeDecl::ItemRenamed { is_pub, .. } => {
                (None, true, None, is_pub)
            }
            TypeDecl::Alias(alias) => (None, false, Some(alias.span()), false),
            TypeDecl::Family(family) => (None, false, Some(family.span()), false),
            TypeDecl::Protocol(_) => (None, false, None, false),
        };
        TypeName {
            span: decl.name(),
            module,
            import,
            alias,
            warn_unused: import,
            used: Cell::new(used),
        }
    }

    /// The name this binds, which for a dotted module import is only its head.
    fn bound_name<'a>(&self, file: &'a File<'_>) -> &'a str {
        file.str(self.span)
    }

    /// Whether this is what `path` names. A module import holds the type the path ends
    /// with; every other declaration names a type itself, so it matches its own name.
    fn matches(&self, file: &File<'_>, path: &[&str]) -> bool {
        match self.module {
            Some(module) => names_type_in(file.str(module), path),
            None => path[0] == self.bound_name(file),
        }
    }

    /// Where an unused name is reported, which for a module import is its whole path.
    fn report_span(&self) -> Span {
        self.module.unwrap_or(self.span)
    }
}

impl<'s> Frame<'s> {
    fn block_scope(outer: Option<&'s Frame<'s>>, vars: &'s mut [Var], stmts: &[Stmt]) -> Self {
        let mut decls = Decls {
            decls: vec![None; vars.len()],
            modules: Vec::new(),
        };
        let mut types = Vec::new();
        for stmt in stmts {
            declare_stmt(stmt, &mut decls);
            stmt.type_decls(&mut |decl| types.push(TypeName::new(decl)));
        }
        Frame {
            outer,
            kind: FrameKind::Scope {
                vars: Cell::from_mut(vars).as_slice_of_cells(),
                decls,
                types,
                in_body: Cell::new(false),
            },
        }
    }

    fn elem_scope(outer: &'s Frame<'s>, vars: &'s mut [Var]) -> Self {
        Frame {
            outer: Some(outer),
            kind: FrameKind::Scope {
                vars: Cell::from_mut(vars).as_slice_of_cells(),
                decls: Decls::default(),
                types: Vec::new(),
                in_body: Cell::new(false),
            },
        }
    }

    fn binders(outer: &'s Frame<'s>, binders: Option<&Binders>) -> Self {
        let names = binders
            .into_iter()
            .flat_map(|binders| &binders.binders)
            .map(|binder| TypeName {
                span: binder.ident.span,
                module: None,
                import: false,
                alias: None,
                warn_unused: true,
                used: Cell::new(false),
            })
            .collect();
        Frame {
            outer: Some(outer),
            kind: FrameKind::Binders { names },
        }
    }

    /// Enter the statements of the block this frame is the scope of, where the block's
    /// declarations are visible before they appear, and its type-only declarations at all.
    fn enter_body(&self) {
        if let FrameKind::Scope { in_body, .. } = &self.kind {
            in_body.set(true);
        }
    }

    /// The type-only names visible in this frame
    fn type_names(&self) -> &[TypeName] {
        match &self.kind {
            FrameKind::Scope { types, in_body, .. } if in_body.get() => types,
            FrameKind::Scope { .. } => &[],
            FrameKind::Binders { names } => names,
        }
    }
}

fn declare(decls: &mut Decls, ident: &Ident, decl: Decl) -> Option<usize> {
    let Some(Res {
        index, depth: 0, ..
    }) = ident.res
    else {
        return None;
    };
    let slot = decls.decls.get_mut(index)?;
    *slot = Some(decl);
    Some(index)
}

/// Record how a statement declares variables of its enclosing block.
fn declare_stmt(stmt: &Stmt, decls: &mut Decls) {
    match stmt {
        Stmt::NlGuard(guard) => declare_stmt(&guard.body, decls),
        Stmt::Def(def) => {
            declare(decls, &def.ident, Decl::Hoisted);
        }
        Stmt::Class(class) => {
            declare(decls, &class.ident, Decl::Hoisted);
        }
        Stmt::Import(import) => {
            for element in &import.elements {
                match element {
                    ImportElement::ModuleAsIs {
                        module,
                        bind,
                        type_only: None,
                        ..
                    } => declare_module(decls, bind, ModulePath::Dotted(*module)),
                    ImportElement::ModuleRenamed {
                        bind,
                        type_only: None,
                        ..
                    } => declare_module(decls, bind, ModulePath::Bind),
                    ImportElement::ModuleAsIs {
                        type_only: Some(_), ..
                    }
                    | ImportElement::ModuleRenamed {
                        type_only: Some(_), ..
                    } => {}
                    ImportElement::Items { items, .. } => {
                        for item in items {
                            declare(decls, item.bind(), Decl::Import);
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

/// Record a module import, which binds only the head of the path it names.
fn declare_module(decls: &mut Decls, ident: &Ident, module: ModulePath) {
    if let Some(index) = declare(decls, ident, Decl::Import) {
        decls.modules.push((index, module));
    }
}

impl Check<'_> {
    fn sym_name(&self, sym: sym::Id) -> Option<&str> {
        self.symtab
            .get_by_index(sym.index())
            .map(|id| &self.bintab[*id])
    }

    fn is_value_visible(
        &self,
        var: Var,
        name: &str,
        decl: Option<Decl>,
        in_body: bool,
        site: u32,
    ) -> bool {
        if self.sym_name(var.sym) != Some(name) {
            return false;
        }
        if var.is_prelude() && self.type_only.contains(name) {
            return false;
        }
        match var.origin {
            Origin::Source(span) | Origin::SelfParam(span) | Origin::Import(span) => {
                span.start < site || (decl.is_some() && in_body)
            }
            Origin::PreludeModule | Origin::PreludeItem { .. } | Origin::Repl => true,
            Origin::Synthetic => false,
        }
    }

    fn has_value(&self, frame: &Frame<'_>, name: &str, site: u32) -> bool {
        let mut frame = Some(frame);
        while let Some(current) = frame {
            if let FrameKind::Scope {
                vars,
                decls,
                in_body,
                ..
            } = &current.kind
                && vars.iter().enumerate().rev().any(|(index, cell)| {
                    self.is_value_visible(cell.get(), name, decls.decl(index), in_body.get(), site)
                })
            {
                return true;
            }
            frame = current.outer;
        }
        false
    }

    /// Whether a type named `name` is visible at `site`. An alias counts only once
    /// declared, so a value is diagnosed where the later of the two appears.
    fn has_type(&self, frame: &Frame<'_>, name: &str, site: u32) -> bool {
        let mut frame = Some(frame);
        while let Some(current) = frame {
            if current.type_names().iter().rev().any(|found| {
                found.bound_name(self.file) == name
                    && found.alias.is_none_or(|alias| site > alias.end)
            }) {
                return true;
            }
            frame = current.outer;
        }
        false
    }

    fn warn_value_name(&self, frame: &Frame<'_>, ident: &Ident) {
        if self.has_type(frame, self.file.str(ident.span), ident.span.start) {
            self.diags
                .push(SimpleDiag::new(DiagKind::ValueShadowsType, ident.span));
        }
    }

    fn warn_type_name(&self, frame: &Frame<'_>, span: Span) {
        if self.has_value(frame, self.file.str(span), span.start) {
            self.diags
                .push(SimpleDiag::new(DiagKind::TypeShadowsValue, span));
        }
    }

    /// Find what the dotted `path`, written at `site`, refers to, and whether that is an
    /// import.
    fn lookup(&self, frame: &Frame<'_>, path: &[&str], site: u32) -> Option<(TypeRes, bool)> {
        let name = path[0];
        let mut depth = 0;
        let mut frame = Some(frame);
        while let Some(current) = frame {
            let res = |entry| TypeRes {
                depth,
                entry,
                node: None,
            };
            // A later binding of a name shadows an earlier one
            let names = current.type_names();
            if let Some(index) = names
                .iter()
                .rposition(|found| found.matches(self.file, path))
            {
                let found = &names[index];
                found.used.set(true);
                if let Some(alias) = found.alias
                    && site <= alias.end
                    // Past the block's own variables, whose conflicts with its aliases
                    // are diagnosed at the alias
                    && let Some(outer) = current.outer
                    && (self.has_type(outer, name, site) || self.has_value(outer, name, site))
                {
                    self.diags.push(SimpleDiag::new(
                        DiagKind::AliasShadowsEarly,
                        Span {
                            start: site,
                            end: site + name.len() as u32,
                        },
                    ));
                }
                let entry = match current.kind {
                    FrameKind::Scope { .. } => TypeEntry::Type(index),
                    FrameKind::Binders { .. } => TypeEntry::Binder(index),
                };
                return Some((res(entry), found.import));
            }
            if let FrameKind::Scope {
                vars,
                decls,
                in_body,
                ..
            } = &current.kind
            {
                // A later binding of a name shadows an earlier one
                for (index, cell) in vars.iter().enumerate().rev() {
                    let var = cell.get();
                    let decl = decls.decl(index);
                    if !self.is_value_visible(var, name, decl, in_body.get(), site) {
                        continue;
                    }
                    // An import binds only the head of the module path it names, so the
                    // whole path must be one of the modules actually imported.
                    if decls.imports_module(index) && !decls.names_module(self.file, index, path) {
                        continue;
                    }
                    cell.update(|mut var| {
                        var.flags.insert(VarFlags::TYPE_USED);
                        var
                    });
                    return Some((
                        res(TypeEntry::Var(index)),
                        decl == Some(Decl::Import) || var.is_prelude(),
                    ));
                }
            }
            if current.outer.is_none()
                && self.type_only.contains(name)
                && let Some((index, (_, item))) = self
                    .prelude
                    .iter()
                    .enumerate()
                    .rev()
                    .find(|(_, (_, item))| item.bind == name)
                && item.type_only
            {
                self.used[index].set(true);
                return Some((res(TypeEntry::Prelude(index)), true));
            }
            depth += 1;
            frame = current.outer;
        }
        None
    }

    fn annot(&mut self, frame: &Frame<'_>, annot: &mut Option<Box<Annot>>) {
        if let Some(annot) = annot {
            self.ty(frame, &mut annot.ty);
        }
    }

    fn ty(&mut self, frame: &Frame<'_>, ty: &mut TypeExpr) {
        ty.each_name(&mut |name| match name {
            NameMut::Name(head, res, fields) => self.name(frame, head, res, fields),
            // A quantified type's binders scope it as a def's do
            NameMut::Quantified(binders, func) => {
                let inner = Frame::binders(frame, Some(binders));
                self.binder_types(&inner, Some(binders));
                self.ty(&inner, func);
                self.unused_types(&inner);
            }
        });
    }

    fn name(&self, frame: &Frame<'_>, head: Span, res: &mut Option<TypeRes>, fields: &[Span]) {
        let path: Vec<_> = iter::once(head)
            .chain(fields.iter().copied())
            .map(|span| self.file.str(span))
            .collect();
        let dotted = !fields.is_empty();
        match self.lookup(frame, &path, head.start) {
            // What is unbound is everything the last component is looked up in, which for
            // a dotted name is the module it says holds the type.
            None => {
                let span = Span {
                    start: head.start,
                    end: match fields.split_last() {
                        Some((_, [.., module])) => module.end,
                        _ => head.end,
                    },
                };
                match &mut *self.unbound.borrow_mut() {
                    Some(unbound) => unbound.push(span),
                    None => self
                        .diags
                        .push(SimpleDiag::new(DiagKind::UnboundType, span)),
                }
            }
            Some((found, import)) => {
                *res = Some(found);
                if dotted && !import {
                    self.diags
                        .push(SimpleDiag::new(DiagKind::DottedNonImport, head));
                }
            }
        }
    }

    /// Resolve a family case. An alternative's binders scope its items and the result,
    /// which is resolved under each alternative in turn.
    fn family_case(&mut self, frame: &Frame<'_>, case: &mut FamilyCase) {
        let count = case.alts.len();
        let shared = count > 1;
        let mut unbound: Vec<(Span, usize)> = Vec::new();
        // The first alternative goes last, so that the result's names link to it
        for index in (1..count).chain(0..1) {
            let alt = &mut case.alts[index];
            let binders = alt.binders.as_mut().map(|(_, binders)| &mut **binders);
            let inner = Frame::binders(frame, binders.as_deref());
            self.binder_types(&inner, binders);
            self.ty(&inner, &mut alt.body);
            if let Some((_, result)) = &mut case.result {
                if shared {
                    *self.unbound.borrow_mut() = Some(Vec::new());
                }
                self.ty(&inner, result);
                if let Some(spans) = self.unbound.take() {
                    unbound.extend(spans.into_iter().map(|span| (span, index)));
                }
                if index != 0 {
                    alt.result_res.clear();
                    result_res(result, &mut alt.result_res);
                }
            }
            self.unused_types(&inner);
        }
        unbound.sort_by_key(|&(span, index)| (span.start, index));
        for group in unbound.chunk_by(|(left, _), (right, _)| left == right) {
            let span = group[0].0;
            if group.len() == count {
                self.diags
                    .push(SimpleDiag::new(DiagKind::UnboundType, span));
            } else {
                let bars = group
                    .iter()
                    .filter_map(|&(_, index)| case.alts[index].bar_span)
                    .collect();
                self.diags.push(UnboundUnderAlts { span, bars });
            }
        }
    }

    fn unused_types(&self, frame: &Frame<'_>) {
        let (FrameKind::Scope { types: names, .. } | FrameKind::Binders { names }) = &frame.kind;
        for name in names {
            if !name.warn_unused || name.used.get() || name.bound_name(self.file).starts_with('_') {
                continue;
            }
            if name.import {
                self.diags.push(SimpleDiag::new(
                    DiagKind::UnusedTypeImport,
                    name.report_span(),
                ));
            } else {
                self.diags
                    .push(SimpleDiag::new(DiagKind::UnusedBinder, name.report_span()));
            }
        }
    }

    fn function(&mut self, outer: Option<&Frame<'_>>, func: &mut Function) {
        let Function {
            params,
            input,
            output,
            ret,
            body,
            ..
        } = func;
        let frame = Frame::block_scope(outer, &mut body.vars, &body.stmts);
        for param in params.iter_mut() {
            self.param(&frame, param);
        }
        for ty in implicit_tys_mut(input, output) {
            self.ty(&frame, ty);
        }
        if let Some(ret) = ret {
            self.ty(&frame, &mut ret.ty);
        }
        self.check_stmts(&frame, &mut body.stmts);
    }

    /// Enter a block frame's body, check overloads and statements, and report unused
    /// type names declared in it.
    fn check_stmts(&mut self, frame: &Frame<'_>, stmts: &mut [Stmt]) {
        frame.enter_body();
        self.overloads(stmts);
        for stmt in stmts {
            self.stmt(frame, stmt);
        }
        self.unused_types(frame);
    }

    /// Report a type-only def that no def of the same name among its block's
    /// statements implements.
    fn overloads(&self, stmts: &[Stmt]) {
        let defs = stmts.iter().filter_map(|stmt| match stmt {
            Stmt::Def(def) => Some(def),
            _ => None,
        });
        let impls: FxHashSet<&str> = defs
            .clone()
            .filter(|def| !def.is_type_only())
            .map(|def| self.file.str(def.ident.span))
            .collect();
        for def in defs {
            if def.is_type_only() && !impls.contains(self.file.str(def.ident.span)) {
                self.diags.push(SimpleDiag::new(
                    DiagKind::OverloadWithoutImpl,
                    def.ident.span,
                ));
            }
        }
    }

    /// Check a function declared with binders.
    fn def(&mut self, frame: &Frame<'_>, binders: Option<&mut Binders>, func: &mut Function) {
        let inner = Frame::binders(frame, binders.as_deref());
        self.binder_types(&inner, binders);
        self.function(Some(&inner), func);
        self.unused_types(&inner);
    }

    fn binder_types(&mut self, frame: &Frame<'_>, binders: Option<&mut Binders>) {
        for binder in binders.into_iter().flat_map(|binders| &mut binders.binders) {
            if let Some(bound) = &mut binder.bound {
                self.ty(frame, &mut bound.ty);
            }
            if let Some(default) = &mut binder.default {
                self.ty(frame, &mut default.ty);
            }
        }
    }

    fn param(&mut self, frame: &Frame<'_>, param: &mut PatItem) {
        let warn_bind = |this: &mut Self, bind: &mut PatBind| match bind {
            PatBind::Ident(ident) => this.warn_value_name(frame, ident),
            PatBind::Nested { pattern, .. } => this.pattern(frame, pattern),
        };
        match param {
            PatItem::Pos {
                bind, ty, default, ..
            }
            | PatItem::Key {
                bind, ty, default, ..
            } => {
                warn_bind(self, bind);
                if let Some(default) = default {
                    self.expr(frame, &mut default.expr);
                }
                self.annot(frame, ty);
            }
            PatItem::ConstKey {
                bind,
                key_expr,
                ty,
                default,
                ..
            } => {
                warn_bind(self, bind);
                self.expr(frame, key_expr);
                if let Some(default) = default {
                    self.expr(frame, &mut default.expr);
                }
                self.annot(frame, ty);
            }
            PatItem::Rest { ident, ty, .. } => {
                if let Some(ident) = ident {
                    self.warn_value_name(frame, ident);
                }
                self.annot(frame, ty);
            }
        }
    }

    fn pattern(&mut self, frame: &Frame<'_>, pattern: &mut Pattern) {
        match pattern {
            Pattern::Constant { .. } => {}
            Pattern::TypeTest(test) => self.pattern(frame, &mut test.pattern),
            Pattern::Ident(PatIdent { ident, ty, default }) => {
                self.warn_value_name(frame, ident);
                if let Some(default) = default {
                    self.expr(frame, &mut default.expr);
                }
                self.annot(frame, ty);
            }
            Pattern::Unpack(params) => {
                for param in params {
                    self.param(frame, param);
                }
            }
            Pattern::Alt(alt) => {
                for pattern in &mut alt.alts {
                    self.pattern(frame, pattern);
                }
            }
        }
    }

    fn stmt(&mut self, frame: &Frame<'_>, stmt: &mut Stmt) {
        match stmt {
            Stmt::NlGuard(guard) => self.stmt(frame, &mut guard.body),
            Stmt::Prim(prim) => self.prim(frame, prim),
            Stmt::Let(node) => {
                self.prim(frame, &mut node.rhs);
                if let Some((body, _)) = &mut node.else_branch {
                    self.block(frame, body, None);
                }
                self.pattern(frame, &mut node.bind);
            }
            Stmt::Bind(node) => {
                self.expr(frame, &mut node.expr);
                if let Some((body, _)) = &mut node.else_branch {
                    self.block(frame, body, None);
                }
                self.pattern(frame, &mut node.bind);
            }
            Stmt::Assign(node) => {
                self.lvalue(frame, &mut node.lhs);
                self.prim(frame, &mut node.rhs);
            }
            Stmt::Import(import) => {
                for element in &import.elements {
                    match element {
                        ImportElement::ModuleAsIs {
                            bind,
                            type_only: Some(_),
                            ..
                        }
                        | ImportElement::ModuleRenamed {
                            bind,
                            type_only: Some(_),
                            ..
                        } => self.warn_type_name(frame, bind.span),
                        ImportElement::Items { items, .. } => {
                            for item in items.iter().filter(|item| item.is_type_only()) {
                                self.warn_type_name(frame, item.bind().span);
                            }
                        }
                        _ => {}
                    }
                }
            }
            Stmt::Break(..) | Stmt::Continue(..) => {}
            Stmt::TypeAlias(alias) => {
                self.warn_type_name(frame, alias.ident.span);
                let inner = Frame::binders(frame, alias.binders.as_deref());
                self.binder_types(&inner, alias.binders.as_deref_mut());
                // An opaque alias has no body to use its binders in
                if let AliasBody::Type(ty) = &mut alias.body {
                    self.ty(&inner, ty);
                    self.unused_types(&inner);
                }
            }
            Stmt::TypeFamily(family) => {
                self.warn_type_name(frame, family.ident.span);
                let inner = Frame::binders(frame, family.binders.as_deref());
                self.binder_types(&inner, family.binders.as_deref_mut());
                for case in &mut family.cases {
                    self.family_case(&inner, case);
                }
                // A case with a result of its own needn't name the family's binders
            }
            Stmt::Def(def) => {
                // An overload names the value its implementation binds
                if !def.is_type_only() {
                    self.warn_value_name(frame, &def.ident);
                }
                for decorator in &mut def.decorators {
                    self.expr(frame, &mut decorator.expr);
                }
                self.def(frame, def.binders.as_deref_mut(), &mut def.func);
            }
            Stmt::Class(class) => {
                if class.is_protocol() {
                    // A protocol is visible throughout its block, so a value of the
                    // block is diagnosed where the value is bound
                    if let Some(enclosing) = frame.outer {
                        self.warn_type_name(enclosing, class.ident.span);
                    }
                } else {
                    self.warn_value_name(frame, &class.ident);
                }
                self.class(frame, class)
            }
            Stmt::Return(ret) => {
                if let Some(expr) = &mut ret.expr {
                    self.expr(frame, expr);
                }
            }
            Stmt::Throw(node) => self.expr(frame, &mut node.expr),
            Stmt::Loop(node) => self.block(frame, &mut node.body, None),
            Stmt::While(node) => {
                self.expr(frame, &mut node.expr);
                self.block(
                    frame,
                    &mut node.body,
                    node.bind.as_mut().map(|bind| &mut bind.pattern),
                );
            }
            Stmt::For(node) => {
                if let Some(expr) = &mut node.expr {
                    self.expr(frame, expr);
                }
                self.block(frame, &mut node.body, Some(&mut node.bind));
            }
        }
    }

    fn class(&mut self, frame: &Frame<'_>, class: &mut Class) {
        for decorator in &mut class.decorators {
            self.expr(frame, &mut decorator.expr);
        }
        let inner = Frame::binders(frame, class.binders.as_deref());
        self.binder_types(&inner, class.binders.as_deref_mut());
        for super_ref in &mut class.super_refs {
            // Elaboration resolves the head of a supertype that exists at runtime
            if super_ref.type_only {
                self.name(
                    &inner,
                    super_ref.ident.span,
                    &mut super_ref.res,
                    &super_ref.fields,
                );
            }
            for ty in super_ref.args.iter_mut().flat_map(TypeParam::tys_mut) {
                self.ty(&inner, ty);
            }
        }
        let impls: FxHashSet<(bool, &str)> = class
            .body
            .members
            .iter()
            .filter_map(|member| match member {
                // A protocol's own member is its overloads' implementation
                ClassMember::Method(method) if method.at_span.is_none() => {
                    Some((method.special.is_some(), self.file.str(method.name_span)))
                }
                _ => None,
            })
            .collect();
        // Methods of one name merge only through their decorators, as a getter and
        // a setter do. A plain method's decorators only say its namespace.
        let mut plain = FxHashSet::default();
        for member in &class.body.members {
            let ClassMember::Method(method) = member else {
                continue;
            };
            let namespace = |decorator: &Decorator| {
                matches!(&decorator.expr, Expr::Ident(ident)
                    if matches!(self.file.str(ident.span), "class" | "static"))
            };
            if method.at_span.is_some() || !method.decorators.iter().all(namespace) {
                continue;
            }
            let instance = method.decorators.is_empty();
            let key = (
                method.special.is_some(),
                self.file.str(method.name_span),
                instance,
            );
            if !plain.insert(key) {
                self.diags
                    .push(SimpleDiag::new(DiagKind::RepeatedMethod, method.name_span));
            }
        }
        for member in &mut class.body.members {
            match member {
                ClassMember::Method(method) => {
                    if method.at_span.is_some()
                        && !impls
                            .contains(&(method.special.is_some(), self.file.str(method.name_span)))
                    {
                        self.diags.push(SimpleDiag::new(
                            DiagKind::OverloadWithoutImpl,
                            method.name_span,
                        ));
                    }
                    for decorator in &mut method.decorators {
                        self.expr(&inner, &mut decorator.expr);
                    }
                    self.def(&inner, method.binders.as_deref_mut(), &mut method.func);
                }
                ClassMember::Field(field) => {
                    for decorator in &mut field.decorators {
                        self.expr(&inner, &mut decorator.expr);
                    }
                    match &mut field.init {
                        FieldInit::None => {}
                        FieldInit::Expr(expr) | FieldInit::Const(expr, _) => {
                            self.expr(&inner, expr)
                        }
                        FieldInit::Thunk(func) => self.function(Some(&inner), func),
                    }
                    self.annot(&inner, &mut field.ty);
                }
            }
        }
        self.unused_types(&inner);
    }

    fn prim(&mut self, frame: &Frame<'_>, prim: &mut PrimStmt) {
        match prim {
            PrimStmt::Expr(expr) => self.expr(frame, expr),
            PrimStmt::If(node) => self.visit_if_with(frame, node, Self::block),
            PrimStmt::Match(node) => self.match_stmt(frame, node),
            PrimStmt::Try(node) => {
                self.function(Some(frame), &mut node.body);
                for handler in &mut node.handlers {
                    if let Some(expr) = &mut handler.class_expr {
                        self.expr(frame, expr);
                    }
                    self.function(Some(frame), &mut handler.func);
                }
                if let Some((func, _)) = &mut node.finally {
                    self.function(Some(frame), func);
                }
            }
        }
    }

    fn block(&mut self, frame: &Frame<'_>, block: &mut Block, pattern: Option<&mut Pattern>) {
        let inner = Frame::block_scope(Some(frame), &mut block.vars, &block.stmts);
        if let Some(pattern) = pattern {
            self.pattern(&inner, pattern);
        }
        self.check_stmts(&inner, &mut block.stmts);
    }

    fn match_stmt(&mut self, frame: &Frame<'_>, node: &mut Match<Block>) {
        self.expr(frame, &mut node.scrutinee);
        for arm in &mut node.arms {
            let inner = Frame::block_scope(Some(frame), &mut arm.body.vars, &arm.body.stmts);
            self.pattern(&inner, &mut arm.pattern);
            if let Some(guard) = &mut arm.guard {
                self.expr(&inner, &mut guard.expr);
                if let Some(bind) = &mut guard.bind {
                    self.pattern(&inner, &mut bind.pattern);
                }
            }
            self.check_stmts(&inner, &mut arm.body.stmts);
        }
    }

    fn visit_if_with<B>(
        &mut self,
        frame: &Frame<'_>,
        node: &mut If<B>,
        mut visit_body: impl FnMut(&mut Self, &Frame<'_>, &mut B, Option<&mut Pattern>),
    ) {
        for branch in
            std::iter::once(&mut node.tbranch).chain(node.elif_branches.iter_mut().map(|(b, _)| b))
        {
            self.expr(frame, &mut branch.expr);
            visit_body(
                self,
                frame,
                &mut branch.body,
                branch.bind.as_mut().map(|b| &mut b.pattern),
            );
        }
        if let Some((body, _)) = &mut node.else_branch {
            visit_body(self, frame, body, None);
        }
    }

    fn visit_elem_body<T>(
        &mut self,
        frame: &Frame<'_>,
        body: &mut ExprBody<T>,
        pattern: Option<&mut Pattern>,
        visit_elem: fn(&mut Self, &Frame<'_>, &mut T),
    ) {
        let inner = Frame::elem_scope(frame, &mut body.vars);
        if let Some(pattern) = pattern {
            self.pattern(&inner, pattern);
        }
        for elem in &mut body.elems {
            visit_elem(self, &inner, elem);
        }
    }

    fn visit_elem_if<T>(
        &mut self,
        frame: &Frame<'_>,
        node: &mut If<ExprBody<T>>,
        visit_elem: fn(&mut Self, &Frame<'_>, &mut T),
    ) {
        self.visit_if_with(frame, node, |this, frame, body, pattern| {
            this.visit_elem_body(frame, body, pattern, visit_elem);
        });
    }

    fn visit_elem_for<T>(
        &mut self,
        frame: &Frame<'_>,
        node: &mut For<ExprBody<T>>,
        visit_elem: fn(&mut Self, &Frame<'_>, &mut T),
    ) {
        if let Some(expr) = &mut node.expr {
            self.expr(frame, expr);
        }
        self.visit_elem_body(frame, &mut node.body, Some(&mut node.bind), visit_elem);
    }

    fn visit_elem_match<T>(
        &mut self,
        frame: &Frame<'_>,
        node: &mut Match<ExprBody<T>>,
        visit_elem: fn(&mut Self, &Frame<'_>, &mut T),
    ) {
        self.expr(frame, &mut node.scrutinee);
        for arm in &mut node.arms {
            let inner = Frame::elem_scope(frame, &mut arm.body.vars);
            self.pattern(&inner, &mut arm.pattern);
            if let Some(guard) = &mut arm.guard {
                self.expr(&inner, &mut guard.expr);
                if let Some(bind) = &mut guard.bind {
                    self.pattern(&inner, &mut bind.pattern);
                }
            }
            for elem in &mut arm.body.elems {
                visit_elem(self, &inner, elem);
            }
        }
    }

    fn arg(&mut self, frame: &Frame<'_>, arg: &mut Arg) {
        match arg {
            Arg::Pos(node) => self.expr(frame, &mut node.expr),
            Arg::Key(node) => self.expr(frame, &mut node.expr),
            Arg::Expand(node) => self.expr(frame, &mut node.expr),
            Arg::DynamicKey(node) => {
                self.expr(frame, &mut node.key);
                self.expr(frame, &mut node.value);
            }
            Arg::For(node) => self.visit_elem_for(frame, node, Self::arg),
            Arg::If(node) => self.visit_elem_if(frame, node, Self::arg),
            Arg::Match(node) => self.visit_elem_match(frame, node, Self::arg),
        }
    }

    fn array_elem(&mut self, frame: &Frame<'_>, elem: &mut ArrayElem) {
        match elem {
            ArrayElem::Single(node) => self.expr(frame, &mut node.expr),
            ArrayElem::Expand(node) => self.expr(frame, &mut node.expr),
            ArrayElem::For(node) => self.visit_elem_for(frame, node, Self::array_elem),
            ArrayElem::If(node) => self.visit_elem_if(frame, node, Self::array_elem),
            ArrayElem::Match(node) => self.visit_elem_match(frame, node, Self::array_elem),
        }
    }

    fn dict_elem(&mut self, frame: &Frame<'_>, elem: &mut DictElem) {
        match elem {
            DictElem::Single(node) => self.expr(frame, &mut node.expr),
            DictElem::Key(node) => self.expr(frame, &mut node.expr),
            DictElem::Pair(node) => {
                self.expr(frame, &mut node.key);
                self.expr(frame, &mut node.value);
            }
            DictElem::Expand(node) => self.expr(frame, &mut node.expr),
            DictElem::For(node) => self.visit_elem_for(frame, node, Self::dict_elem),
            DictElem::If(node) => self.visit_elem_if(frame, node, Self::dict_elem),
            DictElem::Match(node) => self.visit_elem_match(frame, node, Self::dict_elem),
        }
    }

    fn lvalue(&mut self, frame: &Frame<'_>, value: &mut LValue) {
        match value {
            LValue::Ident(_) => {}
            LValue::Field { object, .. } | LValue::PrivateField { object, .. } => {
                self.expr(frame, object)
            }
            LValue::Index { exprs, .. } => {
                for expr in exprs.iter_mut() {
                    self.expr(frame, expr);
                }
            }
        }
    }

    fn expr(&mut self, frame: &Frame<'_>, expr: &mut Expr) {
        match expr {
            Expr::Group { expr, .. } | Expr::Unary { expr, .. } => self.expr(frame, expr),
            Expr::Cast { expr, annot, .. } => {
                self.expr(frame, expr);
                self.ty(frame, &mut annot.ty);
            }
            Expr::Binary { exprs, .. } | Expr::Index { exprs, .. } => {
                for expr in exprs.iter_mut() {
                    self.expr(frame, expr);
                }
            }
            Expr::Logical { exprs, .. } => {
                for expr in exprs {
                    self.expr(frame, expr);
                }
            }
            Expr::Range { exprs, .. } => {
                for expr in exprs.iter_mut().flatten() {
                    self.expr(frame, expr);
                }
            }
            // Only written binders make a frame, as type collection expects
            Expr::Lambda { func, binders, .. } => match binders {
                Some((_, binders)) => self.def(frame, Some(binders), func),
                None => self.function(Some(frame), func),
            },
            Expr::Call { arg0, args, .. } => {
                self.expr(frame, arg0);
                for arg in args {
                    self.arg(frame, arg);
                }
            }
            Expr::Get { object, .. } => self.expr(frame, object),
            Expr::Array { elems, .. } | Expr::Tuple { elems, .. } => {
                for elem in elems {
                    self.array_elem(frame, elem);
                }
            }
            Expr::Pack { args, .. } => {
                for arg in args {
                    self.arg(frame, arg);
                }
            }
            Expr::Dict { elems, .. } => {
                for elem in elems {
                    self.dict_elem(frame, elem);
                }
            }
            Expr::Concat { exprs, .. }
            | Expr::FmtSeq { exprs, .. }
            | Expr::BinConcat { exprs, .. } => {
                for expr in exprs.iter_mut() {
                    self.expr(frame, expr);
                }
            }
            Expr::Fmt { value, spec, .. } => {
                self.expr(frame, value);
                for expr in [&mut spec.width, &mut spec.precision].into_iter().flatten() {
                    self.expr(frame, expr);
                }
            }
            Expr::FmtParam { spec, .. } => {
                for expr in [&mut spec.width, &mut spec.precision].into_iter().flatten() {
                    self.expr(frame, expr);
                }
            }
            Expr::Ident(_)
            | Expr::Escape(..)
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

/// Record what each name in `ty` resolves to, by its head.
fn result_res(ty: &TypeExpr, out: &mut Vec<(Span, Option<TypeRes>)>) {
    ty.names(&mut |name| match name {
        NameRef::Name(head, res, _) => out.push((head, res)),
        NameRef::Quantified(_, func) => result_res(func, out),
    });
}
