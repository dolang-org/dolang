use std::{env, path::Path};

use dolang_private_bundle::{Bundle, CompileMode, NameMode, Root, shell_prelude};

fn main() {
    let manifest_dir = env::var_os("CARGO_MANIFEST_DIR").unwrap();
    let out_dir = env::var_os("OUT_DIR").unwrap();

    dolang_private_bundle::bundle(&Bundle {
        roots: &[Root {
            dir: &Path::new(&manifest_dir).join("entrypoint"),
            virtual_root: "<entrypoint>",
            // The entrypoints run under the shell's prelude.
            configure: shell_prelude,
            bytecode: true,
            select: &|_| true,
        }],
        out_dir: Path::new(&out_dir),
        compile_mode: CompileMode::Script,
        name_mode: NameMode::Stem,
        bytecode: Some("bundled_entrypoints"),
        typelibs: None,
    });
}
