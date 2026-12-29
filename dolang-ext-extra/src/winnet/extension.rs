use crate::winnet::global::{self, Global};
use dolang::{
    compile::Config,
    extension,
    extension::{Extension, Version},
    runtime::vm::Builder,
};
use std::convert::Infallible;

pub struct WinnetExt;
impl Extension for WinnetExt {
    type Error = Infallible;
    const NAME: &str = "dolang-winnet";
    const VERSION: Version = dolang::package_version!();
    const DESCRIPTION: &str = "Do Windows NetAPI Extension";
    const DEPENDS: &'static [&'static str] = &[<dolang_ext_shell::Shell as Extension>::NAME];
    fn apply_compiler(&self, _config: &mut Config) -> Result<(), Self::Error> {
        Ok(())
    }
    fn apply_vm<'v>(&self, builder: &mut Builder<'v>) -> Result<(), Self::Error> {
        builder.lazy::<global::Tag>(&["winnet"], |reg| {
            let global = Global::new(reg);
            let global = reg.register_state::<global::Tag>(global);
            let module = reg.module("winnet");
            let module = crate::winnet::user::configure_module(module, global);
            let module = crate::winnet::policy::configure_module(module, global);
            let module = crate::winnet::group::configure_module(module, global);
            let module = crate::winnet::share::configure_module(module, global);
            let module = crate::winnet::connection::configure_module(module, global);
            let module = crate::winnet::domain::configure_module(module, global);
            crate::winnet::machine::configure_module(module, global).commit();
        });
        Ok(())
    }
}
extension!(WinnetExt);
