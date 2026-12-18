#![no_main]

use dolang_compile::{
    Mode,
    typeck::{Check, Typelib},
};
use dolang_fuzz::{FIXTURES, STD, compile};
use libfuzzer_sys::fuzz_target;

// A typelib must fail to read, or be one the checker handles without panicking
fuzz_target!(|data: &[u8]| {
    let Some((&select, bytes)) = data.split_first() else {
        return;
    };
    let fixture = &FIXTURES[usize::from(select) % FIXTURES.len()];
    let Ok(typelib) = Typelib::read(bytes) else {
        return;
    };
    let script = compile(fixture.script, Mode::Script);
    let mut builder = Check::new();
    if builder.typelib(&typelib).is_err() {
        return;
    }
    builder.unit(&STD).unwrap();
    builder.unit(&script).unwrap();
    let check = builder.run();
    check.smoke();
    for diag in check.diagnostics() {
        let _ = diag.message().to_string();
    }
});
