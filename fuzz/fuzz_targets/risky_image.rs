#![no_main]
//! Fuzz `.risky` module images (`Module::from_risky`).
//!
//! An accepted image must produce a module whose own `.risky` encoding is
//! accepted again and is stable: encoding the reloaded module gives the same
//! bytes. Rejected images must return an error, never panic.
use libfuzzer_sys::fuzz_target;
use risky_runtime::{Module, ModuleConfig};

fuzz_target!(|data: &[u8]| {
    let cfg = ModuleConfig::new();
    let Ok(module) = Module::from_risky(data, &cfg) else {
        return;
    };
    let once = module.to_risky();
    let again = Module::from_risky(&once, &cfg).expect("a module's own image is rejected");
    assert_eq!(again.to_risky(), once, "the .risky encoding is not stable");
});
