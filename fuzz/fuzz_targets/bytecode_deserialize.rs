#![no_main]

use dolang_bytecode::file::FuncDebugTable;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(content) = dolang_bytecode::file::deserialize(data) {
        let index = &content.index;
        assert!(!index.functab.content.is_empty());
        let main = content.main(data);
        assert!(index.functab.content.iter().all(|entry| {
            main.get(entry.func.bytecode.clone())
                .is_some_and(|b| !b.is_empty())
        }));
        // Debug information decodes lazily; a fault only makes it absent
        let debug = content.debug(data);
        let functab = &index.functab.content;
        if let Ok(table) = FuncDebugTable::decode(debug, &index.funcdebugtab, functab.len()) {
            assert!(table.content.is_empty() || table.content.len() == functab.len());
            for (entry, func) in table.content.iter().zip(functab) {
                let _ = entry.decode_sourcemap(debug, func.func.bytecode.len());
            }
        }
    }
});
