mod extension;
mod module;
#[cfg(feature = "diagnostic-rendering")]
mod render;

#[cfg(feature = "diagnostic-rendering")]
pub use render::{ColorMode, render_check_diag, render_compile_diag};

pub use extension::CompileExt;
pub use module::apply_prelude_value;
