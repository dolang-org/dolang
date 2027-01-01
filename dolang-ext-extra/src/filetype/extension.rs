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

use crate::filetype::{
    global::{self, Global},
    module,
};

/// File type classification extension.
pub struct FiletypeExt;

#[derive(Debug)]
pub enum Infallible {}

impl Display for Infallible {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        Debug::fmt(self, f)
    }
}

impl error::Error for Infallible {}

impl Extension for FiletypeExt {
    type Error = Infallible;
    const NAME: &str = "dolang-filetype";
    const VERSION: Version = dolang::package_version!();
    const DESCRIPTION: &str = "Do File Type Extension";

    fn apply_compiler(&self, _config: &mut Config) -> Result<(), Infallible> {
        Ok(())
    }

    fn apply_vm<'v>(&self, builder: &mut Builder<'v>) -> Result<(), Infallible> {
        builder.lazy::<global::Tag>(&["filetype"], |reg| {
            let global = Global::new(reg);
            let global = reg.register_state::<global::Tag>(global);
            module::configure_vm(reg, global);
        });
        Ok(())
    }
}

extension!(FiletypeExt);
