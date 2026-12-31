#![deny(warnings)]
//! Embeddable compiler, runtime, and extension API for the Do language.
//!
//! This crate re-exports the public embedding surface across four modules:
//!
//! - [`compile`] — source compilation, diagnostics, and static type checking.
//! - [`runtime`] — VM setup, value views, strands, native objects, and byte I/O.
//! - [`extension`](mod@extension) — registering native modules and types with a VM.
//! - [`resource`] — embedding static resources alongside native modules.

extern crate self as dolang;

/// Compiler interface.
pub mod compile;
/// Native extension registration.
pub mod extension;
/// Embedded static resources.
pub mod resource;
/// Runtime interface.
pub mod runtime;
