use std::convert::Infallible;

use dolang::{
    compile::Config,
    extension,
    extension::{Extension, Version},
    runtime::vm::{Builder, StateTag},
};

struct ShlexTag;

impl StateTag for ShlexTag {
    type State<'v> = ();
}

/// Shell quoting and splitting extension.
pub struct ShlexExt;

impl Extension for ShlexExt {
    type Error = Infallible;
    const NAME: &str = "shlex";
    const VERSION: Version = dolang::package_version!();
    const DESCRIPTION: &str = "Do Shell Lexing Extension";

    fn apply_compiler(&self, config: &mut Config) -> Result<(), Infallible> {
        super::configure_compiler(config);
        Ok(())
    }

    fn apply_vm<'v>(&self, builder: &mut Builder<'v>) -> Result<(), Infallible> {
        builder.lazy::<ShlexTag>(&["shlex"], |reg| {
            reg.register_state::<ShlexTag>(());
            super::configure_vm(reg);
        });
        Ok(())
    }
}

extension!(ShlexExt);
