use std::{
    error,
    fmt::{self, Debug, Display, Formatter},
};

use dolang::{
    compile::Config,
    extension,
    extension::{Extension, Version},
    runtime::vm::Builder,
};

use crate::load::global::{self, Global};

/// Load extension
pub struct LoadExt;

#[derive(Debug)]
pub enum Infallible {}

impl Display for Infallible {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        Debug::fmt(self, f)
    }
}

impl error::Error for Infallible {}

impl Extension for LoadExt {
    type Error = Infallible;
    const NAME: &str = "dolang-load";
    const VERSION: Version = dolang::package_version!();
    const DESCRIPTION: &str = "Do Load Extension";

    fn apply_compiler(&self, _config: &mut Config) -> Result<(), Infallible> {
        Ok(())
    }

    fn apply_vm<'v>(&self, builder: &mut Builder<'v>) -> Result<(), Infallible> {
        crate::load::module::configure_importer(builder);
        builder.lazy::<global::Tag>(&["load"], |reg| {
            let global = Global::new(reg);
            let global = reg.register_state::<global::Tag>(global);
            crate::load::module::configure(reg, global);
        });
        Ok(())
    }
}

extension!(LoadExt);
