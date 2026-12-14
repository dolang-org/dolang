//! Embeds the bundled modules: `DOLANG_LSP_TYPELIB_DIR` names a directory of
//! regenerated typelibs with each module's source beside it, which
//! `typelib_build` validates and embeds for `src/typelib_index.rs`.
//!
//! A plain `cargo build` or `dodo build` doesn't set it, since generating the
//! directory needs a working `dolang` binary, and embeds an empty table.

mod typelib_build;

fn main() {
    typelib_build::generate();
}
