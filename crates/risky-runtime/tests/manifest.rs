//! M13.4 — Manifest validation. Plugins declare required caps; the
//! host's granted caps are checked at instantiate. Missing kinds fail
//! fast.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use risky_runtime::{
    Cap, Caps, FileOps, Manifest, ManifestError, Module, ModuleConfig, PathPattern, RngSource,
    Runtime, RuntimeError,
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

#[test]
fn empty_manifest_validates_against_empty_caps() {
    // No requirements, no grants — vacuously satisfied.
    let m = Manifest::empty();
    assert!(m.validate(&Caps::empty()).is_ok());
}

#[test]
fn manifest_missing_cap_fails() {
    // Required Cap::File, granted nothing → fail.
    let m = Manifest::empty().requires(Cap::File {
        paths: vec![PathPattern::Prefix("/tmp/safe/".into())],
        ops: FileOps::READ,
    });
    let r = m.validate(&Caps::empty());
    match r {
        Err(ManifestError::Unsatisfied { cap_kind }) => assert_eq!(cap_kind, "File"),
        other => panic!("expected Unsatisfied(File), got {other:?}"),
    }
}

#[test]
fn manifest_kind_only_check_ignores_scope() {
    // M13.4 v1 is kind-only. A required File-with-/tmp/safe is
    // satisfied by any File grant, even one with a different path —
    // the scope check is M13.x.
    let m = Manifest::empty().requires(Cap::File {
        paths: vec![PathPattern::Prefix("/tmp/safe/".into())],
        ops: FileOps::READ,
    });
    let granted = Caps::empty().grant(Cap::File {
        paths: vec![PathPattern::Prefix("/var/log/".into())],
        ops: FileOps::ALL,
    });
    assert!(m.validate(&granted).is_ok());
}

#[test]
fn manifest_with_multiple_requirements() {
    let m = Manifest::empty()
        .requires(Cap::Cycles { max: 1_000_000 })
        .requires(Cap::Time { resolution: Duration::from_millis(1) })
        .requires(Cap::Rng { source: RngSource::HostEntropy });
    // Granted Cycles + Time but missing Rng → fail with Rng.
    let granted = Caps::empty()
        .grant(Cap::Cycles { max: u64::MAX })
        .grant(Cap::Time { resolution: Duration::from_nanos(1) });
    match m.validate(&granted) {
        Err(ManifestError::Unsatisfied { cap_kind }) => assert_eq!(cap_kind, "Rng"),
        other => panic!("expected Unsatisfied(Rng), got {other:?}"),
    }
    // Add Rng → ok.
    let granted = granted.grant(Cap::Rng { source: RngSource::HostEntropy });
    assert!(m.validate(&granted).is_ok());
}

#[test]
fn instantiate_fails_fast_on_manifest_mismatch() {
    let Some(module) = load_callable() else { return };
    let manifest = Manifest::empty().requires(Cap::Net {
        dial: vec![],
        listen: vec![],
    });
    let result = Runtime::builder()
        .caps(Caps::empty()) // no Net granted
        .manifest(manifest)
        .build(&module);
    let err = result.err().expect("manifest mismatch should fail");
    match err {
        RuntimeError::ManifestUnsatisfied(ManifestError::Unsatisfied { cap_kind }) => {
            assert_eq!(cap_kind, "Net");
        }
        other => panic!("expected ManifestUnsatisfied(Net), got {other:?}"),
    }
}

#[test]
fn instantiate_succeeds_when_manifest_satisfied() {
    let Some(module) = load_callable() else { return };
    let manifest = Manifest::empty().requires(Cap::Mem {
        read: 0..1024,
        write: 0..1024,
    });
    // M13.6: default caps are now empty, so the granted set must satisfy the
    // manifest explicitly (here, via permissive_legacy which includes Mem).
    let _rt = Runtime::builder()
        .caps(Caps::permissive_legacy())
        .manifest(manifest)
        .build(&module)
        .unwrap();
}

#[test]
fn manifest_default_is_empty_and_doesnt_block_existing_callers() {
    // Pre-M13 callers don't declare a manifest. Default = empty,
    // validation is vacuous. Build still succeeds.
    let Some(module) = load_callable() else { return };
    let _rt = Runtime::builder().caps(Caps::empty()).build(&module).unwrap();
}
