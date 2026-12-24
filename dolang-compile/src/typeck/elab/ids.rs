//! Rebase the IDs a shard holds from local numbering (unit 0, declarations, sites
//! and links from 0) to where the shard is linked. Strings and modules stay its own.

use super::{
    BinderRef, Decl, DeclNode, Export, Link, Referent, Role, Shard, Site, Target, Value, local,
    surface::{
        Decorator, LinkId, Member, Param, Signature, SiteId, Super, TypeExpr, TypeKey, TypeParam,
    },
};
use crate::typeck::r#type::{DeclId, UnitId};

/// Moves a shard's local unit, declarations, sites and links to where it is
/// linked. Strings and modules stay its own.
pub(crate) struct Rebase {
    pub(crate) unit: UnitId,
    /// The first declaration of the unit
    pub(crate) decls: usize,
    /// The first site of the unit
    pub(crate) sites: usize,
    /// The first link of the unit
    pub(crate) links: usize,
}

impl Rebase {
    /// Rebase every ID collection fills the shard with. What linking fills is
    /// empty until then.
    pub(crate) fn shard(&self, shard: &mut Shard<'_>) {
        for decl in &mut shard.decls {
            self.decl(decl);
        }
        for site in &mut shard.sites {
            self.site(site);
        }
        for link in &mut shard.links {
            self.link(link);
        }
        for written in shard.refs.values_mut() {
            self.link_id(&mut written.link);
        }
        for export in &mut shard.exports {
            self.export(export);
        }
        for value in &mut shard.values {
            self.value(value);
        }
    }

    fn unit(&self, unit: &mut UnitId) {
        debug_assert_eq!(*unit, local(), "a shard refers to its own unit");
        *unit = self.unit;
    }

    fn decl_id(&self, decl: &mut DeclId) {
        *decl = DeclId::from_index(self.decls + decl.index());
    }

    fn site_id(&self, site: &mut SiteId) {
        *site = SiteId::from_index(self.sites + site.index());
    }

    fn link_id(&self, link: &mut LinkId) {
        *link = LinkId::from_index(self.links + link.index());
    }

    fn binder_ref(&self, binder: &mut BinderRef) {
        self.decl_id(&mut binder.decl);
    }

    fn decl(&self, decl: &mut Decl<'_>) {
        self.unit(&mut decl.unit);
        if let Some(surface) = &mut decl.surface {
            self.decl_node(surface);
        }
        if let Some((outer, _)) = &mut decl.outer {
            self.decl_id(outer);
        }
    }

    fn decl_node(&self, node: &mut DeclNode) {
        match node {
            DeclNode::Class(class) => {
                for binder in &mut class.binders {
                    self.binder(binder);
                }
                for super_ref in &mut class.supers {
                    self.super_ref(super_ref);
                }
                for member in &mut class.members {
                    self.member(member);
                }
                for decorator in &mut class.decorators {
                    self.decorator(decorator);
                }
            }
            DeclNode::Alias(alias) => {
                for binder in &mut alias.binders {
                    self.binder(binder);
                }
                if let Some(body) = &mut alias.body {
                    self.site_id(body);
                }
            }
            DeclNode::Family(family) => {
                for binder in &mut family.binders {
                    self.binder(binder);
                }
                for case in &mut family.cases {
                    self.decl_id(&mut case.quantifier);
                    self.site_id(&mut case.body);
                    if let Some(result) = &mut case.result {
                        self.site_id(result);
                    }
                }
            }
            DeclNode::Defs(defs) => {
                for def in defs {
                    for binder in &mut def.binders {
                        self.binder(binder);
                    }
                    self.signature(&mut def.sig);
                }
            }
            DeclNode::Methods(methods) => {
                for method in methods {
                    for binder in &mut method.binders {
                        self.binder(binder);
                    }
                    self.signature(&mut method.sig);
                    for decorator in &mut method.decorators {
                        self.decorator(decorator);
                    }
                }
            }
            DeclNode::Closure(closure) => {
                for binder in &mut closure.binders {
                    self.binder(binder);
                }
                self.signature(&mut closure.sig);
            }
            DeclNode::Quantifier(quantifier) => {
                for binder in &mut quantifier.binders {
                    self.binder(binder);
                }
            }
        }
    }

    fn binder(&self, binder: &mut super::surface::Binder) {
        if let Some(bound) = &mut binder.bound {
            self.site_id(bound);
        }
        if let Some(default) = &mut binder.default {
            self.site_id(default);
        }
    }

    fn signature(&self, sig: &mut Signature) {
        for param in &mut sig.params {
            self.param(param);
        }
        if let Some(input) = &mut sig.input {
            self.site_id(input);
        }
        if let Some(output) = &mut sig.output {
            self.site_id(output);
        }
        if let Some(ret) = &mut sig.ret {
            self.site_id(ret);
        }
    }

    fn param(&self, param: &mut Param) {
        if let Some(annot) = &mut param.annot {
            self.site_id(annot);
        }
    }

    fn super_ref(&self, super_ref: &mut Super) {
        if let Some(link) = &mut super_ref.head.link {
            self.link_id(link);
        }
        for arg in &mut super_ref.args {
            self.type_param(arg);
        }
    }

    fn decorator(&self, decorator: &mut Decorator) {
        if let Decorator::Ident(head) | Decorator::Call(head, _) = decorator
            && let Some(link) = &mut head.link
        {
            self.link_id(link);
        }
    }

    fn member(&self, member: &mut Member) {
        match member {
            Member::Field(field) => {
                if let Some(annot) = &mut field.annot {
                    self.site_id(annot);
                }
            }
            Member::Method { decl, .. } => self.decl_id(decl),
        }
    }

    fn site(&self, site: &mut Site) {
        self.unit(&mut site.unit);
        self.type_expr(&mut site.ty);
        match &mut site.role {
            Role::Bound(binder) | Role::Default(binder) => self.binder_ref(binder),
            Role::Alias(decl) | Role::CaseBody(decl) | Role::CaseResult(decl) => self.decl_id(decl),
            Role::Type | Role::Cast | Role::Rest | Role::Pattern => {}
        }
        if let Some((ambient, _)) = &mut site.ambient {
            self.decl_id(ambient);
        }
        if let Some((owner, _)) = &mut site.owner {
            self.decl_id(owner);
        }
    }

    fn type_expr(&self, ty: &mut TypeExpr) {
        match ty {
            TypeExpr::Name(head) => {
                if let Some(link) = &mut head.link {
                    self.link_id(link);
                }
            }
            TypeExpr::Const { .. } | TypeExpr::Error { .. } => {}
            TypeExpr::App { base, args, .. } => {
                self.type_expr(base);
                for arg in args {
                    self.type_param(arg);
                }
            }
            TypeExpr::Schema { params, .. }
            | TypeExpr::Tuple { params, .. }
            | TypeExpr::Pack { params, .. } => {
                for param in params {
                    self.type_param(param);
                }
            }
            TypeExpr::Group { ty, .. } => self.type_expr(ty),
            TypeExpr::Union { members, .. } => {
                for member in members {
                    self.type_expr(member);
                }
            }
            TypeExpr::Func {
                params,
                input,
                output,
                ret,
                ..
            } => {
                for param in params {
                    self.type_param(param);
                }
                if let Some(input) = input {
                    self.type_expr(input);
                }
                if let Some(output) = output {
                    self.type_expr(output);
                }
                self.type_expr(ret);
            }
            TypeExpr::Quantified { decl, func, .. } => {
                self.decl_id(decl);
                self.type_expr(func);
            }
        }
    }

    fn type_param(&self, param: &mut TypeParam) {
        match param {
            TypeParam::Pos { ty, .. } | TypeParam::AnyKey(_, Some(ty)) => self.type_expr(ty),
            TypeParam::Key { key, ty, .. } => {
                if let TypeKey::Type(key) = key {
                    self.type_expr(key);
                }
                self.type_expr(ty);
            }
            TypeParam::AnyPos(_) | TypeParam::AnyKey(_, None) | TypeParam::Open(_) => {}
        }
    }

    fn target(&self, target: &mut Target) {
        match target {
            Target::Local(referent) => self.referent(referent),
            Target::Import { .. } | Target::Module(_) => {}
        }
    }

    fn link(&self, link: &mut Link) {
        self.unit(&mut link.unit);
        self.target(&mut link.base);
    }

    fn export(&self, export: &mut Export) {
        self.target(&mut export.target);
    }

    fn value(&self, value: &mut Value) {
        if let Some(annot) = &mut value.annot {
            self.site_id(annot);
        }
    }

    fn referent(&self, referent: &mut Referent) {
        match referent {
            Referent::Decl(decl) => self.decl_id(decl),
            Referent::Binder(binder) => self.binder_ref(binder),
            Referent::Module(unit) => self.unit(unit),
            Referent::Value(span) => self.unit(&mut span.unit),
            Referent::Error => {}
        }
    }
}
