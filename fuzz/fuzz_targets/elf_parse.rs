#![no_main]
//! Fuzz the ELF parser: adversarial bytes must never panic — only
//! return a typed error or a valid parse. A successful header parse is
//! followed by every table walk, so the program header, section header,
//! and symbol table bounds checks are reached directly.
use libfuzzer_sys::fuzz_target;
fuzz_target!(|data: &[u8]| {
    if let Ok(elf) = risky_elf::Elf64::parse(data) {
        let _ = elf.program_headers();
        let _ = elf.section_headers();
        let _ = elf.symbols();
        let _ = elf.function_symbols();
    }
});
