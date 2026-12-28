use std::path::Path;

use rustc_hash::FxHashMap;

use super::{Carried, solve};
use crate::{
    Config, Mode, Unit,
    typeck::{
        Check,
        elab::{BinderRef, Tables},
        types::{DeclKind, Variance},
    },
};

const STD: &str = r#"
pub @let Phantom[...Ts] = ...
pub @let Carried[...Ts] = ...
pub @let MutCarried[...Ts] = ...
pub def unsealed cls => cls
pub class Int
#[unsealed]
pub class Tuple[*Ts]
  field entries @ Carried[...Ts]
#[unsealed]
pub class Pack[...Ts]
  field entries @ Carried[...Ts]
#[unsealed]
pub class BaseDict[S @ {**}]
  field entries @ MutCarried[...S]
#[unsealed]
pub class Dict[S @ {**}]: BaseDict[S]
"#;

fn compile<'a>(source: &'a str, name: &'a str) -> Unit<'a> {
    let mut config = Config::new();
    config
        .typecheck(true)
        .mode(Mode::Module { name: name.into() });
    let unit = config.unit(Path::new(name), source);
    let diags: Vec<_> = unit
        .diagnostics()
        .map(|d| d.message().to_string())
        .collect();
    assert!(!unit.failed, "fixture `{name}` failed to parse: {diags:?}");
    unit
}

fn check(source: &str) -> Tables<'static> {
    let std_unit = Box::leak(Box::new(compile(STD, "std")));
    let src: &'static str = Box::leak(source.to_owned().into_boxed_str());
    let m_unit = Box::leak(Box::new(compile(src, "m")));
    let mut check = Check::new();
    let std_id = check.unit(std_unit).unwrap();
    let m_id = check.unit(m_unit).unwrap();
    let _ = std_id;
    let (checked, tables) = check.run_tables();
    let diags: Vec<_> = checked
        .diagnostics()
        .map(|d| d.message().to_string())
        .filter(|m| !m.contains("which the checker requires"))
        .collect();
    assert!(diags.is_empty(), "unexpected diagnostics: {diags:?}");
    let _ = m_id;
    tables
}

fn carried_of(tables: &Tables<'_>, class_name: &str, slot: usize) -> Carried {
    for decl in tables.decl_ids() {
        let d = tables.decl(decl);
        if d.kind == DeclKind::Class && d.name.is_some_and(|n| tables.name(d.unit, n) == class_name)
        {
            return tables.carried(BinderRef { decl, sig: 0, slot });
        }
    }
    panic!("class `{class_name}` not found");
}

fn variance_of(tables: &Tables<'_>, class_name: &str, slot: usize) -> Variance {
    for decl in tables.decl_ids() {
        let d = tables.decl(decl);
        if d.kind == DeclKind::Class && d.name.is_some_and(|n| tables.name(d.unit, n) == class_name)
        {
            return tables
                .variance(BinderRef { decl, sig: 0, slot })
                .expect("binder has variance");
        }
    }
    panic!("class `{class_name}` not found");
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn lattice_operations() {
    for c in [Carried::None, Carried::Immutable, Carried::Mutable] {
        assert_eq!(Carried::None.join(c), c);
        assert_eq!(c.join(Carried::None), c);
        assert_eq!(Carried::None.then(c), Carried::None);
        assert_eq!(c.then(Carried::None), Carried::None);
    }
    assert_eq!(Carried::Immutable.join(Carried::Mutable), Carried::Mutable);
    assert_eq!(Carried::Mutable.join(Carried::Immutable), Carried::Mutable);
    assert_eq!(
        Carried::Immutable.then(Carried::Immutable),
        Carried::Immutable
    );
    assert_eq!(Carried::Mutable.then(Carried::Immutable), Carried::Mutable);
    assert_eq!(Carried::Immutable.then(Carried::Mutable), Carried::Mutable);
    assert_eq!(Carried::Mutable.then(Carried::Mutable), Carried::Mutable);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn least_fixed_point_cycles() {
    // Self-cycle without a base witness stays None
    let solved = solve(&[], &[(0u32, Carried::Mutable, 0u32)], FxHashMap::default());
    assert_eq!(
        solved.get(&0).copied().unwrap_or(Carried::None),
        Carried::None
    );

    // Immutable base + mutable self-cycle becomes Mutable
    let solved = solve(
        &[(0u32, Carried::Immutable)],
        &[(0u32, Carried::Mutable, 0u32)],
        FxHashMap::default(),
    );
    assert_eq!(solved[&0], Carried::Mutable);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn fields_and_phantoms() {
    let tables = check(
        r#"
import std:
  - @Phantom
  - @Carried
  - @MutCarried
  - Int

pub class PrivBox[T]
  field x @ T = ...

pub class PubBox[T]
  pub field x @ T = ...

pub class PhantomBox[T]
  field x @ Phantom[T]

pub class ImmBox[T]
  field x @ Carried[T]

pub class MutBox[T]
  field x @ MutCarried[T]

pub class ImmSchema[S @ {**}]
  field entries @ Carried[...S]

pub class MutSchema[S @ {**}]
  field entries @ MutCarried[...S]

pub class ContraCarried[T]
  field x @ Carried[T]
  pub def take self _v @ T -> nil
    nil
"#,
    );

    assert_eq!(carried_of(&tables, "PrivBox", 0), Carried::Mutable);
    assert_eq!(carried_of(&tables, "PubBox", 0), Carried::None);
    assert_eq!(carried_of(&tables, "PhantomBox", 0), Carried::None);
    assert_eq!(carried_of(&tables, "ImmBox", 0), Carried::Immutable);
    assert_eq!(carried_of(&tables, "MutBox", 0), Carried::Mutable);
    assert_eq!(carried_of(&tables, "ImmSchema", 0), Carried::Immutable);
    assert_eq!(carried_of(&tables, "MutSchema", 0), Carried::Mutable);
    // Carried does not affect variance: ContraCarried remains contravariant
    assert_eq!(carried_of(&tables, "ContraCarried", 0), Carried::Immutable);
    assert_eq!(
        variance_of(&tables, "ContraCarried", 0),
        Variance::Contravariant
    );
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn propagation_and_negatives() {
    let tables = check(
        r#"
import std:
  - @Carried
  - @MutCarried
  - Int
  - Tuple
  - BaseDict
  - Dict

pub class SubTuple[*Ts]: Tuple[...Ts]
pub class SubDict[S @ {**}]: BaseDict[S]

pub class WrapTuple[*Ts]
  field t @ Tuple[...Ts] = ...

pub class WrapDict[S @ {**}]
  field d @ Dict[S] = ...

pub class PairField[T]
  field p @ (T, Int) = ...

pub class OptTupleField[T]
  field p @ (?T, Int) = ...

pub @let AliasDict[S @ {**}] = Dict[S]
pub class ViaAlias[S @ {**}]
  field d @ AliasDict[S] = ...

pub class CycleOnly[T]
  field next @ CycleOnly[T] = ...

pub class UnionField[T]
  field x @ (T | nil) = ...

pub class NestedWrap[T]
  field x @ WrapDict[{a: T}] = ...

pub @class Proto[T]
  pub def get self -> T
"#,
    );

    assert_eq!(carried_of(&tables, "Tuple", 0), Carried::Immutable);
    assert_eq!(carried_of(&tables, "BaseDict", 0), Carried::Mutable);
    assert_eq!(carried_of(&tables, "Dict", 0), Carried::Mutable);
    assert_eq!(carried_of(&tables, "SubTuple", 0), Carried::Immutable);
    assert_eq!(carried_of(&tables, "SubDict", 0), Carried::Mutable);
    // Mutable field holding an immutable Tuple carries mutably
    assert_eq!(carried_of(&tables, "WrapTuple", 0), Carried::Mutable);
    assert_eq!(carried_of(&tables, "WrapDict", 0), Carried::Mutable);
    assert_eq!(carried_of(&tables, "PairField", 0), Carried::Mutable);
    assert_eq!(carried_of(&tables, "OptTupleField", 0), Carried::None);
    assert_eq!(carried_of(&tables, "ViaAlias", 0), Carried::Mutable);
    assert_eq!(carried_of(&tables, "CycleOnly", 0), Carried::None);
    assert_eq!(carried_of(&tables, "UnionField", 0), Carried::None);
    assert_eq!(carried_of(&tables, "NestedWrap", 0), Carried::None);
}
