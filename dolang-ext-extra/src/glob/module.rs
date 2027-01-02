use dolang::runtime::value::fmt::Format;

use dolang::runtime::object::fmt;

use dolang::runtime::{
    AllocExt, Args, Error, Instance, Object, Result, Slot, State, Strand, Type, Value,
    object::{Cast, TypeBuilder},
    unpack,
    value::{Str, View},
    vm::Register,
    with_instance,
};
use dolang_vfs::glob::{Glob as Compiled, Options};

use crate::glob::global::Global;

pub(crate) fn configure_vm<'v>(builder: &mut Register<'v>, global: State<'v, Global<'v>>) {
    builder
        .module("glob")
        .value("Glob", global.types.glob)
        .function("matches", async move |strand, args, mut out| {
            unpack!(strand, args => pattern, value);
            let pattern = PatternArg::new(strand, global, &pattern)?;
            let value = value
                .as_str(strand)
                .ok_or_else(|| Error::type_error(strand, "value: expected `Str`"))?;
            let matched = pattern.is_match(strand, value)?;
            strand.store(&mut out, matched);
            Ok(())
        })
        .commit();
}

enum PatternArg<'v, 'a> {
    Glob(Cast<'v, 'a, Glob>),
    Str(String),
}

impl<'v, 'a> PatternArg<'v, 'a> {
    fn new<'s>(
        strand: &mut Strand<'v, 's>,
        global: State<'v, Global<'v>>,
        value: &'a Value<'v>,
    ) -> Result<'v, 's, Self> {
        if let Some(glob) = global.types.glob.cast(value) {
            Ok(Self::Glob(glob))
        } else {
            match value.view(strand.vm()) {
                View::Str(pattern) => Ok(Self::Str(pattern.into())),
                _ => Err(Error::type_error(
                    strand,
                    "pattern: expected `Glob` or `Str`",
                )),
            }
        }
    }

    fn is_match<'s>(
        &self,
        strand: &mut Strand<'v, 's>,
        value: Str<'v, '_>,
    ) -> Result<'v, 's, bool> {
        Ok(match self {
            Self::Glob(glob) => with_instance!(strand, glob, |inst| {
                strand.access(|x| inst.annex().glob.is_match(value.as_str(x)))
            }),
            Self::Str(pattern) => {
                let glob = compile(pattern, strand)?;
                strand.access(|x| glob.is_match(value.as_str(x)))
            }
        })
    }
}

pub(crate) struct Glob;

pub(crate) struct GlobAnnex {
    glob: Compiled,
    /// The text `glob` was compiled from.
    pattern: String,
}

impl<'v> Object<'v> for Glob {
    const NAME: &'v str = "Glob";
    const MODULE: &'v str = "glob";
    type Annex = GlobAnnex;
    type Type = ();
    type TypeAnnex = ();

    async fn new<'a, 's>(
        this: Type<'v, Self>,
        strand: &'a mut Strand<'v, 's>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        unpack!(strand, args => pattern);
        let pattern: String = match pattern.view(strand.vm()) {
            View::Str(pattern) => pattern.into(),
            _ => return Err(Error::type_error(strand, "pattern: expected `Str`")),
        };
        let glob = compile(&pattern, strand)?;
        this.create_with_annex(strand, Glob, GlobAnnex { glob, pattern }, out);
        Ok(())
    }

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder.method("matches", async move |this, strand, args, mut out| {
            unpack!(strand, args => value);
            let matched = match value.view(strand.vm()) {
                View::Str(value) => {
                    strand.access(|access| this.annex().glob.is_match(value.as_str(access)))
                }
                _ => return Err(Error::type_error(strand, "value: expected `Str`")),
            };
            strand.store(&mut out, matched);
            Ok(())
        })
    }

    fn display<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        fmt!(strand, w, "{}", this.annex().pattern)
    }
}

/// Compiles a pattern for matching strings, which needn't be file names, so
/// wildcards match a leading `.`.
fn compile<'v, 's>(pattern: &str, strand: &mut Strand<'v, 's>) -> Result<'v, 's, Compiled> {
    Compiled::new(&[pattern], Options::new().with_hidden(true))
        .map_err(|e| Error::value(strand, e.to_string()))
}
