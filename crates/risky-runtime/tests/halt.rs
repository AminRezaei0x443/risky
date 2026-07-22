//! M12.11 — hard-halt from the capability layer. With
//! `halt_on_cap_deny`, a capability denial aborts the run with
//! `RunOutcome::Halted` instead of a guest-visible `-EPERM`.

use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use risky_runtime::{
    Cap, CapCheck, CapDecision, Caps, DenyReason, Module, ModuleConfig, RunOutcome, Runtime,
    Tracer,
};

// A tiny hand-built ELF: call clock_gettime (gated on Cap::Time), then
// exit(0). Same construction pattern as tests/limits.rs.
fn clock_then_exit_elf() -> Vec<u8> {
    const ENTRY: u64 = 0x10000;
    let prog: [u32; 5] = [
        0x07100893, // addi a7, x0, 113   (clock_gettime)
        0x00000073, // ecall
        0x00000513, // addi a0, x0, 0
        0x05d00893, // addi a7, x0, 93    (exit)
        0x00000073, // ecall
    ];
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
    write_u32(&mut out, ph, 1); // PT_LOAD
    write_u32(&mut out, ph + 4, 0x5); // R|X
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

fn module() -> Module {
    Module::from_elf(clock_then_exit_elf(), &ModuleConfig::new()).unwrap()
}

#[test]
fn soft_deny_keeps_running_by_default() {
    // Default (halt_on_cap_deny = false): the denied clock_gettime
    // returns -EPERM and the guest continues to exit(0).
    let module = module();
    let mut rt = Runtime::builder().caps(Caps::empty()).build(&module).unwrap();
    let outcome = rt.run();
    assert!(matches!(outcome, RunOutcome::Exited(0)), "got {outcome:?}");
}

#[test]
fn halt_on_cap_deny_aborts_the_run() {
    let module = module();
    let mut rt = Runtime::builder()
        .caps(Caps::empty())
        .halt_on_cap_deny(true)
        .build(&module)
        .unwrap();
    let outcome = rt.run();
    match outcome {
        RunOutcome::Halted(DenyReason::NotGranted { cap_kind }) => {
            assert_eq!(cap_kind, "Time");
        }
        other => panic!("expected Halted(NotGranted(Time)), got {other:?}"),
    }
    // The offending ecall did not execute: PC still points at it.
    assert_eq!(rt.cpu().pc, 0x10000 + 4, "PC should rest on the gated ecall");
}

#[test]
fn halt_flag_with_granted_cap_runs_to_completion() {
    let module = module();
    let mut rt = Runtime::builder()
        .caps(Caps::empty().grant(Cap::Time { resolution: Duration::from_nanos(1) }))
        .halt_on_cap_deny(true)
        .build(&module)
        .unwrap();
    let outcome = rt.run();
    assert!(matches!(outcome, RunOutcome::Exited(0)), "got {outcome:?}");
}

#[test]
fn halt_happens_under_fast_and_jit_engines_too() {
    // The gate lives in the shared run_syscall path; assert the halt
    // surfaces identically from the fast interpreter and (on native
    // hosts) the JIT.
    let module = module();
    let mut rt = Runtime::builder()
        .caps(Caps::empty())
        .halt_on_cap_deny(true)
        .build(&module)
        .unwrap();
    let outcome = rt.run_fast();
    assert!(matches!(outcome, RunOutcome::Halted(_)), "fast: got {outcome:?}");

    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    {
        let mut rt = Runtime::builder()
            .caps(Caps::empty())
            .halt_on_cap_deny(true)
            .build(&module)
            .unwrap();
        let outcome = rt.run_jit();
        assert!(matches!(outcome, RunOutcome::Halted(_)), "jit: got {outcome:?}");
    }
}

/// Records the final decision the audit hook saw.
#[derive(Default)]
struct HaltRecorder {
    decisions: Mutex<Vec<String>>,
}

impl Tracer for HaltRecorder {
    fn on_cap_check(&self, op: &CapCheck, decision: &CapDecision) {
        let tag = match decision {
            CapDecision::Allow => "allow",
            CapDecision::Deny(_) => "deny",
            CapDecision::Halt(_) => "halt",
        };
        self.decisions.lock().unwrap().push(format!("{tag}:{op:?}"));
    }
}

#[test]
fn audit_hook_sees_the_escalated_halt() {
    let module = module();
    let rec = Arc::new(HaltRecorder::default());
    let mut rt = Runtime::builder()
        .caps(Caps::empty())
        .halt_on_cap_deny(true)
        .tracer(rec.clone())
        .build(&module)
        .unwrap();
    let _ = rt.run();
    let decisions = rec.decisions.lock().unwrap();
    assert_eq!(decisions.len(), 1, "one gated syscall, one audit event");
    assert!(decisions[0].starts_with("halt:"), "got {:?}", decisions[0]);
}
