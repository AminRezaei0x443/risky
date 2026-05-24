//! Limit + cancellation tests.

use risky_runtime::{
    CancelToken, Limits, Module, ModuleConfig, RunOutcome, Runtime, RuntimeConfig,
};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

// A tiny ELF that loops forever (j 0). We build it by hand here.
fn looping_elf() -> Vec<u8> {
    const ENTRY: u64 = 0x10000;
    let prog: [u32; 1] = [0x0000006f]; // jal x0, 0 (loop)
    let text: Vec<u8> = prog.iter().flat_map(|w| w.to_le_bytes()).collect();
    let text_off = 0x1000usize;
    let mut out = vec![0u8; text_off + text.len()];
    out[0..4].copy_from_slice(b"\x7fELF");
    out[4] = 2;
    out[5] = 1;
    out[6] = 1;
    write_u16(&mut out, 0x10, 2);
    write_u16(&mut out, 0x12, 243);
    write_u32(&mut out, 0x14, 1);
    write_u64(&mut out, 0x18, ENTRY);
    write_u64(&mut out, 0x20, 0x40);
    write_u16(&mut out, 0x34, 64);
    write_u16(&mut out, 0x36, 56);
    write_u16(&mut out, 0x38, 1);
    let ph = 0x40;
    write_u32(&mut out, ph, 1);          // PT_LOAD
    write_u32(&mut out, ph + 4, 0x5);    // R|X
    write_u64(&mut out, ph + 8, text_off as u64);
    write_u64(&mut out, ph + 0x10, ENTRY);
    write_u64(&mut out, ph + 0x18, ENTRY);
    write_u64(&mut out, ph + 0x20, text.len() as u64);
    write_u64(&mut out, ph + 0x28, text.len() as u64);
    write_u64(&mut out, ph + 0x30, 0x1000);
    out[text_off..].copy_from_slice(&text);
    out
}
fn write_u16(b: &mut [u8], o: usize, v: u16) { b[o..o + 2].copy_from_slice(&v.to_le_bytes()); }
fn write_u32(b: &mut [u8], o: usize, v: u32) { b[o..o + 4].copy_from_slice(&v.to_le_bytes()); }
fn write_u64(b: &mut [u8], o: usize, v: u64) { b[o..o + 8].copy_from_slice(&v.to_le_bytes()); }

#[test]
fn instruction_limit_trips() {
    let module = Module::from_elf(looping_elf(), &ModuleConfig::new()).unwrap();
    let mut cfg = RuntimeConfig::default();
    cfg.limits = Limits { instruction_limit: 1000, ..Limits::default() };
    let mut rt = Runtime::instantiate(&module, cfg).unwrap();
    let outcome = rt.run();
    assert!(matches!(outcome, RunOutcome::LimitReached("instruction_limit")), "got {outcome:?}");
}

#[test]
fn cancel_token_stops_execution() {
    let module = Module::from_elf(looping_elf(), &ModuleConfig::new()).unwrap();
    let cancel = CancelToken::new();
    let cancel2 = cancel.clone();
    // Cancel after a short delay.
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(20));
        cancel2.cancel();
    });
    let mut cfg = RuntimeConfig::default();
    cfg.limits = Limits {
        instruction_limit: 0, // unlimited
        cancel: Some(cancel),
        ..Limits::default()
    };
    let mut rt = Runtime::instantiate(&module, cfg).unwrap();
    let outcome = rt.run();
    assert!(matches!(outcome, RunOutcome::LimitReached("cancelled")), "got {outcome:?}");
}

#[test]
fn wall_deadline_stops_execution() {
    let module = Module::from_elf(looping_elf(), &ModuleConfig::new()).unwrap();
    let mut cfg = RuntimeConfig::default();
    cfg.limits = Limits {
        instruction_limit: 0,
        wall_deadline: Some(Duration::from_millis(20)),
        ..Limits::default()
    };
    let mut rt = Runtime::instantiate(&module, cfg).unwrap();
    let outcome = rt.run();
    assert!(matches!(outcome, RunOutcome::LimitReached("wall_deadline")), "got {outcome:?}");
}

// Quiet unused warning when we don't use Arc — kept for future async wrappers.
#[allow(dead_code)]
fn _unused() -> Arc<()> { Arc::new(()) }
