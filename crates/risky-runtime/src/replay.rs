//! Record a run and check that a re-run reproduces it (`audit` and `linux`
//! features).
//!
//! [`record`] runs a guest once and returns a [`Recording`] of its captured
//! stdout, retired-instruction count, outcome code, and audit-chain head.
//! [`replay`] runs it again and reports the first of those that differs.
//!
//! Both use [`Runtime::instantiate`] (a fresh `LinuxLike` handler with an
//! empty virtual filesystem and `passthrough_io` off) and the **reference
//! interpreter** ([`Runtime::run`]), whatever engine `make_cfg` selects. Any
//! tracer in the configuration is replaced by the recording's [`AuditLog`].
//! `LinuxLike`'s clock and `getrandom` return zeros, so runs with this
//! handler are reproducible unless the guest depends on something else, such
//! as the wall-clock limit. Stderr and final memory are not compared.

use std::sync::Arc;

use crate::audit_chain::{AuditEvent, AuditLog};
use crate::{Module, RunOutcome, Runtime, RuntimeConfig};

/// Observations from one run by [`record`] or [`replay`].
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Recording {
    /// Name stored in the first audit record ([`AuditEvent::Invocation`]).
    pub name: String,
    /// Captured guest stdout.
    pub output: Vec<u8>,
    /// Retired instructions at the end of the run.
    pub instret: u64,
    /// Head of the run's audit chain: an `Invocation` record, then the
    /// tracer events, then an `Outcome` record.
    pub audit_head: [u8; 32],
    /// The exit code for [`RunOutcome::Exited`]; `-2` for `LimitReached`,
    /// `-3` for `Halted`, and `-1` for any other outcome.
    pub code: i64,
}

/// Result of [`replay`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ReplayVerdict {
    /// `instret`, `output`, `code`, and `audit_head` all matched.
    Match,
    /// The first field that differed, checked in the order `"instret"`,
    /// `"output"`, `"code"`, `"audit_head"`.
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

/// Run `module` once with `make_cfg()` and return what was observed.
///
/// See the module docs for how the runtime is configured.
///
/// # Panics
///
/// Panics if runtime construction fails, for example when the manifest is
/// not satisfied or the ELF does not fit the configured memory.
pub fn record<F: Fn() -> RuntimeConfig>(module: &Module, make_cfg: F, name: &str) -> Recording {
    run_once(module, make_cfg, name)
}

/// Run `module` again with `make_cfg()` and compare the result with `rec`.
///
/// `name` is part of the audit chain, so it must equal the name used for
/// `rec`, or the verdict is `Diverged("audit_head")`.
///
/// # Panics
///
/// Panics if runtime construction fails, as for [`record`].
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
