#![deny(warnings)]

mod bundle;
mod render;

use std::{env, path::Path};

use bundle::{Bundle, CompileMode, Config, NameMode, Root, Typelibs};

/// Sources to bundle when every feature in `when` is enabled, or disabled for a
/// `!` entry. Each source is a module's path relative to the crate, without
/// `.dol`, or with a trailing `/` every source under that directory.
struct Row {
    when: &'static [&'static str],
    sources: &'static [&'static str],
}

/// What each feature set bundles. A row requires the features of every module
/// its sources import, directly or not, since an import of a module this build
/// leaves out fails the build.
const TABLE: &[Row] = &[
    // Every consumer links these.
    Row {
        when: &[],
        sources: &[
            "stub/std",
            "stub/io",
            "stub/inspect",
            "stub/math",
            "stub/packed",
            "stub/strand",
            "stub/compile",
            "stub/digest",
            "stub/load",
            "stub/term",
            "stub/time",
            "stub/uuid",
        ],
    },
    Row {
        when: &["shell"],
        sources: &[
            "stub/fs",
            "stub/fs/",
            "stub/net",
            "stub/net/",
            "stub/proc",
            "stub/proc/",
            "stub/security",
            "stub/security/",
            "stub/shell",
            "stub/shell/",
            "stub/sys",
            "stub/sys/",
            "stub/vfs",
            "stub/vfs/",
        ],
    },
    Row {
        when: &["shlex"],
        sources: &["stub/shlex", "stub/shlex/"],
    },
    Row {
        when: &["shell", "zip"],
        sources: &["stub/zip"],
    },
    Row {
        when: &["shell"],
        sources: &["lib/args"],
    },
    // Only the native shell links these.
    Row {
        when: &["!wasm", "zip"],
        sources: &[
            "stub/_shell",
            "lib/_bundle",
            "lib/_compile",
            "lib/_display",
            "lib/_script",
            "lib/_site",
            "lib/dodo",
            "lib/exec",
            "lib/xdg",
            "lib/_container/common",
            "lib/_vm/common",
            "lib/_vm/provision",
        ],
    },
    Row {
        when: &["base64"],
        sources: &["stub/base64"],
    },
    Row {
        when: &["shell", "compress"],
        sources: &["stub/compress"],
    },
    Row {
        when: &["shell", "crypto"],
        sources: &["stub/crypto", "stub/crypto/"],
    },
    Row {
        when: &["csv"],
        sources: &["stub/csv"],
    },
    Row {
        when: &["shell", "filetype"],
        sources: &["stub/filetype"],
    },
    Row {
        when: &["glob"],
        sources: &["stub/glob"],
    },
    Row {
        when: &["shell", "http", "json", "url"],
        sources: &["stub/http"],
    },
    Row {
        when: &["shell", "http_server", "url"],
        sources: &["stub/http/_server"],
    },
    Row {
        when: &["!wasm", "http_server", "mime", "url"],
        sources: &["lib/http/server"],
    },
    Row {
        when: &[
            "!wasm",
            "http_server",
            "json",
            "mime",
            "progress",
            "regex",
            "url",
        ],
        sources: &["lib/http/mock"],
    },
    Row {
        when: &["ini"],
        sources: &["stub/ini"],
    },
    Row {
        when: &["json"],
        sources: &["stub/json"],
    },
    Row {
        when: &["shell", "mime"],
        sources: &["stub/mime"],
    },
    Row {
        when: &["shell", "patch"],
        sources: &["stub/patch"],
    },
    Row {
        when: &["progress"],
        sources: &["stub/progress"],
    },
    Row {
        when: &["rand"],
        sources: &["stub/rand"],
    },
    Row {
        when: &["regex"],
        sources: &["stub/regex"],
    },
    Row {
        when: &["!wasm", "sqlite"],
        sources: &["stub/sqlite"],
    },
    Row {
        when: &["shell", "tar"],
        sources: &["stub/tar"],
    },
    Row {
        when: &["toml"],
        sources: &["stub/toml"],
    },
    Row {
        when: &["shell", "url"],
        sources: &["stub/url"],
    },
    Row {
        when: &["!wasm", "winnet"],
        sources: &["stub/winnet"],
    },
    Row {
        when: &["!wasm", "winreg"],
        sources: &["stub/winreg"],
    },
    Row {
        when: &["!wasm", "winscm"],
        sources: &["stub/winscm"],
    },
    Row {
        when: &["xml"],
        sources: &["stub/xml"],
    },
    Row {
        when: &["yaml"],
        sources: &["stub/yaml"],
    },
    Row {
        when: &["!wasm", "json", "regex", "toml", "zip"],
        sources: &["lib/_doze/"],
    },
    Row {
        when: &["!wasm", "shlex", "url"],
        sources: &["lib/systemd"],
    },
    Row {
        when: &["shell", "json", "progress"],
        sources: &["lib/test"],
    },
    Row {
        when: &["!wasm", "base64", "rand", "regex"],
        sources: &[
            "lib/_ssh",
            "lib/_vfs",
            "lib/_wsl",
            "lib/admin",
            "lib/ssh",
            "lib/sudo",
            "lib/toolbx",
            "lib/wsl",
        ],
    },
    Row {
        when: &["!wasm", "shlex", "yaml"],
        sources: &["lib/_vm/cloud_init"],
    },
    Row {
        when: &["!wasm", "xml"],
        sources: &["lib/_vm/unattend"],
    },
    Row {
        when: &[
            "!wasm", "base64", "compress", "http", "json", "progress", "rand", "regex", "tar",
            "url", "zip",
        ],
        sources: &["lib/transfer"],
    },
    Row {
        when: &[
            "!wasm", "base64", "compress", "http", "json", "patch", "progress", "rand", "regex",
            "shlex", "tar", "url",
        ],
        sources: &["lib/docker", "lib/podman", "lib/_container/dockman"],
    },
    Row {
        when: &["!wasm", "base64", "crypto", "http", "regex", "url"],
        sources: &["lib/_release"],
    },
    Row {
        when: &[
            "!wasm", "base64", "compress", "crypto", "http", "json", "progress", "rand", "regex",
            "shlex", "tar", "url", "xml", "yaml", "zip",
        ],
        sources: &["lib/libvirt"],
    },
];

fn enabled(feature: &str) -> bool {
    let var = format!("CARGO_FEATURE_{}", feature.to_uppercase());
    env::var_os(var).is_some()
}

/// Whether the table bundles a source, by its path relative to the crate.
fn selected(path: &Path) -> bool {
    TABLE
        .iter()
        .filter(|row| {
            row.when
                .iter()
                .all(|feature| match feature.strip_prefix('!') {
                    Some(feature) => !enabled(feature),
                    None => enabled(feature),
                })
        })
        .flat_map(|row| row.sources)
        .any(|source| match source.strip_suffix('/') {
            Some(dir) => path.starts_with(dir),
            None => path == Path::new(&format!("{source}.dol")),
        })
}

/// The library modules run under the shell's prelude.
#[cfg(feature = "shell")]
fn configure(config: &mut Config<'_>) {
    bundle::shell_prelude(config);
}

/// No prelude without `shell`, which leaves its modules out.
#[cfg(not(feature = "shell"))]
fn configure(_config: &mut Config<'_>) {}

fn main() {
    let manifest_dir = Path::new(&env::var_os("CARGO_MANIFEST_DIR").unwrap()).to_owned();
    let out_dir = env::var_os("OUT_DIR").unwrap();
    let under = |root: &'static str| move |path: &Path| selected(&Path::new(root).join(path));
    let (lib, stub) = (under("lib"), under("stub"));

    // `libvirt`'s guest script goes with it.
    println!("cargo::rustc-check-cfg=cfg(provision)");
    if selected(Path::new("lib/libvirt.dol")) {
        println!("cargo::rustc-cfg=provision");
    }

    // The shell's pipelines connect stages with `proc`'s pipes, as the checks that
    // read the typelibs have them. Without `proc`, a pipe is a channel.
    let pipes = match selected(Path::new("stub/proc.dol")) {
        true => [("proc", "PipeSender"), ("proc", "PipeReceiver")],
        false => [("strand", "Sender"), ("strand", "Receiver")],
    };
    // The shell runs scripts with any input and output its protocols describe.
    // Without `shell`, a script's channels are dynamic.
    let scripts =
        selected(Path::new("stub/shell.dol")).then_some([("shell", "Input"), ("shell", "Output")]);

    bundle::bundle(&Bundle {
        roots: &[
            Root {
                dir: &manifest_dir.join("lib"),
                virtual_root: "<bundled>",
                configure,
                bytecode: true,
                select: &lib,
            },
            Root {
                dir: &manifest_dir.join("stub"),
                virtual_root: "dolang-shell-modules/stub",
                configure: |_| {},
                bytecode: false,
                select: &stub,
            },
        ],
        out_dir: Path::new(&out_dir),
        output_rs: "resources.rs",
        compile_mode: CompileMode::Module,
        name_mode: NameMode::Module,
        bytecode: Some("bundled_modules"),
        typelibs: Some(Typelibs {
            name: "typelibs",
            pipes,
            scripts,
        }),
    });

    #[cfg(feature = "entrypoints")]
    bundle::bundle(&Bundle {
        roots: &[Root {
            dir: &manifest_dir.join("entrypoint"),
            virtual_root: "<entrypoint>",
            // The entrypoints run under the shell's prelude.
            configure: bundle::shell_prelude,
            bytecode: true,
            select: &|_| true,
        }],
        out_dir: Path::new(&out_dir),
        output_rs: "entrypoints.rs",
        compile_mode: CompileMode::Script,
        name_mode: NameMode::Stem,
        bytecode: Some("bundled_entrypoints"),
        typelibs: None,
    });
}
