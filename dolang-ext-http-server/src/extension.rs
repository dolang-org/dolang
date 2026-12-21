use std::convert::Infallible;

use dolang::{
    compile::Config,
    extension,
    extension::{Extension, Version},
    runtime::vm::Builder,
};

use crate::{
    global::{self, Global},
    net, server,
};

/// HTTP server extension
pub struct HttpServerExt;

impl Extension for HttpServerExt {
    type Error = Infallible;
    const NAME: &str = "dolang-http-server";
    const VERSION: Version = dolang::package_version!();
    const DESCRIPTION: &str = "Do HTTP Server Extension";

    fn apply_compiler(&self, _config: &mut Config) -> Result<(), Infallible> {
        Ok(())
    }

    fn apply_vm<'v>(&self, builder: &mut Builder<'v>) -> Result<(), Infallible> {
        builder.lazy::<global::Tag>(&["http._server"], |reg| {
            let global = Global::new(reg);
            let global = reg.register_state::<global::Tag>(global);
            let module = reg.module("http._server");
            let module = net::configure(module, global);
            server::configure(module, global).commit();
        });
        Ok(())
    }
}

extension!(HttpServerExt);
