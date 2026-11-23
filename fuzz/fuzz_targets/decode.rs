#![no_main]
//! Exercise arbitrary standard words and compressed halfwords.
use libfuzzer_sys::fuzz_target;
fuzz_target!(|data: &[u8]| {
    if data.len() >= 4 {
        let raw = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
        let _ = risky_core::decode::decode(raw);
    }
    if data.len() >= 2 {
        let c = u16::from_le_bytes([data[0], data[1]]);
        let word = risky_core::rvc::decompress(c);
        if word != 0 {
            assert_eq!(word & 3, 3);
            assert!(!matches!(risky_core::decode(word), risky_core::Instr::Illegal));
        }
    }
});
