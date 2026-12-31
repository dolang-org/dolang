use crate::load::global::Tag;

use std::{borrow::Cow, cell::Cell, collections::HashSet, mem};

use dolang::runtime::{
    AllocExt, Error, Input, Instance, Object, Output, Result, State, Strand, Value, call,
    error::ErrorKind,
    io::{IoCaps, IoResultExt as _, StaticBytes},
    object::{Mut, Ref, TypeBuilder, fmt},
    unpack,
    value::{Nil, TypeObject, fmt::Format},
    vm::{self, Builder, Register},
    with_instance, with_slots,
};

use futures::io::AsyncReadExt as _;

use crate::load::global::Global;

/// Registers the importer that consults `load.import_handler` callbacks.
///
/// Importers can't be added once the VM is entered, so this runs eagerly. Until the `load`
/// module has been set up, no handler can have been registered, so the importer declines.
pub(crate) fn configure_importer<'v>(builder: &mut Builder<'v>) {
    builder.importer(async move |strand, name, mut out| {
        let Some(global) = strand.try_state::<Tag>() else {
            return Err(Error::import(strand, name));
        };
        let _executor = ImportExecutor::new(&global.executors);
        let handlers = global.handlers.as_array(strand).unwrap();
        // Appended handlers participate in the next resolution. Existing
        // indices cannot move until every executor has finished.
        let end = handlers.len(strand)?;
        with_slots!(strand, |mut key, mut callback| {
            for index in 0..end {
                handlers.get(strand, index, &mut key)?;
                if key.is_nil() {
                    continue;
                }
                let handler = global.types.import_handler.cast(&key).unwrap();
                let result = with_instance!(strand, handler, |inst| {
                    strand.store(&mut callback, Ref::slot::<0>(&inst.borrow_unwrap()));
                    let result = call!(strand, &callback, name, &mut out);
                    if inst.annex().unregistered.get() {
                        // Unregistration raced this callback. Decline even
                        // success so the VM cannot cache its result.
                        Err(Error::import(strand, name))
                    } else {
                        if result.is_ok() {
                            inst.borrow_mut_unwrap().loaded.insert(name.to_owned());
                        }
                        result
                    }
                });
                match result {
                    Ok(()) => return Ok(()),
                    Err(e) if e.kind() == ErrorKind::Import => (),
                    Err(e) => return Err(e),
                }
            }

            Err(Error::import(strand, name))
        })
    });
}

pub(crate) fn configure<'v>(builder: &mut Register<'v>, global: State<'v, Global<'v>>) {
    let importer = builder.sym("importer");
    builder
        .module("load")
        .value("Bytecode", global.types.bytecode)
        .value("BytecodeError", global.types.bytecode_error)
        .value("ImportHandler", global.types.import_handler)
        .function("load", async move |strand, args, mut out| {
            unpack!(strand, args => bytes);
            let bytecode = decode(strand, &bytes).await?;
            global.types.bytecode.create_with_annex(
                strand,
                Bytecode,
                BytecodeAnnex(Cell::new(Some(bytecode))),
                &mut out,
            );
            Ok(())
        })
        .function("run", async move |strand, args, out| {
            unpack!(strand, args => bytecode, ?:importer);
            let bytecode = match global.types.bytecode.cast(&bytecode) {
                Some(cast) => with_instance!(strand, cast, |inst| take(strand, inst))?,
                None => decode(strand, &bytecode).await?,
            };
            run(strand, bytecode, importer, out).await
        })
        .function("import", async move |strand, args, out| {
            unpack!(strand, args => name);
            let name = name
                .as_str(strand)
                .ok_or_else(|| Error::type_error(strand, "name: expected Str"))?;
            let name = strand.access(|access| name.as_str(access).to_owned());
            strand.import(&name, out).await
        })
        .function("import_handler", async move |strand, args, mut out| {
            unpack!(strand, args => callback);

            let handlers = global.handlers.as_array(strand).unwrap();
            if global.executors.get() == 0 && global.gravestones.get() {
                with_slots!(strand, |mut item| {
                    for index in (0..handlers.len(strand)?).rev() {
                        handlers.get(strand, index, &mut item)?;
                        if item.is_nil() {
                            handlers.delete(strand, index)?;
                        }
                    }
                    Ok(())
                })?;
                global.gravestones.set(false);
            }
            global.types.import_handler.create_with_annex(
                strand,
                ImportHandler {
                    loaded: HashSet::new(),
                },
                ImportHandlerAnnex {
                    global,
                    unregistered: Cell::new(false),
                },
                &mut out,
            );
            with_instance!(
                strand,
                global.types.import_handler.cast(&out).unwrap(),
                |inst| {
                    strand.store(Mut::slot_mut::<0>(&mut inst.borrow_mut_unwrap()), callback);
                }
            );
            handlers.push(strand, &out)?;

            Ok(())
        })
        .commit();
}

/// Decodes and verifies `bytes`, a `Bin` or a readable `Io` read to its end, raising
/// `load.BytecodeError` if they are invalid. The rest of an `Io` over static bytes is
/// borrowed rather than read.
async fn decode<'v, 's>(
    strand: &mut Strand<'v, 's>,
    bytes: &Value<'v>,
) -> Result<'v, 's, vm::Bytecode> {
    let bytes: Cow<'static, [u8]> = if let Some(bin) = bytes.as_bin(strand) {
        bin.to_vec().into()
    } else if let Some(bytes) = static_bytes(strand, bytes)? {
        bytes.into()
    } else {
        read(strand, bytes).await?.into()
    };
    vm::Bytecode::new(bytes).map_err(|e| {
        let global = strand.state::<Tag>();
        Error::object_with_annex(
            strand,
            global.types.bytecode_error,
            BytecodeError,
            ErrorAnnex {
                message: e.to_string(),
            },
        )
    })
}

/// Takes the unread rest of `io` without copying, if it is a stream over static bytes
fn static_bytes<'v, 's>(
    strand: &mut Strand<'v, 's>,
    io: &Value<'v>,
) -> Result<'v, 's, Option<&'static [u8]>> {
    match io.query::<StaticBytes, _>(strand, |strand, io| io.take(strand)) {
        Err(err) if err.kind() == ErrorKind::Unsupported => Ok(None),
        result => result,
    }
}

/// Reads `io` to its end
async fn read<'v, 's>(strand: &mut Strand<'v, 's>, io: &Value<'v>) -> Result<'v, 's, Vec<u8>> {
    let handle = dolang::runtime::io::get(strand, io, |strand, caps| {
        if caps.contains(IoCaps::READ) {
            Ok(())
        } else {
            Err(Error::value(strand, "bytecode must be readable"))
        }
    })
    .map_err(|err| {
        if err.kind() == ErrorKind::Unsupported {
            Error::type_error(strand, "bytecode: expected Bin, Bytecode, or a readable Io")
        } else {
            err
        }
    })?;
    let reader = handle
        .into_read()
        .map_err(|_| Error::value(strand, "bytecode must be readable"))?;
    let mut bytes = Vec::new();
    reader
        .take((vm::MAX_BYTECODE_FILE_SIZE + 1) as u64)
        .read_to_end(&mut bytes)
        .await
        .into_do_io(strand)?;
    Ok(bytes)
}

fn take<'v, 's>(
    strand: &mut Strand<'v, 's>,
    inst: Instance<'v, '_, Bytecode>,
) -> Result<'v, 's, vm::Bytecode> {
    inst.annex()
        .0
        .take()
        .ok_or_else(|| Error::state_error(strand, "bytecode already run"))
}

async fn run<'v, 's>(
    strand: &mut Strand<'v, 's>,
    bytecode: vm::Bytecode,
    importer: Option<impl Input<'v>>,
    out: impl Output<'v>,
) -> Result<'v, 's, ()> {
    match importer {
        Some(importer) => bytecode.run_with_importer(strand, importer, out).await,
        None => bytecode.run(strand, out).await,
    }
}

/// Decoded bytecode, emptied once run
pub(crate) struct Bytecode;

pub(crate) struct BytecodeAnnex(Cell<Option<vm::Bytecode>>);

impl<'v> Object<'v> for Bytecode {
    const NAME: &'v str = "Bytecode";
    const MODULE: &'v str = "load";
    type Annex = BytecodeAnnex;
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(mut builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        let importer = builder.sym("importer");
        builder.method("run", async move |this, strand, args, out| {
            unpack!(strand, args => ?:importer);
            let bytecode = take(strand, this)?;
            run(strand, bytecode, importer, out).await
        })
    }
}

pub(crate) struct BytecodeError;

pub(crate) struct ErrorAnnex {
    message: String,
}

impl<'v> Object<'v> for BytecodeError {
    const NAME: &'v str = "BytecodeError";
    const MODULE: &'v str = "load";
    type Annex = ErrorAnnex;
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder.nominal_supertype(TypeObject::DataError)
    }

    fn display<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        fmt!(strand, w, "{}", this.annex().message)
    }

    fn debug<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        fmt!(strand, w, "<load.BytecodeError ")?;
        Self::display(this, strand, w)?;
        fmt!(strand, w, ">")
    }
}

pub(crate) struct ImportHandler {
    loaded: HashSet<String>,
}

pub(crate) struct ImportHandlerAnnex<'v> {
    global: State<'v, Global<'v>>,
    unregistered: Cell<bool>,
}

impl<'v> Object<'v> for ImportHandler {
    const NAME: &'v str = "ImportHandler";
    const MODULE: &'v str = "load";
    const SLOTS: usize = 1;
    type Annex = ImportHandlerAnnex<'v>;
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder.method_with_slots(
            "unregister",
            async move |this, strand, args, _out, [mut item]| {
                unpack!(strand, args =>);
                let annex = this.annex();
                if annex.unregistered.replace(true) {
                    return Ok(());
                }
                let global = annex.global;
                let handlers = global.handlers.as_array(strand).unwrap();
                for index in 0..handlers.len(strand)? {
                    handlers.get(strand, index, &mut item)?;
                    if this.is(&item) {
                        if global.executors.get() == 0 {
                            handlers.delete(strand, index)?;
                        } else {
                            handlers.set(strand, index, Nil)?;
                            global.gravestones.set(true);
                        }
                        break;
                    }
                }
                let loaded = mem::take(&mut this.borrow_mut(strand)?.loaded);
                for name in loaded {
                    strand.vm().evict_import_cache(&name);
                }
                Ok(())
            },
        )
    }
}

struct ImportExecutor<'a>(&'a Cell<usize>);

impl<'a> ImportExecutor<'a> {
    fn new(count: &'a Cell<usize>) -> Self {
        count.set(count.get() + 1);
        Self(count)
    }
}

impl Drop for ImportExecutor<'_> {
    fn drop(&mut self) {
        self.0.set(self.0.get() - 1);
    }
}
