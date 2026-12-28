//! Elaboration of the checked units' declarations into the type database.
//!
//! Collection copies each unit's declaration surface out of its syntax tree (see
//! [`surface`]), and the passes after it read only that and the common tables. Only
//! lowering reads syntax trees again, for the bodies it lowers.

mod alias;
mod capture;
mod carried;
mod collect;
mod diag;
mod exhaustive;
mod families;
mod ids;
mod install;
mod interface;
mod judge;
mod kind;
mod link;
mod overloads;
mod overrides;
mod populate;
pub(crate) mod quote;
mod recursion;
mod settled;
pub(crate) mod sig;
mod specialize;
pub(crate) mod surface;
mod tables;
mod variance;
mod wellformed;

use diag::{AccessorChannel, MissingExport, declared_here, under_alternative};
use tables::solver;

pub(crate) use super::report::{Diag, UnitDiag};
pub(crate) use alias::aliases;
pub(crate) use capture::captures;
pub(crate) use carried::carried;
pub(crate) use collect::{Export, Link, Module, Value, collect};
pub(crate) use exhaustive::exhaustive;
pub(crate) use families::families;
pub(crate) use install::install;
pub(crate) use judge::Scoped;
pub(crate) use kind::{Fill, kinds};
pub(crate) use link::link;
pub(crate) use overloads::overloads;
pub(crate) use overrides::overrides;
pub(crate) use populate::populate;
pub(crate) use recursion::recursion;
pub(crate) use settled::settled_members;
pub(crate) use sig::signatures;
pub(crate) use specialize::specialize;
pub(crate) use tables::{
    Ambient, Bases, BinderRef, Decl, DeclAst, DeclNode, Designated, Facts, Head, Header, KindOf,
    Linked, Located, LocatedBinder, LocatedParam, Nominations, PLACEHOLDERS, ParamTy, Referent,
    RestSlot, Role, Shard, Sig, SigHeader, Site, Slot, Tables, Target, UnitFacts, UnitInfo,
    Written, WrittenBinder, local, primary_method, site_group,
};
pub(crate) use variance::variances;
pub(crate) use wellformed::{Unresolved, wellformed};
