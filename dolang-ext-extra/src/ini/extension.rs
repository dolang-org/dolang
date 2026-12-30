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

use crate::ini::global::Tag;

/// INI extension.
pub struct IniExt;

#[derive(Debug)]
pub enum Infallible {}

impl Display for Infallible {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        Debug::fmt(self, f)
    }
}

impl error::Error for Infallible {}

impl Extension for IniExt {
    type Error = Infallible;
    const NAME: &str = "dolang-ini";
    const VERSION: Version = dolang::package_version!();
    const DESCRIPTION: &str = "Do INI Extension";

    fn apply_compiler(&self, _config: &mut Config) -> Result<(), Infallible> {
        Ok(())
    }

    fn apply_vm<'v>(&self, builder: &mut Builder<'v>) -> Result<(), Infallible> {
        builder.lazy::<Tag>(&["ini"], |reg| {
            let state = crate::ini::global::Global::new(reg);
            let state = reg.register_state::<Tag>(state);
            crate::ini::module::configure(reg, state);
        });
        Ok(())
    }
}

extension!(IniExt);
