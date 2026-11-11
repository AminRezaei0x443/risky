#![no_main]
//! Fuzz the instruction decoder + RVC decompressor: no panic on any
//! 32-bit word / 16-bit compressed halfword.
use libfuzzer_sys::fuzz_target;
fuzz_target!(|data: &[u8]| {
    if data.len() >= 4 {
        let raw = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
        let _ = risky_core::decode::decode(raw);
    }
    if data.len() >= 2 {
        let c = u16::from_le_bytes([data[0], data[1]]);
        let _ = risky_core::rvc::decompress(c);
    }
});
