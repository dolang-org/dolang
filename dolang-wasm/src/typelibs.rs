//! Typelibs of the modules the playground provides, for checking code that
//! imports them.

use dolang::{compile::typeck::Check, resource};

/// Each module's name and typelib: `std`, `io`, `inspect`, `math` and `strand`, the extensions
/// [`run`](crate::run) applies, and the library modules bundled as bytecode.
/// `dolang-shell-modules` bundles them by the features this crate
/// enables, which match those extensions.
pub(crate) fn typelibs() -> impl Iterator<Item = (&'static str, &'static [u8])> {
    resource::iter_in([dolang_shell_modules::RESOURCES])
        .filter(|resource| resource.namespace == resource::TYPELIB)
        .map(|resource| (resource.name, resource.payload.as_bytes()))
}

/// Nominates the types the typelibs were written with: the shell's pipelines
/// connect stages with `proc`'s pipes, and it runs scripts with any input and
/// output its protocols describe.
pub(crate) fn nominate(check: &mut Check<'_>) {
    check
        .pipes(("proc", "PipeSender"), ("proc", "PipeReceiver"))
        .scripts(("shell", "Input"), ("shell", "Output"));
}
