//! A module's public interface: what its surface keeps, and the private
//! declarations its public declarations name.

use std::fmt::{self, Write};

use bitvec::{boxed::BitBox, slice::BitSlice, vec::BitVec};
use rustc_hash::FxHashSet;

use super::{
    Decl, DeclNode, Link, Referent, Shard, Target,
    surface::{Binder, Member, Name, Ref, Signature, SiteId, TypeExpr, TypeParam},
};
use crate::{
    diag::Span,
    diag::{NoteKind, Severity},
    typeck::{
        report::Report,
        r#type::{DeclId, DeclKind},
    },
};

/// A private declaration named in the public interface
pub(crate) struct Leak {
    /// The name, where it is written
    pub(crate) span: Span,
    pub(crate) private: DeclId,
    pub(crate) user: User,
}

/// The public part of the interface a [`Leak`] is in
#[derive(Clone, Copy)]
pub(crate) enum User {
    Decl(DeclId),
    /// A field of a class, by name
    Field(DeclId, Name),
    /// An exported variable, by the span of its name
    Value(Span),
}

impl Shard<'_> {
    /// Whether the shard's surface keeps each of its declarations, by offset, and
    /// the private declarations its interface names. The shard is not linked yet.
    ///
    /// The surface keeps the module's exports and their public and special members,
    /// but no private field: what a private field decides, its class's variance,
    /// the typelib records. A kept declaration's binders, signatures, supertypes
    /// and public fields' types are its interface, as is an exported variable's
    /// annotation.
    pub(crate) fn interface(&self) -> (BitBox, Vec<Leak>) {
        let exported: FxHashSet<usize> = self
            .exports
            .iter()
            .filter_map(|export| match export.target {
                Target::Local(Referent::Decl(decl)) => Some(decl.index()),
                _ => None,
            })
            .collect();

        let mut kept = BitVec::with_capacity(self.decls.len());
        for (index, decl) in self.decls.iter().enumerate() {
            // An outer declaration is allocated first
            // A quantified type's binders are kept with the interface types it is
            // written in
            let keep = !matches!(decl.kind, DeclKind::Closure | DeclKind::Quantifier)
                && match decl.outer {
                    None => exported.contains(&index),
                    Some((outer, _)) => {
                        kept[outer.index()]
                            && matches!(
                                self.decls[outer.index()].surface(),
                                Some(DeclNode::Class(_))
                            )
                            && match decl.surface() {
                                // Overload signatures share their implementation's
                                // visibility
                                Some(DeclNode::Methods(methods)) => {
                                    let primary = methods
                                        .iter()
                                        .find(|method| !method.overload)
                                        .unwrap_or(&methods[0]);
                                    primary.public || primary.special.is_some()
                                }
                                _ => true,
                            }
                    }
                };
            kept.push(keep);
        }

        let mut walk = Walk {
            shard: self,
            kept: &kept,
            leaks: Vec::new(),
            quantifiers: Vec::new(),
        };
        for (index, decl) in self.decls.iter().enumerate() {
            if !kept[index] {
                continue;
            }
            let id = DeclId::from_index(index);
            let user = User::Decl(id);
            match decl.surface().expect("only a unit with source is kept") {
                DeclNode::Class(class) => {
                    walk.binders(&class.binders, &user);
                    for supertype in &class.supers {
                        walk.name(&supertype.head, &user);
                        for ty in supertype.args.iter().flat_map(TypeParam::tys) {
                            walk.ty(ty, &user);
                        }
                    }
                    for member in &class.members {
                        // The names share the annotation, which the first stands for
                        if let Member::Field(field) = member
                            && field.public
                            && let (Some(annot), Some(&name)) = (field.annot, field.names.first())
                        {
                            walk.site(annot, &User::Field(id, name));
                        }
                    }
                }
                DeclNode::Alias(alias) => {
                    walk.binders(&alias.binders, &user);
                    if let Some(body) = alias.body {
                        walk.site(body, &user);
                    }
                }
                DeclNode::Family(family) => {
                    walk.binders(&family.binders, &user);
                    for case in &family.cases {
                        // A case's binders are kept with its family
                        walk.quantifiers.push((case.quantifier, user));
                        walk.site(case.body, &user);
                        if let Some(result) = case.result {
                            walk.site(result, &user);
                        }
                    }
                }
                DeclNode::Defs(defs) => {
                    for def in defs {
                        walk.binders(&def.binders, &user);
                        walk.sig(&def.sig, &user);
                    }
                }
                DeclNode::Methods(methods) => {
                    for method in methods {
                        walk.binders(&method.binders, &user);
                        walk.sig(&method.sig, &user);
                    }
                }
                DeclNode::Closure(_) | DeclNode::Quantifier(_) => {
                    unreachable!("a closure or quantified type is left out")
                }
            }
        }
        for value in &self.values {
            if let Some(annot) = value.annot {
                walk.site(annot, &User::Value(value.span));
            }
        }
        let Walk {
            mut leaks,
            mut quantifiers,
            ..
        } = walk;
        while let Some((quantifier, user)) = quantifiers.pop() {
            if kept[quantifier.index()] {
                continue;
            }
            kept.set(quantifier.index(), true);
            let Some(DeclNode::Quantifier(node)) = self.decls[quantifier.index()].surface() else {
                unreachable!("only a quantified type is found in one")
            };
            let mut walk = Walk {
                shard: self,
                kept: &kept,
                leaks: Vec::new(),
                quantifiers: Vec::new(),
            };
            walk.binders(&node.binders, &user);
            leaks.extend(walk.leaks);
            quantifiers.extend(walk.quantifiers);
        }
        (kept.into_boxed_bitslice(), leaks)
    }
}

/// Finds the private declarations an interface names
struct Walk<'h, 'u> {
    shard: &'h Shard<'u>,
    kept: &'h BitSlice,
    leaks: Vec<Leak>,
    /// The quantified types found, and the part of the interface each is in
    quantifiers: Vec<(DeclId, User)>,
}

impl Walk<'_, '_> {
    fn binders(&mut self, binders: &[Binder], user: &User) {
        for binder in binders {
            for site in [binder.bound, binder.default].into_iter().flatten() {
                self.site(site, user);
            }
        }
    }

    fn sig(&mut self, sig: &Signature, user: &User) {
        let annots = sig.params.iter().map(|param| param.annot);
        for site in annots.chain([sig.input, sig.output, sig.ret]).flatten() {
            self.site(site, user);
        }
    }

    fn site(&mut self, site: SiteId, user: &User) {
        self.ty(&self.shard.sites[site.index()].ty, user);
    }

    fn ty(&mut self, ty: &TypeExpr, user: &User) {
        ty.each_node(&mut |node| match node {
            TypeExpr::Name(head) => self.name(head, user),
            TypeExpr::Quantified { decl, .. } => self.quantifiers.push((*decl, *user)),
            _ => {}
        });
    }

    fn link(&self, head: &Ref) -> Option<&Link> {
        head.link.map(|link| &self.shard.links[link.index()])
    }

    fn name(&mut self, head: &Ref, user: &User) {
        let Some(link) = self.link(head) else {
            return;
        };
        // A name that isn't a type is diagnosed as such, and the surface erases it
        if let (Target::Local(Referent::Decl(decl)), None) = (link.base, link.item)
            && !self.kept[decl.index()]
            && is_type(self.shard.decls[decl.index()].kind)
        {
            self.leaks.push(Leak {
                span: head.span,
                private: decl,
                user: *user,
            });
        }
    }
}

fn is_type(kind: DeclKind) -> bool {
    kind.nominal() || kind == DeclKind::Alias
}

pub(crate) fn kind_word(kind: DeclKind) -> &'static str {
    match kind {
        DeclKind::Class => "class",
        DeclKind::Protocol => "protocol",
        DeclKind::OpaqueAlias => "opaque alias",
        DeclKind::Alias => "alias",
        DeclKind::Function | DeclKind::Annotation => "function",
        DeclKind::Closure => "closure",
        DeclKind::Quantifier => "quantified type",
    }
}

/// A private declaration named in the public interface
pub(crate) struct PrivateInInterface {
    span: Span,
    /// The private declaration's kind and name
    private: (&'static str, String),
    /// The public declaration that names it
    user: String,
}

impl PrivateInInterface {
    /// The leak's report, for a shard that is not linked yet
    pub(crate) fn new(shard: &Shard<'_>, leak: &Leak) -> Self {
        let decl = |id: DeclId| &shard.decls[id.index()];
        let name = |id: DeclId| {
            decl(id)
                .name
                .map_or("", |name| &shard.strings[name.text.index()])
        };
        let member = |class: DeclId, member: &str| format!("{}.{member}", name(class));
        let user = match leak.user {
            User::Decl(id) => match decl(id) {
                Decl {
                    outer: Some((class, _)),
                    surface: Some(DeclNode::Methods(methods)),
                    ..
                } => {
                    let method = match methods[0].special {
                        Some(_) => format!("({})", name(id)),
                        None => name(id).to_owned(),
                    };
                    format!("method `{}`", member(*class, &method))
                }
                _ => {
                    let kind = kind_word(decl(id).kind);
                    format!("{kind} `{}`", name(id))
                }
            },
            User::Field(class, field) => {
                let field = &shard.strings[field.text.index()];
                format!("field `{}`", member(class, field))
            }
            User::Value(span) => {
                let export = shard
                    .exports
                    .iter()
                    .find(|export| export.span == span)
                    .expect("an exported variable is exported");
                format!("exported variable `{}`", shard.strings[export.name.index()])
            }
        };
        PrivateInInterface {
            span: leak.span,
            private: (
                kind_word(decl(leak.private).kind),
                name(leak.private).to_owned(),
            ),
            user,
        }
    }
}

impl Report for PrivateInInterface {
    fn severity(&self) -> Severity {
        Severity::Error
    }

    fn message(&self, w: &mut dyn Write) -> fmt::Result {
        let (kind, name) = &self.private;
        write!(
            w,
            "private {kind} `{name}` in the public interface of {}",
            self.user
        )
    }

    fn span(&self) -> Span {
        self.span
    }

    fn notes(&self) -> Vec<(NoteKind, String)> {
        let (_, name) = &self.private;
        vec![(NoteKind::Help, format!("declare `{name}` with `pub`"))]
    }
}
