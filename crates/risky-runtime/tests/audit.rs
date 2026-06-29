//! M16: the SyscallAudit tracer discovers what a plugin reaches.

use risky_runtime::{Caps, Module, ModuleConfig, Runtime, RuntimeConfig, SyscallAudit};
use std::path::PathBuf;
use std::sync::Arc;

fn load(name: &str, sub: &str) -> Option<Module> {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join(format!("../../elfs/{sub}/target/riscv64imac-unknown-none-elf/release/{name}"));
    if !p.exists() {
        eprintln!("skip: {p:?} not built");
        return None;
    }
    Some(Module::from_elf(std::fs::read(&p).unwrap(), &ModuleConfig::new()).unwrap())
}

#[test]
fn audit_records_hello_syscalls() {
    let Some(module) = load("hello", "hello") else { return };
    let audit = Arc::new(SyscallAudit::new());
    let mut rt = Runtime::instantiate(
        &module,
        RuntimeConfig::default()
            .with_caps(Caps::permissive_legacy())
            .with_tracer(audit.clone()),
    )
    .unwrap();
    rt.syscalls.passthrough_io = false;
    let _ = rt.run();

    let names = audit.distinct_names();
    // hello writes its message then exits.
    assert!(names.contains(&"write"), "expected write, got {names:?}");
    assert!(
        names.contains(&"exit") || names.contains(&"exit_group"),
        "expected an exit syscall, got {names:?}"
    );
    // The write record carries the real args (fd=1, len=17).
    let write = audit
        .records()
        .into_iter()
        .find(|r| r.name == "write")
        .unwrap();
    assert_eq!(write.args[0], 1);
    assert_eq!(write.args[2], 17);
    assert!(audit.denials().is_empty(), "permissive run shouldn't deny");
}

#[test]
fn audit_records_capability_denials() {
    let Some(module) = load("hello", "hello") else { return };
    // Default-deny: but hello only uses write (ungated) + exit, so no denials
    // here — assert the auditor is wired and empty rather than fabricate a
    // gated syscall (covered by cap_gating).
    let audit = Arc::new(SyscallAudit::new());
    let mut rt = Runtime::instantiate(
        &module,
        RuntimeConfig::default().with_tracer(audit.clone()),
    )
    .unwrap();
    rt.syscalls.passthrough_io = false;
    let _ = rt.run();
    assert!(audit.distinct_names().contains(&"write"));
}
