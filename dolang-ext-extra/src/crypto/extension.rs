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

use crate::crypto::{
    global::{self, Global},
    module,
};

/// Cryptographic operations extension.
pub struct CryptoExt;

#[derive(Debug)]
pub enum Infallible {}

impl Display for Infallible {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        Debug::fmt(self, f)
    }
}

impl error::Error for Infallible {}

impl Extension for CryptoExt {
    type Error = Infallible;
    const NAME: &str = "dolang-crypto";
    const VERSION: Version = dolang::package_version!();
    const DESCRIPTION: &str = "Do Cryptographic Operations Extension";
    const DEPENDS: &'static [&'static str] = &[<dolang_ext_shell::Shell as Extension>::NAME];

    fn apply_compiler(&self, _config: &mut Config) -> Result<(), Infallible> {
        Ok(())
    }

    fn apply_vm<'v>(&self, builder: &mut Builder<'v>) -> Result<(), Infallible> {
        builder.lazy::<global::Tag>(
            &[
                "crypto",
                "crypto.aes_cbc",
                "crypto.aes_ctr",
                "crypto.aes_gcm",
                "crypto.argon2",
                "crypto.ed25519",
                "crypto.hmac",
                "crypto.hkdf",
                "crypto.pbkdf2",
                "crypto.p256",
                "crypto.rsa",
                "crypto.x25519",
                "crypto.x509",
            ],
            |reg| {
                let global = Global::new(reg);
                let global = reg.register_state::<global::Tag>(global);
                module::configure_vm(reg, global);
            },
        );
        Ok(())
    }
}

extension!(CryptoExt);
