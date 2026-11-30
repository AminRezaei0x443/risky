//! The pre-laid-out `.risky` format — `to_risky` / `from_risky`.

use risky_runtime::{Caps, Module, ModuleConfig, RunOutcome, Runtime, RuntimeConfig};
use std::path::PathBuf;

fn hello_bytes() -> Option<Vec<u8>> {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../elfs/hello/target/riscv64imac-unknown-none-elf/release/hello");
    if !p.exists() {
        eprintln!("skip: {p:?} not built");
        return None;
    }
    Some(std::fs::read(&p).unwrap())
}

fn run_hello(module: &Module) -> (RunOutcome, Vec<u8>) {
    let mut rt = Runtime::instantiate(
        module,
        RuntimeConfig::default().with_caps(Caps::permissive_legacy()),
    )
    .unwrap();
    rt.syscalls.passthrough_io = false;
    let outcome = rt.run();
    (outcome, rt.syscalls.captured_stdout.clone())
}

#[test]
fn risky_roundtrip_runs_identically() {
    let Some(bytes) = hello_bytes() else { return };
    let from_elf = Module::from_elf(bytes, &ModuleConfig::new()).unwrap();
    let (elf_outcome, elf_out) = run_hello(&from_elf);
    assert!(matches!(elf_outcome, RunOutcome::Exited(0)));

    // Compile to .risky, reload skipping parse + predecode, run again.
    let blob = from_elf.to_risky();
    assert_eq!(&blob[..8], b"RISKYv01");
    let from_risky = Module::from_risky(&blob, &ModuleConfig::new()).unwrap();

    assert_eq!(from_risky.entry(), from_elf.entry());
    let (risky_outcome, risky_out) = run_hello(&from_risky);
    assert!(matches!(risky_outcome, RunOutcome::Exited(0)));
    assert_eq!(risky_out, elf_out, "output must match from_elf");
    assert_eq!(risky_out, b"hello from risky\n");
}

#[test]
fn risky_bad_magic_is_rejected() {
    use risky_runtime::ModuleError;
    let err = Module::from_risky(b"not a risky blob", &ModuleConfig::new());
    assert!(matches!(err, Err(ModuleError::RiskyFormat)));
}

/// postcard's unsigned varint.
fn varint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

/// A `.risky` image with no symbols, the given segment list, and `elf`.
fn image(segments: &[(u64, u64, u64)], elf: &[u8]) -> Vec<u8> {
    let mut out = b"RISKYv01".to_vec();
    varint(&mut out, 0x10000); // entry
    varint(&mut out, 0x1000); // page_size
    varint(&mut out, 0); // symbols
    varint(&mut out, segments.len() as u64);
    for &(a, b, c) in segments {
        varint(&mut out, a);
        varint(&mut out, b);
        varint(&mut out, c);
    }
    varint(&mut out, elf.len() as u64);
    out.extend_from_slice(elf);
    out
}

/// A static ELF with one executable segment of 8 bytes at file offset 0x80.
fn tiny_elf() -> Vec<u8> {
    let mut o = vec![0u8; 0x88];
    o[0..4].copy_from_slice(b"\x7fELF");
    o[4] = 2;
    o[5] = 1;
    o[6] = 1;
    o[0x10] = 2;
    o[0x12] = 243;
    o[0x14] = 1;
    o[0x18..0x20].copy_from_slice(&0x10000u64.to_le_bytes());
    o[0x20] = 0x40;
    o[0x34] = 64;
    o[0x36] = 56;
    o[0x38] = 1;
    o[0x40] = 1; // PT_LOAD
    o[0x44] = 5; // R + X
    o[0x48..0x50].copy_from_slice(&0x80u64.to_le_bytes());
    o[0x50..0x58].copy_from_slice(&0x10000u64.to_le_bytes());
    o[0x58..0x60].copy_from_slice(&0x10000u64.to_le_bytes());
    o[0x60..0x68].copy_from_slice(&8u64.to_le_bytes());
    o[0x68..0x70].copy_from_slice(&8u64.to_le_bytes());
    o
}

/// Found by the `risky_image` fuzz target: the segment list decides which
/// bytes are predecoded, so one that differs from the ELF's program headers
/// would let the predecoded and JIT engines run code the loader never maps.
#[test]
fn segment_ranges_must_match_the_elf() {
    let elf = tiny_elf();
    let cfg = ModuleConfig::new();
    let good = image(&[(0x10000, 0x80, 8)], &elf);
    let module = Module::from_risky(&good, &cfg).unwrap();
    assert_eq!(module.to_risky(), good);
    for bad in [
        vec![(0x10000, 0x80, 4)],                     // shorter
        vec![(0x20000, 0x80, 8)],                     // elsewhere
        vec![(0x10000, 0x40, 8)],                     // other bytes
        vec![],                                       // missing
        vec![(0x10000, 0x80, 8), (0x10008, 0x80, 8)], // extra
    ] {
        assert!(Module::from_risky(&image(&bad, &elf), &cfg).is_err(), "{bad:?} accepted");
    }
}
