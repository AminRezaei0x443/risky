//! M13.3 — capability auditing via the Tracer hook. The `on_cap_check`
//! callback fires for every consultation of the capability Mediator,
//! letting embedders build an audit log of which caps a plugin
//! touched.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;

use risky_runtime::{
    Cap, CapCheck, CapDecision, Caps, DenyReason, Module, ModuleConfig, Runtime, Tracer,
};

fn load_callable() -> Option<Arc<Module>> {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../elfs/bench/target/riscv64imac-unknown-none-elf/release/callable");
    if !p.exists() {
        eprintln!("skip: {p:?} not built");
        return None;
    }
    Some(Arc::new(
        Module::from_elf(std::fs::read(&p).unwrap(), &ModuleConfig::new()).unwrap(),
    ))
}

/// Records every cap-check event for assertion.
#[derive(Default)]
struct CapAuditTracer {
    events: Mutex<Vec<(String, String)>>, // (op_kind, decision_kind)
}

impl Tracer for CapAuditTracer {
    fn on_cap_check(&self, op: &CapCheck, decision: &CapDecision) {
        let op_kind = match op {
            CapCheck::MemAlloc { .. } => "MemAlloc",
            CapCheck::Syscall { .. } => "Syscall",
        };
        let decision_kind = match decision {
            CapDecision::Allow => "Allow".to_string(),
            CapDecision::Deny(DenyReason::NotGranted { cap_kind }) => {
                format!("Deny(NotGranted({cap_kind}))")
            }
            CapDecision::Deny(DenyReason::OutOfScope { .. }) => "Deny(OutOfScope)".to_string(),
            CapDecision::Halt(r) => format!("Halt({r})"),
        };
        self.events.lock().unwrap().push((op_kind.to_string(), decision_kind));
    }
}

#[test]
fn tracer_observes_allow_on_host_alloc() {
    let Some(module) = load_callable() else { return };
    let audit = Arc::new(CapAuditTracer::default());
    let mut rt = Runtime::builder()
        .caps(
            Caps::empty()
                .grant(Cap::Mem { read: 0..u64::MAX, write: 0..u64::MAX }),
        )
        .tracer(audit.clone())
        .build(&module)
        .unwrap();
    let addr = rt.host_alloc(128).unwrap();
    rt.host_free(addr, 128);

    let events = audit.events.lock().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0], ("MemAlloc".to_string(), "Allow".to_string()));
}

#[test]
fn tracer_observes_deny_on_host_alloc() {
    let Some(module) = load_callable() else { return };
    let audit = Arc::new(CapAuditTracer::default());
    let mut rt = Runtime::builder()
        .caps(Caps::empty()) // no Cap::Mem → denied
        .tracer(audit.clone())
        .build(&module)
        .unwrap();
    let r = rt.host_alloc(128);
    assert!(r.is_err());

    let events = audit.events.lock().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0],
        ("MemAlloc".to_string(), "Deny(NotGranted(Mem))".to_string()),
    );
}

#[test]
fn audit_trail_for_multiple_calls() {
    // A single tracer captures the full sequence across many calls.
    let Some(module) = load_callable() else { return };
    let audit = Arc::new(CapAuditTracer::default());
    let mut rt = Runtime::builder()
        .caps(
            Caps::empty()
                .grant(Cap::Mem { read: 0..u64::MAX, write: 0..u64::MAX }),
        )
        .tracer(audit.clone())
        .build(&module)
        .unwrap();
    for n in [16, 32, 64, 128] {
        let a = rt.host_alloc(n).unwrap();
        rt.host_free(a, n);
    }
    let events = audit.events.lock().unwrap();
    assert_eq!(events.len(), 4);
    assert!(events.iter().all(|e| e.1 == "Allow"));
}

#[test]
fn no_tracer_means_no_overhead_observation() {
    // Sanity: a Runtime with no tracer attached doesn't break gating.
    // The Mediator still enforces; only the audit hook is silent.
    let Some(module) = load_callable() else { return };
    let mut rt = Runtime::builder()
        .caps(Caps::empty())
        .build(&module)
        .unwrap();
    assert!(rt.host_alloc(64).is_err()); // still denied
}
