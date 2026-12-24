//! Canonical structures and allocated source declarations.
//!
//! IDs belong to one database; they must not be mixed between databases. A fork
//! of a shared database (see [`Database::fork`]) reads its base's IDs as its
//! own, but the IDs it issues are its alone. [`Database::copier`] copies types
//! between databases. Equality
//! is structural, not a subtype judgment. In particular, equal open types can
//! mean different things in different environments. Declaration references retain
//! source identity and are leaves of structural traversal.
//!
//! Each nonempty quantifier introduces one group. Its entire group is in scope
//! in its bounds, defaults, and body. A mapping's pattern is in a group of its
//! own, of an item of each pack. A bound reference counts groups outward, then
//! selects a slot in declaration order. Declarations' binder metadata is
//! parallel to the outer structural group, never a second quantifier.
//!
//! A source declaration is closed: its outer group is one flat group of the outer
//! binders it captures (lifted), then its written binders, then its implicit ambient
//! binders. Where each slot came from is metadata only.
//!
//! A rigid stands for a binder of a declaration while it is checked. Rigids are
//! closed and interned like any type, but never appear in a declaration.
//!
//! Solver variables, skolems, and flow state do not belong here. `Unknown` is the
//! dynamic type an omitted `def` annotation stands for, and what an erroneous site
//! is interned as; it is not a marker of either. It has a schema-kinded twin.
//! Consumers interpret free references through their own environments.
//! Invalid construction, lifecycle misuse, and representation overflow panic.
//! Source complexity limits must be enforced before constructing these structures.
//! Exposure returns definitions in their defining environment: a consumer must
//! preserve that environment when instantiating or substituting an open type.

mod copy;
mod data;
mod db;
mod disjoint;
mod normalize;
mod query;
mod render;
mod subst;
#[cfg(test)]
mod tests;
mod trivial;

pub(crate) use copy::{Copier, Copies};
pub(crate) use data::*;
pub(crate) use db::{Database, Settled, SettledMember, Shared};
pub(crate) use disjoint::NoAncestor;
pub use render::Style;
pub(crate) use render::{Collection, Labels, Names, Shown};
