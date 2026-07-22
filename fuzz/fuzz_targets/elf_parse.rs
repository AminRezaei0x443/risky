#![no_main]
//! Fuzz the ELF parser: adversarial bytes must never panic — only
//! return a typed error or a valid parse.
use libfuzzer_sys::fuzz_target;
fuzz_target!(|data: &[u8]| {
    let _ = risky_elf::Elf64::parse(data);
});
