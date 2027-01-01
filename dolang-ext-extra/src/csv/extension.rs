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

use crate::csv::global::{self, Global};

/// CSV/TSV extension
pub struct CsvExt;

#[derive(Debug)]
pub enum Infallible {}

impl Display for Infallible {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        Debug::fmt(self, f)
    }
}

impl error::Error for Infallible {}

impl Extension for CsvExt {
    type Error = Infallible;
    const NAME: &str = "dolang-csv";
    const VERSION: Version = dolang::package_version!();
    const DESCRIPTION: &str = "Do CSV/TSV Extension";

    fn apply_compiler(&self, _config: &mut Config) -> Result<(), Infallible> {
        Ok(())
    }

    fn apply_vm<'v>(&self, builder: &mut Builder<'v>) -> Result<(), Infallible> {
        builder.lazy::<global::Tag>(&["csv"], |reg| {
            let global = Global::new(reg);
            let global = reg.register_state::<global::Tag>(global);
            crate::csv::module::configure(reg, global);
        });
        Ok(())
    }
}

extension!(CsvExt);
