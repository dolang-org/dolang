//! Imports of the library modules `dolang-shell-modules` bundles, such as
//! `args` and `test`, which the shell finds through its own importer.

use dolang::{
    resource,
    runtime::{Bytecode, Error, vm::Builder},
};

/// Registers an importer that runs a module's bundled bytecode, or declines
/// a module that isn't bundled.
pub(crate) fn configure(builder: &mut Builder<'_>) {
    builder.importer(async |strand, name, out| {
        let Some(payload) =
            resource::get_in([dolang_shell_modules::RESOURCES], resource::MODULE, name)
        else {
            return Err(Error::import(strand, name));
        };
        let bytecode = Bytecode::new(payload.as_bytes()).map_err(|e| Error::runtime(strand, e))?;
        bytecode.run(strand, out).await
    });
}
