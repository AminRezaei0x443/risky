//! M31.2/3 — deterministic record & replay.

use risky_runtime::{
    Engine, Module, ModuleConfig, ReplayVerdict, RuntimeConfig, record, replay,
};

// A tiny ELF that loops forever (`jal x0, 0`). Under an instruction limit it
// retires a deterministic number of instructions and stops — a hermetic,
// perfectly reproducible guest for exercising record/replay.
fn looping_elf() -> Vec<u8> {
    const ENTRY: u64 = 0x10000;
    let text: Vec<u8> = 0x0000_006fu32.to_le_bytes().to_vec();
    let text_off = 0x1000usize;
    let mut out = vec![0u8; text_off + text.len()];
    out[0..4].copy_from_slice(b"\x7fELF");
    out[4] = 2;
    out[5] = 1;
    out[6] = 1;
    w16(&mut out, 0x10, 2);
    w16(&mut out, 0x12, 243);
    w32(&mut out, 0x14, 1);
    w64(&mut out, 0x18, ENTRY);
    w64(&mut out, 0x20, 0x40);
    w16(&mut out, 0x34, 64);
    w16(&mut out, 0x36, 56);
    w16(&mut out, 0x38, 1);
    let ph = 0x40;
    w32(&mut out, ph, 1);
    w32(&mut out, ph + 4, 0x5);
    w64(&mut out, ph + 8, text_off as u64);
    w64(&mut out, ph + 0x10, ENTRY);
    w64(&mut out, ph + 0x18, ENTRY);
    w64(&mut out, ph + 0x20, text.len() as u64);
    w64(&mut out, ph + 0x28, text.len() as u64);
    w64(&mut out, ph + 0x30, 0x1000);
    out[text_off..].copy_from_slice(&text);
    out
}
fn w16(b: &mut [u8], o: usize, v: u16) { b[o..o + 2].copy_from_slice(&v.to_le_bytes()); }
fn w32(b: &mut [u8], o: usize, v: u32) { b[o..o + 4].copy_from_slice(&v.to_le_bytes()); }
fn w64(b: &mut [u8], o: usize, v: u64) { b[o..o + 8].copy_from_slice(&v.to_le_bytes()); }

fn cfg() -> RuntimeConfig {
    let mut c = RuntimeConfig::default();
    c.limits.instruction_limit = 5000;
    c.engine = Engine::Reference; // exact instret — deterministic by construction
    c
}

#[test]
fn replay_reproduces_recording() {
    let module = Module::from_elf(looping_elf(), &ModuleConfig::new()).unwrap();
    let rec = record(&module, cfg, "loop");
    assert_eq!(rec.instret, 5000, "reference engine stops exactly at the limit");
    assert_ne!(rec.audit_head, [0u8; 32]);
    // Re-running reproduces output, instret, code, and the audit-chain head.
    assert_eq!(replay(&module, cfg, &rec, "loop"), ReplayVerdict::Match);
}

#[test]
fn replay_detects_divergence() {
    let module = Module::from_elf(looping_elf(), &ModuleConfig::new()).unwrap();
    let rec = record(&module, cfg, "loop");

    let mut bad_instret = rec.clone();
    bad_instret.instret += 1;
    assert_eq!(
        replay(&module, cfg, &bad_instret, "loop"),
        ReplayVerdict::Diverged("instret")
    );

    let mut bad_head = rec.clone();
    bad_head.audit_head[0] ^= 0xff;
    assert_eq!(
        replay(&module, cfg, &bad_head, "loop"),
        ReplayVerdict::Diverged("audit_head")
    );
}

#[test]
fn different_config_diverges() {
    let module = Module::from_elf(looping_elf(), &ModuleConfig::new()).unwrap();
    let rec = record(&module, cfg, "loop");
    // A different instruction budget produces a different instret -> divergence.
    fn cfg_short() -> RuntimeConfig {
        let mut c = RuntimeConfig::default();
        c.limits.instruction_limit = 2500;
        c.engine = Engine::Reference;
        c
    }
    assert_eq!(
        replay(&module, cfg_short, &rec, "loop"),
        ReplayVerdict::Diverged("instret")
    );
}
