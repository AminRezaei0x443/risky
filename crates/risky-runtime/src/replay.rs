//! Deterministic record and replay.
//!
//! [`record`] runs a guest once and captures a [`Recording`]: its output,
//! retired-instruction count, and the tamper-evident audit-chain head.
//! [`replay`] re-runs the same guest and asserts it reproduces that recording
//! bit-for-bit. For a deterministic configuration (a seeded [`RngSource`](crate::RngSource), no
//! wall-clock reads) this is exact — which is exactly the re-execution a
//! blockchain validator performs, and the "replay the exact run in front of the
//! security team" property the capsule product promises.
//!
//! The caller supplies a `make_cfg` closure that builds a *fresh*
//! [`RuntimeConfig`] each call, so record and replay run identical setups. A
//! divergence in output, instret, or audit head is located by
//! [`ReplayVerdict`].

use std::sync::Arc;

use crate::audit_chain::{AuditEvent, AuditLog};
use crate::{Module, RunOutcome, Runtime, RuntimeConfig};

/// A captured deterministic run.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Recording {
    /// Tool / capsule name recorded in the audit invocation event.
    pub name: String,
    /// Captured stdout.
    pub output: Vec<u8>,
    /// Retired instructions.
    pub instret: u64,
    /// Audit-chain head hash.
    pub audit_head: [u8; 32],
    /// Outcome code.
    pub code: i64,
}

/// The result of comparing a replay to its recording.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ReplayVerdict {
    /// The replay reproduced the recording exactly.
    Match,
    /// The replay diverged in the named field.
    Diverged(&'static str),
}

fn code_of(o: &RunOutcome) -> i64 {
    match o {
        RunOutcome::Exited(c) => i64::from(*c),
        RunOutcome::Halted(_) => -3,
        RunOutcome::LimitReached(_) => -2,
        _ => -1,
    }
}

fn run_once<F: Fn() -> RuntimeConfig>(module: &Module, make_cfg: F, name: &str) -> Recording {
    let mut cfg = make_cfg();
    let granted = cfg.caps.iter().count() as u32;
    let audit = Arc::new(AuditLog::new());
    audit.record(AuditEvent::Invocation { name: name.to_string(), granted_caps: granted });
    cfg.tracer = Some(audit.clone());

    let mut rt = Runtime::instantiate(module, cfg).expect("instantiate");
    rt.syscalls.passthrough_io = false;
    let outcome = rt.run();
    let output = rt.syscalls.captured_stdout.clone();
    let instret = rt.cpu().instret;
    audit.record(AuditEvent::Outcome { code: code_of(&outcome), instret });

    Recording {
        name: name.to_string(),
        output,
        instret,
        audit_head: audit.head(),
        code: code_of(&outcome),
    }
}

/// Run the guest once and capture a [`Recording`].
pub fn record<F: Fn() -> RuntimeConfig>(module: &Module, make_cfg: F, name: &str) -> Recording {
    run_once(module, make_cfg, name)
}

/// Re-run the guest and compare against `rec`. Returns [`ReplayVerdict::Match`]
/// on an exact reproduction, else the first field that diverged.
#[must_use]
pub fn replay<F: Fn() -> RuntimeConfig>(
    module: &Module,
    make_cfg: F,
    rec: &Recording,
    name: &str,
) -> ReplayVerdict {
    let got = run_once(module, make_cfg, name);
    if got.instret != rec.instret {
        return ReplayVerdict::Diverged("instret");
    }
    if got.output != rec.output {
        return ReplayVerdict::Diverged("output");
    }
    if got.code != rec.code {
        return ReplayVerdict::Diverged("code");
    }
    if got.audit_head != rec.audit_head {
        return ReplayVerdict::Diverged("audit_head");
    }
    ReplayVerdict::Match
}
