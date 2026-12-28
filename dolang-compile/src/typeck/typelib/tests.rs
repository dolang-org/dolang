use std::{borrow::Cow, collections::BTreeMap, path::Path};

use super::{FileHeader, HEADER, Invalid, Library, types, wire};
use crate::{
    Config, ErrorKind, Mode, Unit,
    typeck::{
        Check, Typelib, UnitId,
        elab::{
            BinderRef, Header, Referent, Shard, Tables, Target, UnitFacts,
            surface::{Name, ParamKind, StrId},
        },
        report::resolve_span,
        types::{Carried, DeclKind, Variance},
    },
};

/// Write a unit's typelib from a check of it with an empty module of each name in
/// `imports`, and of `std`, which the prelude imports.
fn write(unit: &Unit<'_>, imports: &[&str]) -> Result<Vec<u8>, crate::Error> {
    let imported: Vec<_> = imports
        .iter()
        .chain(["std"].iter().filter(|_| !imports.contains(&"std")))
        .map(|&name| compile("", Mode::Module { name: name.into() }))
        .collect();
    let mut builder = Check::new();
    builder.typelibs(true);
    let id = builder.unit(unit)?;
    for module in &imported {
        builder.unit(module)?;
    }
    let mut bytes = Vec::new();
    builder.run().typelib(id, &mut bytes)?;
    Ok(bytes)
}

/// A typelib's content as written
fn content(bytes: &[u8]) -> wire::Content<&str> {
    let (_, rest): (FileHeader, _) = postcard::take_from_bytes(bytes).unwrap();
    postcard::from_bytes(rest).unwrap()
}

/// The bytes of a typelib's content
fn serialize(content: &wire::Content<&str>) -> Vec<u8> {
    let out = postcard::to_stdvec(&HEADER).unwrap();
    postcard::to_extend(content, out).unwrap()
}

/// Read what a typelib holds.
fn read(bytes: &[u8]) -> Result<Library<'_>, Invalid> {
    super::read(bytes)
}

const MODULE: &str = "
pub class Box[T]
  pub field value @ T

  def (init) self value @ T
    self.value = value

  pub def get self -> T
    self.value

pub @class Shape
  pub def area self -> Int

pub @let Pair[T @ Int = Int] = Tuple[T, T]

pub class Many[*Ts, **Ks]
pub @let Items = Many[Int, *Str, ?Int, *, **Int, ?key: Int, *(Str): Int, :Int, **, ...{*Int}]

@def double x@Int -> Int
@def double x@Str -> Str
pub def double x
  let twice = do |y| y + y
  @let Local = Int
  twice $x

pub def first[T] items @ Array[T] :key @ Str = \"a\" *rest @ Int -> T
  items[0]

pub @let Ident = (@[T @ Value = Int] (T) -> T)
pub def apply f @ Ident x @ Int -> Int
  f $x
pub def nest f @ (@[U] (U, (@[V] (V) -> V)) -> U) -> Int
  1

pub let limit @ Int = 1
pub let loose = 2
";

const SCRIPT: &str = "
import lib:
  - Box
  - double
  - first
  - @Pair
  - @Shape
  - limit
  - loose
  - apply
  - nest
let b @ Box[Int] = Box 1
apply $first 1
apply $double 1
let p @ Pair[Int] = (1, 2)
let s @ Shape = nil
double 2
first [1]
let l @ Str = limit
let m @ Str = loose
";

fn compile<'a>(source: &'a str, mode: Mode<'a>) -> Unit<'a> {
    let mut config = Config::new();
    config.typecheck(true).mode(mode);
    let unit = config.unit(Path::new("lib.dol"), source);
    let diags: Vec<_> = unit
        .diagnostics()
        .map(|diag| diag.message().to_string())
        .collect();
    assert!(!unit.failed, "the fixture doesn't compile: {diags:?}");
    unit
}

fn typelib() -> Vec<u8> {
    write(&compile(MODULE, Mode::Module { name: "lib".into() }), &[]).unwrap()
}

/// Check the script against a typelib, returning the script's diagnostics.
fn check(typelib: &[u8]) -> Result<Vec<String>, crate::Error> {
    check_with(&Typelib::read(typelib)?, &[])
}

/// Check the script against a typelib that is read, with `others`, returning the
/// script's diagnostics.
fn check_with(typelib: &Typelib<'_>, others: &[&Unit<'_>]) -> Result<Vec<String>, crate::Error> {
    let script = compile(SCRIPT, Mode::Script);
    let mut builder = Check::new();
    builder.typelib(typelib)?;
    for other in others {
        builder.unit(other)?;
    }
    let script = builder.unit(&script).unwrap();
    let check = builder.run();
    check.smoke();
    Ok(check
        .diagnostics()
        .filter(|diag| diag.span().unit() == Some(script))
        .map(|diag| diag.message().to_string())
        .collect())
}

/// A typelib read to own what it holds checks as one borrowing its bytes does,
/// without them
#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn owned_outlives_bytes() {
    let bytes = typelib();
    let expected = check(&bytes).unwrap();
    assert!(!expected.is_empty());
    let owned = Typelib::read_owned(&bytes).unwrap();
    drop(bytes);
    assert_eq!(owned.module(), "lib");
    assert_eq!(check_with(&owned, &[]).unwrap(), expected);
}

/// A typelib lent to checks that number its declarations from different bases
/// checks the same in each, and is lent to both at once
#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn lent_at_any_base() {
    let bytes = typelib();
    let typelib = Typelib::read_owned(&bytes).unwrap();
    let expected = check(&bytes).unwrap();
    // Modules are linked by name, so these come before `lib`
    let before = "pub class A[T]\n  pub def get self -> T\n    nil\npub @let B[U] = A[U]\n";
    let a = compile(before, Mode::Module { name: "a".into() });
    let b = compile(before, Mode::Module { name: "b".into() });
    let script = compile(SCRIPT, Mode::Script);
    let mut first = Check::new();
    let lib = first.typelib(&typelib).unwrap();
    first.unit(&script).unwrap();
    let mut second = Check::new();
    second.unit(&a).unwrap();
    second.unit(&b).unwrap();
    let moved = second.typelib(&typelib).unwrap();
    second.unit(&script).unwrap();
    let (_, first) = first.run_tables();
    let (_, second) = second.run_tables();
    assert_eq!(first.base(lib).decls, 0);
    assert!(second.base(moved).decls > 0);
    // What the typelib records reads the same wherever its declarations are
    assert_eq!(variances(&first, lib), variances(&second, moved));
    assert_eq!(lifts(&first, lib), lifts(&second, moved));
    assert!(!variances(&first, lib).is_empty());
    assert_eq!(check_with(&typelib, &[&a, &b]).unwrap(), expected);
    assert_eq!(check_with(&typelib, &[]).unwrap(), expected);
}

/// The binder group of each of a unit's named declarations: each binder's
/// declaration's name, signature and slot
fn lifts(tables: &Tables<'_>, unit: UnitId) -> BTreeMap<String, Vec<(String, usize, usize)>> {
    let name = |decl| {
        let text = tables.decl(decl).name.map(|name| name.text);
        text.map_or("", |text| &*tables.shard(unit).strings[text.index()])
    };
    (tables.unit_decl_ids(unit))
        .filter_map(|decl| {
            let group = (tables.group((decl, 0))?.iter())
                .map(|binder| (name(binder.decl).to_owned(), binder.sig, binder.slot))
                .collect();
            Some((name(decl).to_owned(), group))
        })
        .collect()
}

/// The typelib a check gives back without its bytes checks as its bytes do
#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn owned_from_check() {
    let module = compile(MODULE, Mode::Module { name: "lib".into() });
    let std = compile("", Mode::Module { name: "std".into() });
    let mut builder = Check::new();
    builder.typelibs(true);
    let id = builder.unit(&module).unwrap();
    builder.unit(&std).unwrap();
    let checked = builder.run();
    let owned = checked.typelib_owned(id).unwrap();
    let mut bytes = Vec::new();
    checked.typelib(id, &mut bytes).unwrap();
    assert_eq!(bytes, typelib());
    drop(checked);
    assert_eq!(check_with(&owned, &[]).unwrap(), check(&bytes).unwrap());
}

/// A header as text, its names read from its unit's strings
fn header_text(header: &Header, strings: &[Cow<'_, str>]) -> String {
    let text = |id: StrId| &*strings[id.index()];
    let mut out = format!("primary {:?}\n", header.primary);
    for sig in &header.sigs {
        for (slot, binder) in sig.binders.iter().enumerate() {
            let located = sig.located.binders.get(slot);
            out += &format!(
                "  binder {:?} {} bound {} default {} at {located:?}\n",
                binder.kind,
                text(binder.name),
                binder.bound,
                binder.default
            );
        }
        for param in &sig.located.params {
            let kind = match param.kind {
                ParamKind::Key { key } => format!("key {} {:?}", text(key.text), key.span),
                ref kind => format!("{kind:?}"),
            };
            let name = param.name.map(|name| (text(name.text), name.span));
            out += &format!("  param {kind} {name:?} annot {:?}\n", param.annot);
        }
        let located = &sig.located;
        out += &format!(
            "  channels {:?} {:?} ret {:?}\n",
            located.input, located.output, located.ret
        );
    }
    out
}

/// A declaration with source has the header its typelib records
#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn header_is_the_typelibs() {
    let source = "
pub class Box[T @ Value = Int, *Rest]
  pub def get[U @ T] self x@U :key@Str = \"a\" *rest@Int -> T
    nil
  @def pick self x@Int -> Int
  @def pick self x@Str -> Str
  pub def pick self x
    x

@def double x@Int -> Int
@def double x@Str -> Str
pub def double x
  x

pub def channels[T] first@T ...all <Iter[Int] >Sink[Str] -> T
  first

pub @let Pair[T] = Tuple[T, T]
";
    let unit = compile(source, Mode::Module { name: "lib".into() });
    let std = compile(
        "pub @class Int\npub @class Str\npub @class Value\npub @class Tuple[*T]\n\
         pub @class Iter[T]\npub @class Sink[T]\n",
        Mode::Module { name: "std".into() },
    );
    let mut builder = Check::new();
    builder.typelibs(true);
    let id = builder.unit(&unit).unwrap();
    builder.unit(&std).unwrap();
    let (check, tables) = builder.run_tables();
    let mut bytes = Vec::new();
    check.typelib(id, &mut bytes).unwrap();
    let shard = &tables.shards[id.index()];
    let kept = tables.linked[id.index()].kept.as_ref().unwrap();
    let from_source: Vec<_> = (shard.decls.iter().enumerate())
        .filter(|&(index, decl)| {
            kept[index] && !matches!(decl.kind, DeclKind::Quantifier | DeclKind::Closure)
        })
        .map(|(_, decl)| header_text(&decl.header, &shard.strings))
        .collect();
    let library = read(&bytes).unwrap();
    let from_typelib: Vec<_> = (library.decls.iter())
        .map(|decl| header_text(&decl.header, &library.strings))
        .collect();
    assert!(from_source.len() >= 6, "{from_source:?}");
    assert!(from_source.iter().any(|header| header.contains("key key")));
    assert_eq!(from_typelib, from_source);
}

/// What a typelib is read as is a foreign declaration of each it writes, and
/// writing the same unit again gives the same bytes
#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn round_trip() {
    let bytes = typelib();
    let library = read(&bytes).unwrap();
    let shard = library.shard();
    assert!(
        (shard.decls.iter()).all(|decl| !decl.is_sourced()),
        "a typelib's declarations are installed as written"
    );
    let declared = &library.declared;
    assert_eq!(declared.decls.len(), shard.decls.len());
    assert_eq!(typelib(), bytes);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn type_before_its_children() {
    let bytes = typelib();
    let mut content = content(&bytes);
    content.types.reverse();
    assert!(matches!(
        wire::decode(content),
        Err("a type node is before its children")
    ));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn checks_against_typelib() {
    let script = compile(SCRIPT, Mode::Script);
    let module = compile(MODULE, Mode::Module { name: "lib".into() });
    let mut builder = Check::new();
    builder.unit(&module).unwrap();
    builder.unit(&script).unwrap();
    let from_source = builder.run();
    let script_unit =
        |diag: &&crate::diag::Diag| diag.span().unit().map(|unit| unit.index()) == Some(1);
    let expected: Vec<_> = from_source
        .diagnostics()
        .filter(script_unit)
        .map(|diag| diag.message().to_string())
        .collect();
    assert_eq!(check(&typelib()).unwrap(), expected);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn script_has_no_typelib() {
    let error = write(&compile(SCRIPT, Mode::Script), &["lib"]).unwrap_err();
    assert!(matches!(error.kind(), ErrorKind::NotModule));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn not_requested() {
    let module = compile(MODULE, Mode::Module { name: "lib".into() });
    let mut builder = Check::new();
    let id = builder.unit(&module).unwrap();
    let error = builder.run().typelib(id, &mut Vec::new()).unwrap_err();
    assert!(matches!(error.kind(), ErrorKind::NotRequested));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn checked_from_typelib() {
    let bytes = typelib();
    let typelib = Typelib::read(&bytes).unwrap();
    let mut builder = Check::new();
    builder.typelibs(true);
    let id = builder.typelib(&typelib).unwrap();
    let error = builder.run().typelib(id, &mut Vec::new()).unwrap_err();
    assert!(matches!(error.kind(), ErrorKind::NoSource));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn missing_import() {
    let lib = compile(MISSING, Mode::Module { name: "lib".into() });
    let error = write(&lib, &[]).unwrap_err();
    assert!(matches!(error.kind(), ErrorKind::MissingImport));
    assert_eq!(error.to_string(), "imported module `gone` was not checked");
}

/// The typelib is the same whatever else the check holds
#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn written_alone() {
    let lib = compile(
        "import dep\npub @let G = dep.Thing\n",
        Mode::Module { name: "lib".into() },
    );
    let dep = compile("pub @class Thing\n", Mode::Module { name: "dep".into() });
    let script = compile(SCRIPT, Mode::Script);
    let mut builder = Check::new();
    builder.typelibs(true);
    builder.unit(&script).unwrap();
    builder.unit(&dep).unwrap();
    let std = compile("pub @class Int\n", Mode::Module { name: "std".into() });
    builder.unit(&std).unwrap();
    let id = builder.unit(&lib).unwrap();
    let mut bytes = Vec::new();
    builder.run().typelib(id, &mut bytes).unwrap();
    let empty = compile("", Mode::Module { name: "std".into() });
    assert_eq!(bytes, write_with(&lib, &[&dep, &empty]));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn duplicate_module() {
    let bytes = typelib();
    let typelib = Typelib::read(&bytes).unwrap();
    let module = compile(MODULE, Mode::Module { name: "lib".into() });
    let mut builder = Check::new();
    builder.unit(&module).unwrap();
    let error = builder.typelib(&typelib).unwrap_err();
    assert!(matches!(error.kind(), ErrorKind::DuplicateModule));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn describes_module() {
    let source = "
import json time uuid
import geometry:
  - @Point
pub @let When = time.Instant
pub def at p @ Point -> When
  let _id @ uuid.Uuid = nil
  nil
pub let unused @ json.Value = nil
";
    let bytes = write(
        &compile(source, Mode::Module { name: "lib".into() }),
        &["geometry", "json", "time", "uuid"],
    )
    .unwrap();
    let typelib = Typelib::read(&bytes).unwrap();
    assert_eq!(typelib.module(), "lib");
    assert_eq!(typelib.path(), Path::new("lib.dol"));
    // A module named only in a body is still needed
    let mut check = Check::new();
    let id = check.typelib(&typelib).unwrap();
    assert_eq!(
        check.depends(id),
        ["geometry", "json", "std", "time", "uuid"]
    );
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn bad_header() {
    let mut bytes = typelib();
    bytes[1] ^= 1;
    assert!(matches!(read(&bytes), Err(Invalid::Header)));
    assert!(matches!(read(b""), Err(Invalid::Header)));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn other_version() {
    let mut bytes = typelib();
    // The version follows the 8-byte magic
    bytes[8] += 1;
    assert!(matches!(read(&bytes), Err(Invalid::Version(_))));
    let error = check(&bytes).unwrap_err();
    assert!(matches!(error.kind(), ErrorKind::Typelib));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn truncated() {
    let bytes = typelib();
    for len in 0..bytes.len() {
        assert!(read(&bytes[..len]).is_err(), "truncated to {len} bytes");
    }
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn trailing() {
    let mut bytes = typelib();
    bytes.push(0);
    assert!(matches!(read(&bytes), Err(Invalid::Malformed(_))));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn exported_variables() {
    let bytes = typelib();
    let library = read(&bytes).unwrap();
    let shard = library.shard();
    let declared = &library.declared;
    let annotated = |name: &str| {
        let export = shard
            .exports
            .iter()
            .find(|export| shard.strings[export.name.index()] == name)
            .expect("the name is exported");
        let Target::Local(Referent::Value(value)) = export.target else {
            panic!("`{name}` is exported as a variable");
        };
        let index = (shard.values.iter())
            .position(|listed| listed.span == value.span)
            .expect("an exported variable is listed");
        declared.values[index].is_some()
    };
    assert!(annotated("limit"));
    assert!(!annotated("loose"));
    assert_eq!(shard.values.len(), 2);

    // A variable's type is one of the table's
    let mut corrupt = content(&bytes);
    let value = corrupt.values.iter_mut().find(|value| value.ty.is_some());
    value.unwrap().ty = Some(u32::MAX);
    assert!(matches!(
        read(&serialize(&corrupt)),
        Err(Invalid::Malformed("a type is out of range"))
    ));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn private_items() {
    let source = "
import std:
  - @Phantom

class Hidden

@let Inner = Int

pub class Open[T]
  field marker @ Phantom[T]
  field secret @ Hidden = ...
  pub field shown @ Int = 0

  def (init) self
    nil

  def helper self -> Hidden
    ...

  pub def get self -> Int
    ...

def private_def()
  ...
";
    let bytes = write(
        &compile(source, Mode::Module { name: "lib".into() }),
        &["std"],
    )
    .unwrap();
    let library = read(&bytes).unwrap();
    let shard = library.shard();
    let text = |name: Option<Name>| &*shard.strings[name.unwrap().text.index()];
    let decls: Vec<_> = shard.decls.iter().map(|decl| text(decl.name)).collect();
    // The special `(init)` stays whatever its visibility
    assert_eq!(decls, ["Open", "init", "get"]);
    let declared = &library.declared;
    let members: Vec<_> = (declared.decls[0][0].members.iter())
        .map(|(key, _)| &*shard.strings[key.name.index()])
        .collect();
    // An importer sees only the public members, whose variance the class records
    assert_eq!(members, ["shown", "init", "get"]);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn private_in_interface() {
    for private in [
        "class Private",
        "@class Private",
        "@let Private = ...",
        "@let Private = Int",
    ] {
        let source = format!("{private}\n\npub def f x @ Private\n  x\n");
        let unit = compile(&source, Mode::Module { name: "lib".into() });
        let error = write(&unit, &[]).unwrap_err();
        assert!(
            matches!(error.kind(), ErrorKind::NotExportable),
            "`{private}` is not exportable"
        );
    }
}

const MISSING: &str = "import gone
pub @let G = gone.Thing
";

/// A script that checks only if `G` is unknown
const RECOVERING: &str = "import lib:
  - @G
let _g @ G = 1
";

/// Check the units together, returning each diagnostic with the index of the unit
/// it is in, and its line and column.
fn located(units: &[&Unit<'_>], typelibs: &[&[u8]]) -> Vec<(usize, u32, u32, String)> {
    let typelibs: Vec<_> = typelibs
        .iter()
        .map(|bytes| Typelib::read(bytes).unwrap())
        .collect();
    let mut builder = Check::new();
    let mut ids = Vec::new();
    for typelib in &typelibs {
        ids.push(builder.typelib(typelib).unwrap());
    }
    for unit in units {
        ids.push(builder.unit(unit).unwrap());
    }
    let check = builder.run();
    check.smoke();
    check
        .diagnostics()
        .map(|diag| {
            let unit = ids.iter().position(|&id| diag.span().unit() == Some(id));
            let start = diag.span().span().start();
            (
                unit.expect("checker diagnostics name their unit"),
                start.line_number(),
                start.column_number(),
                diag.message().to_string(),
            )
        })
        .collect()
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn missing_module() {
    let lib = compile(MISSING, Mode::Module { name: "lib".into() });
    let script = compile(RECOVERING, Mode::Script);
    // At the import, from source or typelib; the script recovers
    let expected = [(0, 1, 8, "module `gone` not found".to_owned())];
    assert_eq!(located(&[&lib, &script], &[]), expected);
    let bytes = write(&lib, &["gone"]).unwrap();
    assert_eq!(located(&[&script], &[&bytes]), expected);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn missing_export_of_dependency() {
    let lib = compile(
        "import dep\npub @let G = dep.Thing\npub @let H = dep.Thing\n",
        Mode::Module { name: "lib".into() },
    );
    let bytes = with_thing(&lib, "pub @class Thing\n");
    // The dependency no longer exports what the typelib was written against
    let dep = compile("pub @class Other\n", Mode::Module { name: "dep".into() });
    let script = compile(RECOVERING, Mode::Script);
    // Once for the names sharing a link: from source at the first, and from the
    // typelib, which keeps no reference's span, at the import. The script recovers.
    let message = "module `dep` has no export `Thing`".to_owned();
    assert_eq!(
        located(&[&dep, &lib, &script], &[]),
        [(1, 2, 14, message.clone())]
    );
    assert_eq!(located(&[&dep, &script], &[&bytes]), [(0, 1, 8, message)]);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn locates_kept_spans() {
    // Kept spans after non-ASCII text and a tab on their line, and on later lines
    let source = "pub def f :key @ Str = \"é\tü\" *rest @ Int -> Int\n  1\n\
                  pub @let A[T] = Int # ü\npub @let B = Int\n";
    let unit = compile(source, Mode::Module { name: "lib".into() });
    let std = compile("", Mode::Module { name: "std".into() });
    let mut builder = Check::new();
    builder.typelibs(true);
    let id = builder.unit(&unit).unwrap();
    builder.unit(&std).unwrap();
    let (check, tables) = builder.run_tables();
    let mut bytes = Vec::new();
    check.typelib(id, &mut bytes).unwrap();
    let shard = &tables.shards[id.index()];
    let kept = tables.linked[id.index()].kept.as_ref().unwrap();
    let names = |decls: &mut dyn Iterator<Item = &crate::typeck::elab::Decl>| {
        decls
            .map(|decl| resolve_span(id, decl.name.unwrap().span).span())
            .collect::<Vec<_>>()
    };
    let from_source = names(
        &mut (shard.decls.iter().enumerate())
            .filter(|&(index, decl)| kept[index] && decl.name.is_some())
            .map(|(_, decl)| decl),
    );
    let read_library = read(&bytes).unwrap();
    let read_shard = read_library.shard();
    let from_typelib = names(&mut read_shard.decls.iter());
    assert_eq!(from_source.len(), 3);
    assert_eq!(from_typelib, from_source);
    let exports = |shard: &Shard<'_>| {
        let mut spans: Vec<_> = (shard.exports.iter()).map(|export| export.span).collect();
        spans.sort_unstable();
        spans
    };
    assert_eq!(exports(&read_shard), exports(shard));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn import_on_later_line() {
    let lib = compile(
        "# A dependency\n\nimport dep\npub @let G = dep.Thing\n",
        Mode::Module { name: "lib".into() },
    );
    let bytes = with_thing(&lib, "pub @class Thing\n");
    let dep = compile("pub @class Other\n", Mode::Module { name: "dep".into() });
    let script = compile(RECOVERING, Mode::Script);
    let message = "module `dep` has no export `Thing`".to_owned();
    assert_eq!(located(&[&dep, &script], &[&bytes]), [(0, 3, 8, message)]);
}

/// Write `lib` against a `dep` of `source` and a `std` declaring `Int`
fn with_thing(lib: &Unit<'_>, source: &str) -> Vec<u8> {
    let dep = compile(source, Mode::Module { name: "dep".into() });
    let std = compile("pub @class Int\n", Mode::Module { name: "std".into() });
    write_with(lib, &[&dep, &std])
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn stale_application_at_import() {
    let lib = compile(
        "import dep\n\npub @let G = dep.Thing[Int]\n",
        Mode::Module { name: "lib".into() },
    );
    let bytes = with_thing(&lib, "pub @class Thing[T]\n");
    // The dependency's class no longer takes the argument the typelib applies
    let dep = compile("pub @class Thing\n", Mode::Module { name: "dep".into() });
    let std = compile("pub @class Int\n", Mode::Module { name: "std".into() });
    let script = compile(RECOVERING, Mode::Script);
    let message = "`dep.Thing` is not what this typelib was written against".to_owned();
    // The minimal `std` misses what the checker requires, which it reports too
    let mut found = located(&[&dep, &std, &script], &[&bytes]);
    found.retain(|&(unit, ..)| unit == 0);
    assert_eq!(found, [(0, 1, 8, message)]);
}

/// A `std` declaring `Phantom`, which variance counts
const PHANTOM_STD: &str = "pub @let Phantom[T] = ...\npub @class Int\n";

const VARIANT: &str = "
import std:
  - @Phantom

pub class Out[T]
  field marker @ Phantom[T]

pub class In[T]
  field sink @ T = ...

  pub def put self x @ T
    nil

pub class Hidden[T]
  field kept @ T = ...

  def helper self -> T
    ...

pub class Outer[T]
  pub def get self -> T
    ...

pub @let Fn[A, B] = (A -> B)

pub def apply[T] f @ (T -> nil)
  nil
";

/// The variance of each binder of a unit's declarations, and of each outer binder
/// they use, by the declaration's name, signature and slot
fn variances(
    tables: &Tables<'_>,
    unit: UnitId,
) -> BTreeMap<(String, usize, usize, bool), Variance> {
    let name = |decl| {
        let text = tables.decl(decl).name.map(|name| name.text);
        text.map_or("", |text| &*tables.shard(unit).strings[text.index()])
    };
    let mut found = BTreeMap::new();
    for decl in tables.unit_decl_ids(unit) {
        // A block's channel placeholders are never on a surface
        if tables.decl(decl).kind == DeclKind::Closure {
            continue;
        }
        for sig in 0..tables.sig_count(decl) {
            let mut slot = 0;
            while let Some(variance) = tables.variance(BinderRef { decl, sig, slot }) {
                found.insert((name(decl).to_owned(), sig, slot, false), variance);
                slot += 1;
            }
        }
    }
    let (facts, shift) = match &tables.facts[unit.index()] {
        UnitFacts::Own(facts) => (&facts.shared, 0),
        UnitFacts::Lent(library) => (&library.facts, tables.base(unit).decls),
    };
    for (&(decl, binder), &variance) in &facts.captured {
        let by = BinderRef {
            decl,
            sig: 0,
            slot: 0,
        };
        let (decl, binder) = (by.raised(shift).decl, binder.raised(shift));
        let key = (
            format!("{}.{}", name(binder.decl), name(decl)),
            binder.sig,
            binder.slot,
            true,
        );
        found.insert(key, variance);
    }
    found
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn variance_is_recorded() {
    let std = compile(PHANTOM_STD, Mode::Module { name: "std".into() });
    let lib = compile(VARIANT, Mode::Module { name: "lib".into() });
    let mut builder = Check::new();
    builder.typelibs(true);
    builder.unit(&std).unwrap();
    let id = builder.unit(&lib).unwrap();
    let (check, tables) = builder.run_tables();
    let mut bytes = Vec::new();
    check.typelib(id, &mut bytes).unwrap();
    let mut from_source = variances(&tables, id);

    let typelib = Typelib::read(&bytes).unwrap();
    let mut builder = Check::new();
    builder.unit(&std).unwrap();
    let id = builder.typelib(&typelib).unwrap();
    let (_, tables) = builder.run_tables();
    let from_typelib = variances(&tables, id);

    // The private method isn't written
    from_source.retain(|(name, ..), _| !name.ends_with("helper"));
    assert_eq!(from_typelib, from_source);
    let of = |name: &str, slot| from_typelib[&(name.to_owned(), 0, slot, false)];
    assert_eq!(of("Out", 0), Variance::Covariant);
    assert_eq!(of("In", 0), Variance::Contravariant);
    assert_eq!(of("Hidden", 0), Variance::Invariant);
    assert_eq!(of("Fn", 0), Variance::Contravariant);
    assert_eq!(of("Fn", 1), Variance::Covariant);
    assert_eq!(
        from_typelib[&("Outer.get".to_owned(), 0, 0, true)],
        Variance::Covariant
    );
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn carried_is_recorded() {
    let std = compile(
        "pub @let Carried[...Ts] = ...\npub @let MutCarried[...Ts] = ...\npub @let Phantom[...Ts] = ...\n",
        Mode::Module { name: "std".into() },
    );
    let lib = compile(
        r#"
import std:
  - @Carried
  - @MutCarried
  - @Phantom

#[unsealed]
pub class Imm[T]
  field entries @ Carried[T]

#[unsealed]
pub class Mut[T]
  field entries @ MutCarried[T]

#[unsealed]
pub class PrivField[T]
  field x @ T = ...

pub class NotCarried[T]
  field marker @ Phantom[T]
"#,
        Mode::Module { name: "lib".into() },
    );
    let user = compile(
        r#"
import lib:
  - Imm
  - Mut
  - PrivField
  - NotCarried

pub class SubImm[T]: Imm[T]
pub class SubMut[T]: Mut[T]
pub class WrapImm[T]
  field inner @ Imm[T] = ...
pub class WrapPriv[T]
  field inner @ PrivField[T] = ...
pub class WrapNot[T]
  field inner @ NotCarried[T] = ...
"#,
        Mode::Module {
            name: "user".into(),
        },
    );

    let mut builder = Check::new();
    builder.typelibs(true);
    builder.unit(&std).unwrap();
    let lib_id = builder.unit(&lib).unwrap();
    let (check, _) = builder.run_tables();
    let mut bytes = Vec::new();
    check.typelib(lib_id, &mut bytes).unwrap();

    let typelib = Typelib::read(&bytes).unwrap();
    let mut builder = Check::new();
    builder.unit(&std).unwrap();
    let lib_id = builder.typelib(&typelib).unwrap();
    let user_id = builder.unit(&user).unwrap();
    let (_, tables) = builder.run_tables();

    let carried_in = |unit: UnitId, class: &str| {
        for decl in tables.unit_decl_ids(unit) {
            let d = tables.decl(decl);
            if d.name
                .is_some_and(|n| &*tables.shard(unit).strings[n.text.index()] == class)
            {
                return tables.carried(BinderRef {
                    decl,
                    sig: 0,
                    slot: 0,
                });
            }
        }
        panic!("class `{class}` not found");
    };

    assert_eq!(carried_in(lib_id, "Imm"), Carried::Immutable);
    assert_eq!(carried_in(lib_id, "Mut"), Carried::Mutable);
    assert_eq!(carried_in(lib_id, "PrivField"), Carried::Mutable);
    assert_eq!(carried_in(lib_id, "NotCarried"), Carried::None);

    // Downstream unit propagates carriage from typelib classes
    assert_eq!(carried_in(user_id, "SubImm"), Carried::Immutable);
    assert_eq!(carried_in(user_id, "SubMut"), Carried::Mutable);
    assert_eq!(carried_in(user_id, "WrapImm"), Carried::Mutable);
    assert_eq!(carried_in(user_id, "WrapPriv"), Carried::Mutable);
    assert_eq!(carried_in(user_id, "WrapNot"), Carried::None);
}

/// A typelib's declarations are lifted as from source: a method over its class's
/// binders
#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn lifted_is_kept() {
    let std = compile(PHANTOM_STD, Mode::Module { name: "std".into() });
    let lib = compile(VARIANT, Mode::Module { name: "lib".into() });
    // Each declaration's name, and the slots of the binders it is lifted over
    let lifted = |tables: &Tables<'_>, unit: UnitId| {
        let name = |decl: crate::typeck::types::DeclId| {
            let text = tables.decl(decl).name.map(|name| name.text);
            text.map_or("", |text| &*tables.shard(unit).strings[text.index()])
        };
        let mut found = BTreeMap::new();
        for decl in tables.unit_decl_ids(unit) {
            if let Some(lifted) = tables.lifted(decl) {
                let slots: Vec<_> = lifted.iter().map(|binder| binder.slot).collect();
                found.insert(name(decl).to_owned(), slots);
            }
        }
        found
    };
    let mut builder = Check::new();
    builder.typelibs(true);
    builder.unit(&std).unwrap();
    let id = builder.unit(&lib).unwrap();
    let (check, tables) = builder.run_tables();
    let mut bytes = Vec::new();
    check.typelib(id, &mut bytes).unwrap();
    let mut from_source = lifted(&tables, id);

    let typelib = Typelib::read(&bytes).unwrap();
    let mut builder = Check::new();
    builder.unit(&std).unwrap();
    let id = builder.typelib(&typelib).unwrap();
    let (_, tables) = builder.run_tables();
    let from_typelib = lifted(&tables, id);

    // The private method and closures aren't written
    from_source.retain(|name, _| !name.is_empty() && name != "helper");
    assert_eq!(from_typelib, from_source);
    assert_eq!(from_typelib["get"], [0]);
}

const STRAND: &str = "pub @let PipeSender[I] = ...
pub @let PipeReceiver[I] = ...
";

const PROC: &str = "pub class Sender[T]
  pub def send self x @ T
    nil
pub class Receiver[T]
  pub def recv self -> T
    ...
";

const PIPES: [(&str, &str); 2] = [("proc", "Sender"), ("proc", "Receiver")];

/// Write the typelibs of `strand`, `proc` and modules depending on them or not,
/// with `PIPES` nominated
fn piped() -> [Vec<u8>; 4] {
    let units = [
        compile(
            STRAND,
            Mode::Module {
                name: "strand".into(),
            },
        ),
        compile(
            PROC,
            Mode::Module {
                name: "proc".into(),
            },
        ),
        compile(
            "import strand\npub @let P = strand.PipeSender[Int]\n",
            Mode::Module { name: "dep".into() },
        ),
        compile(
            "pub @let Q = Int\n",
            Mode::Module {
                name: "other".into(),
            },
        ),
    ];
    let std = compile("pub @class Int\n", Mode::Module { name: "std".into() });
    let mut builder = Check::new();
    builder.typelibs(true).pipes(PIPES[0], PIPES[1]);
    builder.unit(&std).unwrap();
    let ids: Vec<_> = units
        .iter()
        .map(|unit| builder.unit(unit).unwrap())
        .collect();
    let check = builder.run();
    let typelibs: Vec<_> = (ids.into_iter())
        .map(|id| {
            let mut bytes = Vec::new();
            check.typelib(id, &mut bytes).unwrap();
            bytes
        })
        .collect();
    typelibs.try_into().unwrap()
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn records_pipes() {
    let [strand, proc, dep, other] = piped();
    let nominations = |bytes: &[u8]| {
        let library = read(bytes).unwrap();
        let shard = library.shard();
        let text = |id: StrId| shard.strings[id.index()].to_string();
        (shard.nominations).map(|nominations| {
            nominations.map(|nominee| nominee.map(|(module, item)| (text(module), text(item))))
        })
    };
    let [sender, receiver] = PIPES.map(|(module, item)| Some((module.to_owned(), item.to_owned())));
    let expected = Some([sender, receiver, None, None]);
    assert_eq!(nominations(&strand), expected);
    assert_eq!(nominations(&dep), expected);
    assert_eq!(nominations(&proc), None);
    assert_eq!(nominations(&other), None);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn missing_follows_strand_to_its_nominees() {
    let [strand, proc, dep, other] = piped();
    let [strand, proc, dep, other] =
        [&strand, &proc, &dep, &other].map(|bytes| Typelib::read(bytes).unwrap());
    let std = compile("pub @class Int\n", Mode::Module { name: "std".into() });
    let mut check = Check::new();
    check.pipes(PIPES[0], PIPES[1]);
    let id = check.typelib(&dep).unwrap();
    assert_eq!(check.depends(id), ["std", "strand"]);
    assert_eq!(check.missing(), ["std", "strand"]);
    // The nominees' module is needed once `strand` is there
    let id = check.typelib(&strand).unwrap();
    assert_eq!(check.depends(id), ["proc", "std"]);
    assert_eq!(check.missing(), ["proc", "std"]);
    // A nominee's own module needs no nominee
    let id = check.typelib(&proc).unwrap();
    assert_eq!(check.depends(id), ["std"]);
    check.unit(&std).unwrap();
    assert!(check.missing().is_empty());
    let id = check.typelib(&other).unwrap();
    assert_eq!(check.depends(id), ["std"]);
    // Nominating `strand`'s own types needs no other module
    let unpiped = write(
        &compile(
            STRAND,
            Mode::Module {
                name: "strand".into(),
            },
        ),
        &[],
    )
    .unwrap();
    let mut check = Check::new();
    let unpiped = Typelib::read(&unpiped).unwrap();
    let id = check.typelib(&unpiped).unwrap();
    assert_eq!(check.depends(id), ["std"]);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn rejects_other_pipes() {
    let [strand, ..] = piped();
    let typelib = Typelib::read(&strand).unwrap();
    let error = Check::new().typelib(&typelib).unwrap_err();
    assert!(matches!(error.kind(), ErrorKind::Pipes));
    assert_eq!(
        error.to_string(),
        "typelib of `strand` was written with other nominated types"
    );
    let mut builder = Check::new();
    builder.pipes(PIPES[0], PIPES[1]);
    builder.typelib(&typelib).unwrap();
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
#[should_panic = "nominations are made before typelibs are added"]
fn pipes_before_typelibs() {
    let bytes = typelib();
    let typelib = Typelib::read(&bytes).unwrap();
    let mut builder = Check::new();
    builder.typelib(&typelib).unwrap();
    builder.pipes(PIPES[0], PIPES[1]);
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn records_scripts() {
    const STRAND: &str = "pub @let ScriptIn = ...
pub @let ScriptOut = ...
";
    const SHELL: &str = "pub @class Input
pub @class Output
";
    const SCRIPTS: [(&str, &str); 2] = [("shell", "Input"), ("shell", "Output")];
    let strand = compile(
        STRAND,
        Mode::Module {
            name: "strand".into(),
        },
    );
    let shell = compile(
        SHELL,
        Mode::Module {
            name: "shell".into(),
        },
    );
    let std = compile(
        "pub @class Int
",
        Mode::Module { name: "std".into() },
    );
    let mut builder = Check::new();
    builder.typelibs(true).scripts(SCRIPTS[0], SCRIPTS[1]);
    builder.unit(&std).unwrap();
    let id = builder.unit(&strand).unwrap();
    builder.unit(&shell).unwrap();
    // The script nominees' module is needed for `strand`
    assert_eq!(builder.depends(id), ["shell", "std"]);
    let check = builder.run();
    let mut bytes = Vec::new();
    check.typelib(id, &mut bytes).unwrap();
    let typelib = Typelib::read(&bytes).unwrap();
    // Only a check nominating the same script channels loads it
    let error = Check::new().typelib(&typelib).unwrap_err();
    assert!(matches!(error.kind(), ErrorKind::Pipes));
    let mut other = Check::new();
    other.scripts(SCRIPTS[1], SCRIPTS[0]);
    assert!(other.typelib(&typelib).is_err());
    let mut same = Check::new();
    same.scripts(SCRIPTS[0], SCRIPTS[1]);
    same.typelib(&typelib).unwrap();
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn recorded_nominee_not_found() {
    let [strand, ..] = piped();
    let typelib = Typelib::read(&strand).unwrap();
    let std = compile("pub @class Int\n", Mode::Module { name: "std".into() });
    let mut builder = Check::new();
    builder.pipes(PIPES[0], PIPES[1]);
    builder.unit(&std).unwrap();
    builder.typelib(&typelib).unwrap();
    // The minimal `std` misses what the checker requires, which it reports too
    let messages: Vec<_> = (builder.run().diagnostics())
        .map(|diag| diag.message().to_string())
        .filter(|message| message.ends_with("not found"))
        .collect();
    assert_eq!(
        messages,
        ["module `proc` not found", "module `proc` not found"]
    );
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn missing_nominee() {
    let strand = compile(
        STRAND,
        Mode::Module {
            name: "strand".into(),
        },
    );
    let other = compile(
        "pub @let Q = Int\n",
        Mode::Module {
            name: "other".into(),
        },
    );
    let std = compile("pub @class Int\n", Mode::Module { name: "std".into() });
    let mut builder = Check::new();
    builder.typelibs(true).pipes(PIPES[0], PIPES[1]);
    builder.unit(&std).unwrap();
    let ids = [
        builder.unit(&strand).unwrap(),
        builder.unit(&other).unwrap(),
    ];
    let check = builder.run();
    let error = check.typelib(ids[0], &mut Vec::new()).unwrap_err();
    assert!(matches!(error.kind(), ErrorKind::MissingImport));
    assert_eq!(
        error.to_string(),
        "module `proc` of a nominated type was not checked"
    );
    // What doesn't depend on the pipes is written
    check.typelib(ids[1], &mut Vec::new()).unwrap();
}

const DECORATED: &str = "
def same[F] f @ F -> F
  f

#[same]
pub def g[T] x @ T -> T
  x

@def over x @ Str -> Str
#[same]
pub def over x
  x

pub class Box
  #[same]
  pub def get self -> Box
    self
";

/// A script that is diagnosed only where `g`, as `DECORATED` settles it, isn't
/// unknown
const USES_DECORATED: &str = "
import lib:
  - g
  - over
  - Box
let _a @ Str = (g 1)
over \"x\"
let b = Box()
b.get()
";

/// Check `USES_DECORATED` against a typelib and `std`, returning its diagnostics.
fn check_decorated(typelib: &[u8], std: &Unit<'_>) -> Result<Vec<String>, crate::Error> {
    let script = compile(USES_DECORATED, Mode::Script);
    let typelib = Typelib::read(typelib)?;
    let mut builder = Check::new();
    builder.typelib(&typelib)?;
    builder.unit(std).unwrap();
    let script = builder.unit(&script).unwrap();
    let check = builder.run();
    check.smoke();
    Ok(check
        .diagnostics()
        .filter(|diag| diag.span().unit() == Some(script))
        .map(|diag| diag.message().to_string())
        .collect())
}

/// `std` as the shell declares it
fn std_stub() -> Unit<'static> {
    compile(
        include_str!("../../../../dolang-shell-modules/stub/std.dol"),
        Mode::Module { name: "std".into() },
    )
}

/// Write `unit`'s typelib from a check of it with `deps` from source.
fn write_with(unit: &Unit<'_>, deps: &[&Unit<'_>]) -> Vec<u8> {
    let mut builder = Check::new();
    builder.typelibs(true);
    let id = builder.unit(unit).unwrap();
    for &dep in deps {
        builder.unit(dep).unwrap();
    }
    let mut bytes = Vec::new();
    builder.run().typelib(id, &mut bytes).unwrap();
    bytes
}

/// A settled type must be a type
#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn settled_type_of_another_kind() {
    let unit = compile(DECORATED, Mode::Module { name: "lib".into() });
    let bytes = write(&unit, &[]).unwrap();
    let mut content = content(&bytes);
    let schema = content.types.len() as u32;
    content.types.push(types::Ty::Schema(Vec::new()));
    content.settled[0].ty = schema;
    assert!(matches!(
        wire::decode(content),
        Err("a settled type is not a type")
    ));
}

/// A settled type that refers to binders it isn't under is malformed
#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn settled_type_with_free_binders() {
    let unit = compile(DECORATED, Mode::Module { name: "lib".into() });
    let std = std_stub();
    let bytes = write_with(&unit, &[&std]);
    // As written, `g 1` is an `Int`, not the `Str` it's bound to
    assert_eq!(check_decorated(&bytes, &std).unwrap().len(), 1);
    let mut content = content(&bytes);
    let bound = content.types.len() as u32;
    content.types.push(types::Ty::Bound {
        depth: 0,
        slot: 0,
        kind: crate::typeck::types::Kind::Type,
    });
    let entry = (content.settled.iter_mut())
        .find(|entry| entry.form == super::Form::Declared)
        .unwrap();
    entry.ty = bound;
    assert!(matches!(
        wire::decode(content),
        Err("a type refers to a binder it isn't under")
    ));
}

/// An application that no longer fits its declaration's binders, of a dependency
/// changed since the typelib was written, reads as unknown
#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn settled_application_out_of_date() {
    let lib = compile(
        "import dep
def same[F] f @ F -> F
  f

#[same]
pub def h x @ dep.Box[Int] -> dep.Box[Int]
  x
",
        Mode::Module { name: "lib".into() },
    );
    let dep = compile("pub class Box[T]\n", Mode::Module { name: "dep".into() });
    let std = std_stub();
    let bytes = write_with(&lib, &[&dep, &std]);
    let script = compile("import lib:\n  - h\nh 1\n", Mode::Script);
    // The script's diagnostics: as written, `h` takes a `dep.Box[Int]`
    let diagnosed = |dep: &Unit<'_>| {
        let mut located = located(&[dep, &std, &script], &[&bytes]);
        located.retain(|&(unit, ..)| unit == 3);
        located.len()
    };
    assert_eq!(
        diagnosed(&dep),
        1,
        "{:?}",
        located(&[&dep, &std, &script], &[&bytes])
    );
    for changed in [
        "pub class Box\n",
        "pub class Box[T, U]\n",
        "pub class Box[**K]\n",
    ] {
        let dep = compile(changed, Mode::Module { name: "dep".into() });
        assert_eq!(diagnosed(&dep), 0, "{changed}");
    }
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn settled_round_trip() {
    let unit = compile(DECORATED, Mode::Module { name: "lib".into() });
    let bytes = write(&unit, &[]).unwrap();
    let library = read(&bytes).unwrap();
    let shard = library.shard();
    let named = |decl: u32| {
        let name = shard.decls[decl as usize].name.unwrap();
        &*shard.strings[name.text.index()]
    };
    let declared = &library.declared;
    let settled: Vec<_> = (declared.settled.iter())
        .map(|&(decl, form, _)| (named(decl), form))
        .collect();
    assert_eq!(
        settled,
        [
            ("g", super::Form::Declared),
            ("over", super::Form::Method),
            ("get", super::Form::Method)
        ]
    );
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn settled_type_before_its_children() {
    let unit = compile(DECORATED, Mode::Module { name: "lib".into() });
    let bytes = write(&unit, &[]).unwrap();
    let mut content = content(&bytes);
    assert!(content.types.len() > 1);
    content.types.reverse();
    assert!(matches!(
        wire::decode(content),
        Err("a type node is before its children")
    ));
}

#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn settled_declaration_out_of_range() {
    let unit = compile(DECORATED, Mode::Module { name: "lib".into() });
    let bytes = write(&unit, &[]).unwrap();
    let mut content = content(&bytes);
    content.settled[0].decl = 1000;
    assert!(matches!(
        wire::decode(content),
        Err("a settled declaration is out of range")
    ));
}

/// A type without declarations is the same type once written and read back
#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn checker_types_round_trip() {
    use crate::typeck::types::{
        Binder, Binding, BoundRef, Database, Element, Function, Kind, Literal, Multiplicity,
        SchemaItem, Type, Variance,
    };
    use rustc_hash::FxHashMap;

    let db = Database::new();
    let t = db.intern(Type::Bound {
        reference: BoundRef::new(0, 0),
        kind: Kind::Type,
    });
    let key = db.intern(Type::Literal(Literal::Sym(db.intern_symbol("name"))));
    let text = db.intern(Type::Literal(Literal::Str("text".into())));
    let params = db.intern(Type::Schema(
        vec![
            SchemaItem {
                multiplicity: Multiplicity::Required,
                element: Element::Positional(t),
            },
            SchemaItem {
                multiplicity: Multiplicity::Optional,
                element: Element::Keyed { key, value: text },
            },
        ]
        .into(),
    ));
    let body = db.intern(Type::Function(Function {
        params,
        result: t,
        input: None,
        output: None,
        diverges: false,
    }));
    let ty = db.intern(Type::Quantified {
        binders: vec![Binder {
            kind: Kind::Type,
            binding: Binding::Keyword(db.intern_symbol("item")),
            bound: None,
            default: Some(text),
            variance: Variance::Covariant,
            carried: Carried::None,
        }]
        .into(),
        body,
    });
    /// Resolves nothing, as the type names no declaration
    struct Nothing;
    impl super::Resolve for Nothing {
        fn local(&self, _: u32) -> crate::typeck::types::DeclId {
            unreachable!("the type names no declaration")
        }
        fn decl(&self, _: &str, _: &str) -> Option<crate::typeck::types::DeclId> {
            None
        }
        fn source(
            &self,
            _: crate::typeck::types::DeclId,
        ) -> (crate::typeck::types::DeclKind, Kind) {
            unreachable!("the type names no declaration")
        }
        fn group(&self, _: crate::typeck::types::DeclId) -> Option<Box<[Kind]>> {
            unreachable!("the type names no declaration")
        }
    }
    let (names, locals) = (FxHashMap::default(), FxHashMap::default());
    let mut strings = super::types::Strings::default();
    let mut encode = super::types::Encode::new(&db, &names, &locals, &mut strings);
    let node = encode.ty(ty).unwrap();
    let types = encode.finish();
    let strings = strings.finish();
    let read = super::types::Table::read(types, &strings, &[]).unwrap();
    let (types, stale) = read.intern(&db, &Nothing);
    assert!(stale.is_empty());
    assert_eq!(types[node as usize], ty);
}

/// A module declaring what a typelib holds beyond `MODULE` and `DECORATED`: a
/// family with two cases, accessors, a decorated method, a generic class and the
/// parameters and annotations a function's side table locates
const RICH: &str = "
pub @match Cmd[N]
  | @[M]
    cmd: M
  => Cmd[M]
  name: N

#[unsealed \"a.b\" \"c\"]
pub class Config[T]
  field port @ T = ...

  #[getter]
  pub def port obj -> T
    obj.#port

  #[setter]
  pub def port obj value @ T
    obj.#port = value

  pub def pick[U @ Int] self u @ U :key @ Str = \"k\" *more @ Int <Int -> (T, U)
    ...

pub def named[N] _spec @ BaseDict[Cmd[N]] -> N
  ...

pub @let Pairs[*Ts] = Tuple[...Ts, ...Ts]
";

/// A script using `RICH`
const USES_RICH: &str = "
import lib:
  - Config
  - named
let c = Config()
c.port = 1
let _p @ Int = c.port
let _n = named {cmd: \"x\"}
";

fn check_rich(typelib: &[u8], std: &Unit<'_>) -> Result<Vec<String>, crate::Error> {
    let script = compile(USES_RICH, Mode::Script);
    let typelib = Typelib::read(typelib)?;
    let mut builder = Check::new();
    builder.typelib(&typelib)?;
    builder.unit(std).unwrap();
    let script = builder.unit(&script).unwrap();
    let check = builder.run();
    check.smoke();
    Ok(check
        .diagnostics()
        .filter(|diag| diag.span().unit() == Some(script))
        .map(|diag| diag.message().to_string())
        .collect())
}

/// A script's diagnostics against `RICH` are the same from source and from its
/// typelib
#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn rich_from_typelib() {
    let unit = compile(RICH, Mode::Module { name: "lib".into() });
    let std = std_stub();
    let bytes = write_with(&unit, &[&std]);
    let from_typelib = check_rich(&bytes, &std).unwrap();
    let script = compile(USES_RICH, Mode::Script);
    let mut builder = Check::new();
    let lib = builder.unit(&unit).unwrap();
    builder.unit(&std).unwrap();
    let id = builder.unit(&script).unwrap();
    let check = builder.run();
    let module: Vec<_> = check
        .diagnostics()
        .filter(|diag| diag.span().unit() == Some(lib))
        .map(|diag| diag.message().to_string())
        .collect();
    assert!(module.is_empty(), "the module checks: {module:?}");
    let from_source: Vec<_> = (check.diagnostics())
        .filter(|diag| diag.span().unit() == Some(id))
        .map(|diag| diag.message().to_string())
        .collect();
    assert_eq!(from_typelib, from_source);
}

/// A module whose class a script's overrides fail to match
const OVERRIDDEN: &str = "
pub class Num
pub class Whole: Num

#[unsealed]
pub class Base
  field v @ Whole = ...

  pub def pos _self a @ Whole -> Whole
    ...
  pub def keyed _self :k @ Whole -> Whole
    ...
  pub def rested _self *xs @ Whole -> Whole
    ...
  pub def bound[T @ Whole] _self a @ T -> T
    ...
  pub def reads _self <Whole
    ...
  @def pick _self x @ Whole -> Whole
  @def pick _self x @ Num -> Num
  pub def pick _self x @ Num -> Num
    ...

  #[getter]
  pub def v obj -> Whole
    obj.#v
";

/// A script overriding `OVERRIDDEN`'s `Base` in each way an override's diagnostic
/// points into the method it overrides
const OVERRIDES: &str = "
import lib:
  - Base
  - Num
  - Whole

class Positional: Base
  pub def pos _self b @ Str -> Whole
    ...

class Keyed: Base
  pub def keyed _self :k @ Str -> Whole
    ...

class Dropped: Base
  pub def keyed _self -> Whole
    ...

class Returned: Base
  pub def pos _self a @ Whole -> Num
    ...

class Unrested: Base
  pub def rested _self -> Whole
    ...

class Bounded: Base
  pub def bound[U @ Str] _self a @ U -> U
    ...

class Reads: Base
  pub def reads _self <Str
    ...

class Uncovered: Base
  @def pick _self x @ Str -> Str
  pub def pick _self x
    ...

class Gets: Base
  #[getter]
  pub def v _obj -> Num
    ...
";

/// An override's diagnostic names and locates what it overrides the same way
/// whether its class is checked from source or from its typelib
#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn overrides_locate_overridden() {
    use std::fmt::Write;

    let lib = compile(OVERRIDDEN, Mode::Module { name: "lib".into() });
    let std = std_stub();
    let bytes = write_with(&lib, &[&std]);
    let typelib = Typelib::read(&bytes).unwrap();
    let script = compile(OVERRIDES, Mode::Script);
    // The script's diagnostics, and how many of them point into `lib`
    let diagnostics = |typelib: Option<&Typelib>| {
        let mut builder = Check::new();
        let lib = match typelib {
            Some(typelib) => builder.typelib(typelib).unwrap(),
            None => builder.unit(&lib).unwrap(),
        };
        builder.unit(&std).unwrap();
        let id = builder.unit(&script).unwrap();
        let check = builder.run();
        check.smoke();
        let mut into_lib = 0;
        let rendered: Vec<_> = (check.diagnostics())
            .filter(|diag| diag.span().unit() == Some(id))
            .map(|diag| {
                let mut out = format!("{:?} {}", diag.span(), diag.message());
                for annotation in diag.annotations() {
                    into_lib += usize::from(annotation.span().unit() == Some(lib));
                    let _ = write!(out, "; {:?} {}", annotation.span(), annotation.message());
                }
                for note in diag.notes() {
                    let _ = write!(out, "; note: {}", note.message());
                }
                out
            })
            .collect();
        (rendered, into_lib)
    };
    let (from_source, into_lib) = diagnostics(None);
    assert_eq!(
        from_source.len(),
        9,
        "each override fails: {from_source:#?}"
    );
    assert!(into_lib >= 9, "each points into `lib`: {from_source:#?}");
    assert_eq!(diagnostics(Some(&typelib)).0, from_source);
}

const BOUNDED: &str = "
pub class Foo[T @ Int]
pub class Bar[T, U @ Array[T]]
pub class Many[*Ts @ Int]
";

const VIOLATES: &str = "
import lib:
  - Foo
  - Bar
  - Many

let a @ (Foo[Str] | nil) = nil
let b @ (Bar[Int, Array[Str]] | nil) = nil
let c @ (Many[Str] | nil) = nil
";

/// A bound violation names the binder with its bound alike whether the
/// declaration it bounds is checked from source or read from a typelib
#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn bound_violation_names_typelib_binder() {
    let lib = compile(BOUNDED, Mode::Module { name: "lib".into() });
    let std = std_stub();
    let bytes = write_with(&lib, &[&std]);
    let typelib = Typelib::read(&bytes).unwrap();
    let script = compile(VIOLATES, Mode::Script);
    let diagnostics = |typelib: Option<&Typelib>| {
        let mut builder = Check::new();
        match typelib {
            Some(typelib) => builder.typelib(typelib).unwrap(),
            None => builder.unit(&lib).unwrap(),
        };
        builder.unit(&std).unwrap();
        let id = builder.unit(&script).unwrap();
        let check = builder.run();
        check.smoke();
        (check.diagnostics())
            .filter(|diag| diag.span().unit() == Some(id))
            .map(|diag| format!("{:?} {}", diag.span(), diag.message()))
            .collect::<Vec<_>>()
    };
    let from_source = diagnostics(None);
    assert_eq!(
        from_source.len(),
        3,
        "each bound is violated: {from_source:#?}"
    );
    for binder in ["T @ Int", "U @ Array[T]", "*Ts @ Int"] {
        assert!(
            from_source.iter().any(|diag| diag.contains(binder)),
            "{binder} is named: {from_source:#?}"
        );
    }
    assert_eq!(diagnostics(Some(&typelib)), from_source);
}

/// A function's side table locates each of its signatures, and each of their
/// written binders, naming them by strings in range
#[test]
#[cfg_attr(miri, ignore = "type checker is safe code and too slow under Miri")]
fn malformed_located() {
    let unit = compile(RICH, Mode::Module { name: "lib".into() });
    let bytes = write_with(&unit, &[&std_stub()]);
    let corrupt = |change: &dyn Fn(&mut wire::Content<&str>)| {
        let mut content = content(&bytes);
        wire::read_spans(&mut content).unwrap();
        change(&mut content);
        wire::write_spans(&mut content);
        read(&serialize(&content)).map(drop)
    };
    let decl = |content: &wire::Content<&str>, name: &str| {
        (content.decls.iter())
            .position(|decl| content.strings[decl.name as usize] == name)
            .unwrap()
    };
    assert!(corrupt(&|_| {}).is_ok());
    // A class's side table
    assert!(matches!(
        corrupt(&|content| {
            let (named, config) = (decl(content, "named"), decl(content, "Config"));
            content.decls[config].located = std::mem::take(&mut content.decls[named].located);
        }),
        Err(Invalid::Malformed(
            "a declaration's signatures aren't located"
        ))
    ));
    assert!(matches!(
        corrupt(&|content| {
            let named = decl(content, "named");
            content.decls[named].located[0].binders.pop();
        }),
        Err(Invalid::Malformed("a signature's binders aren't located"))
    ));
    assert!(matches!(
        corrupt(&|content| {
            let named = decl(content, "named");
            content.decls[named].located[0].params[0].name = Some(u32::MAX);
        }),
        Err(Invalid::Malformed("a string is out of range"))
    ));
}

/// An unresolved named declaration referenced by multiple `Ty::Apply` nodes is
/// reported as `Stale` once (when interning the base `Ty::Decl`), not once per
/// application.
#[test]
fn stale_base_in_multiple_applications_is_reported_once() {
    use super::types::{Arg, DeclRef, Named, Table, Ty, WireDeclKind};
    use crate::typeck::types::{Database, DeclId, DeclKind, Kind};

    let mut db = Database::new();
    db.seal();

    struct Missing;
    impl super::types::Resolve for Missing {
        fn local(&self, _: u32) -> DeclId {
            unreachable!("no local decls")
        }
        fn decl(&self, _: &str, _: &str) -> Option<DeclId> {
            None
        }
        fn source(&self, _: DeclId) -> (DeclKind, Kind) {
            unreachable!("nothing resolves")
        }
        fn group(&self, _: DeclId) -> Option<Box<[Kind]>> {
            unreachable!("nothing resolves")
        }
    }

    let strings = vec!["dep".to_owned(), "Box".to_owned()];
    let types = vec![
        // 0: missing named class `dep.Box`
        Ty::Decl(DeclRef::Named(Named {
            module: 0,
            item: 1,
            kind: WireDeclKind::Class,
            result: Kind::Type,
        })),
        // 1: `Top`
        Ty::Top,
        // 2: `dep.Box[Top]`
        Ty::Apply {
            base: 0,
            args: vec![Arg::Pos(1)],
            kind: Kind::Type,
        },
        // 3: `dep.Box[dep.Box[Top]]`
        Ty::Apply {
            base: 0,
            args: vec![Arg::Pos(2)],
            kind: Kind::Type,
        },
    ];
    let table = Table::read(types, &strings, &[]).unwrap();
    let (interned, stale) = table.intern(&db, &Missing);
    assert_eq!(stale.len(), 1, "expected 1 Stale entry, got {stale:?}");
    assert_eq!(stale[0].module, "dep");
    assert_eq!(stale[0].item, "Box");
    assert!(!stale[0].exported);
    assert_eq!(interned[0], db.unknown());
    assert_eq!(interned[2], db.unknown());
    assert_eq!(interned[3], db.unknown());
}
