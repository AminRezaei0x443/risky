#![no_main]
//! Fuzz Module::from_elf: the full parse+predecode pipeline on
//! adversarial guest ELF bytes must never panic.
use libfuzzer_sys::fuzz_target;
use risky_runtime::{Module, ModuleConfig};
fuzz_target!(|data: &[u8]| {
    let _ = Module::from_elf(data.to_vec(), &ModuleConfig::new());
});
