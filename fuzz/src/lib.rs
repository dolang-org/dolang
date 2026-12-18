//! Fixtures the fuzz targets share with their seed generators

use std::{path::Path, sync::LazyLock};

use dolang_compile::{Config, Mode, Unit};

/// A module whose typelib seeds the typelib fuzzer, and a script importing it
/// as `lib`
pub struct Fixture {
    pub name: &'static str,
    pub module: &'static str,
    pub script: &'static str,
}

macro_rules! fixture {
    ($name:literal) => {
        Fixture {
            name: $name,
            module: include_str!(concat!("../seeds/typelib/", $name, ".dol")),
            script: include_str!(concat!("../seeds/typelib/", $name, ".script.dol")),
        }
    };
}

/// The typelib fuzzer's fixtures. A typelib input begins with a byte selecting
/// the script that imports it, modulo their number.
pub const FIXTURES: &[Fixture] = &[fixture!("module"), fixture!("decorated"), fixture!("rich")];

/// `std` as the shell declares it
pub static STD: LazyLock<Unit<'static>> = LazyLock::new(|| {
    compile(
        include_str!("../../dolang-shell-modules/stub/std.dol"),
        Mode::Module { name: "std".into() },
    )
});

/// Compile `source` for type checking.
pub fn compile<'a>(source: &'a str, mode: Mode<'a>) -> Unit<'a> {
    let mut config = Config::new();
    config.typecheck(true).mode(mode);
    config.unit(Path::new("lib.dol"), source)
}
