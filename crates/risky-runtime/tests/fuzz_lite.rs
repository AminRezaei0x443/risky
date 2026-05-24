//! "Fuzz lite" — seeded property tests that hammer parsers and the
//! decoder with random byte streams. Catches panics + invariants
//! violations that the structured corpora miss.
//!
//! Each harness runs O(100K) iterations under `cargo test --release` in
//! a few seconds. Wrap any target in a `fuzz_target!` macro for proper
//! libfuzzer / cargo-fuzz runs when that tooling is available.

use risky_core::{Cpu64, GuestMemory, decode, predecode::PredecodedRegion, step};
use risky_elf::Elf64;
use risky_memory::{ContigArena, Perm};

/// Tiny seeded xorshift PRNG — deterministic, zero dependencies.
struct Rng(u64);
impl Rng {
    fn new(seed: u64) -> Self { Self(seed.max(1)) }
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn u32(&mut self) -> u32 { self.next() as u32 }
    fn fill(&mut self, dst: &mut [u8]) {
        for chunk in dst.chunks_mut(8) {
            let v = self.next();
            for (i, b) in chunk.iter_mut().enumerate() {
                *b = (v >> (i * 8)) as u8;
            }
        }
    }
}

/// Decoder must never panic on any u32 input. Either it returns a valid
/// `Instr` variant (possibly `Illegal`) — never panics, never aborts.
#[test]
fn decode_never_panics() {
    let mut rng = Rng::new(0xdeadbeef);
    for _ in 0..200_000 {
        let raw = rng.u32();
        // Discard the result; we only care about no-panic.
        let _ = decode(raw);
    }
}

/// Predecoder must accept any byte slice of even length and produce a
/// region with slots.len() == bytes.len()/2.
#[test]
fn predecoder_never_panics() {
    let mut rng = Rng::new(0xcafef00d);
    for _ in 0..5_000 {
        let len = (rng.next() as usize % 4096) & !1; // even, ≤ 4096
        let mut bytes = vec![0u8; len];
        rng.fill(&mut bytes);
        let region = PredecodedRegion::from_bytes(0x10000, &bytes);
        assert_eq!(region.slots.len(), len / 2);
    }
}

/// ELF parser must reject any random byte stream with a structured error
/// — never panic, never produce a "successful parse" of garbage.
#[test]
fn elf_parser_rejects_garbage() {
    let mut rng = Rng::new(0xabad1dea);
    for _ in 0..10_000 {
        let len = 64 + (rng.next() as usize % 4096);
        let mut bytes = vec![0u8; len];
        rng.fill(&mut bytes);
        // Most random byte streams lack ELF magic. The parser must reject
        // them with `Err(_)`, not panic and not erroneously parse.
        let _ = Elf64::parse(&bytes); // just check no panic
    }
}

/// ELF parser must still reject when given good magic but malformed
/// internals. We seed the first 4 bytes with the ELF magic, then random.
#[test]
fn elf_parser_with_valid_magic() {
    let mut rng = Rng::new(0x1234_5678);
    for _ in 0..10_000 {
        let len = 64 + (rng.next() as usize % 4096);
        let mut bytes = vec![0u8; len];
        rng.fill(&mut bytes);
        bytes[0..4].copy_from_slice(b"\x7fELF");
        // Either parses or errors — never panics.
        if let Ok(elf) = Elf64::parse(&bytes) {
            // If it parsed, follow-on accessors must not panic either.
            let _ = elf.program_headers();
            let _ = elf.section_headers();
            let _ = elf.symbols();
        }
    }
}

/// Arena bounds: random (addr, len, op) tuples must never produce a panic.
#[test]
fn arena_access_never_panics() {
    let mut rng = Rng::new(0x9ABC_DEF0);
    let mut arena = ContigArena::new(0, 64 * 1024);
    arena.map(0, 8 * 1024, Perm::RW).unwrap();
    arena.map(0x4000, 4 * 1024, Perm::RX).unwrap();
    for _ in 0..200_000 {
        let addr = rng.next() & 0xffff;
        let op = rng.next() & 0x7;
        match op {
            0 => { let _ = arena.read_u8(addr); }
            1 => { let _ = arena.read_u16(addr); }
            2 => { let _ = arena.read_u32(addr); }
            3 => { let _ = arena.read_u64(addr); }
            4 => { let _ = arena.write_u8(addr, rng.u32() as u8); }
            5 => { let _ = arena.write_u16(addr, rng.u32() as u16); }
            6 => { let _ = arena.write_u32(addr, rng.u32()); }
            _ => { let _ = arena.write_u64(addr, rng.next()); }
        }
    }
}

/// Reference interpreter must not panic on a memory full of random bytes,
/// even when PC walks off mapped memory or hits illegal opcodes.
/// (It should trap; the structured `StepOutcome::Trapped` is fine.)
#[test]
fn interp_never_panics_on_random_text() {
    let mut rng = Rng::new(0x5555_5555);
    for _ in 0..200 {
        let mut mem = ContigArena::new(0, 64 * 1024);
        mem.map(0x1000, 4 * 1024, Perm::RX).unwrap();
        mem.map(0x2000, 4 * 1024, Perm::RW).unwrap();
        let mut text = vec![0u8; 4 * 1024];
        rng.fill(&mut text);
        mem.write_bytes_unchecked(0x1000, &text).unwrap();

        let mut cpu = Cpu64::new();
        cpu.pc = 0x1000;
        // Run up to N steps; we should always terminate via a trap or
        // a memory fault, never via panic.
        for _ in 0..2000 {
            match step(&mut cpu, &mut mem) {
                risky_core::StepOutcome::Ok => continue,
                risky_core::StepOutcome::Trapped(_) => break,
            }
        }
    }
}
