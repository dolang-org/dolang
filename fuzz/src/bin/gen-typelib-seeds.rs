use std::{fs, path::PathBuf};

use dolang_compile::{Mode, diag::Severity, typeck::Check};
use dolang_fuzz::{FIXTURES, STD, compile};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let fuzz_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let repo_dir = fuzz_dir
        .parent()
        .ok_or("fuzz crate should be inside the repository root")?;
    let corpus_dir = repo_dir.join("target/fuzz-corpus/typelib_check");
    fs::create_dir_all(&corpus_dir)?;

    for (index, fixture) in FIXTURES.iter().enumerate() {
        let unit = compile(fixture.module, Mode::Module { name: "lib".into() });
        let mut builder = Check::new();
        builder.typelibs(true);
        let id = builder.unit(&unit)?;
        builder.unit(&STD)?;
        let check = builder.run();
        // Lints and warnings are welcome; the fixtures exercise what they record
        let errors: Vec<_> = (unit.diagnostics().collect::<Vec<_>>().iter())
            .chain(
                check
                    .diagnostics()
                    .filter(|diag| diag.span().unit() == Some(id)),
            )
            .filter(|diag| diag.severity() == Severity::Error)
            .map(|diag| diag.message().to_string())
            .collect();
        if !errors.is_empty() {
            return Err(format!("fixture `{}` has errors: {errors:?}", fixture.name).into());
        }
        // The byte selecting the fixture's script, then its typelib
        let mut seed = vec![u8::try_from(index)?];
        check.typelib(id, &mut seed)?;
        fs::write(corpus_dir.join(fixture.name), seed)?;
    }

    Ok(())
}
