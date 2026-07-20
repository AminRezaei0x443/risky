//! M13.4 + M13.8 — Manifest validation. Plugins declare required caps;
//! the host's granted caps are checked at instantiate. Missing kinds
//! fail fast with `Unsatisfied`; granted-but-narrower scopes fail with
//! `OutOfScope` (M13.8 subsumption).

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
fn manifest_scope_mismatch_fails_out_of_scope() {
    // M13.8: a required File-with-/tmp/safe is NOT satisfied by a File
    // grant with a different path — the scope check now bites.
    let m = Manifest::empty().requires(Cap::File {
        paths: vec![PathPattern::Prefix("/tmp/safe/".into())],
        ops: FileOps::READ,
    });
    let granted = Caps::empty().grant(Cap::File {
        paths: vec![PathPattern::Prefix("/var/log/".into())],
        ops: FileOps::ALL,
    });
    match m.validate(&granted) {
        Err(ManifestError::OutOfScope { cap_kind, .. }) => assert_eq!(cap_kind, "File"),
        other => panic!("expected OutOfScope(File), got {other:?}"),
    }
}

#[test]
fn manifest_file_scope_covered_by_prefix() {
    // Required prefix inside the granted prefix, ops a subset → ok.
    let m = Manifest::empty().requires(Cap::File {
        paths: vec![PathPattern::Prefix("/tmp/safe/plugin-a/".into())],
        ops: FileOps::READ,
    });
    let granted = Caps::empty().grant(Cap::File {
        paths: vec![PathPattern::Prefix("/tmp/safe/".into())],
        ops: FileOps::ALL,
    });
    assert!(m.validate(&granted).is_ok());

    // A glob whose literal prefix sits under the granted prefix → ok.
    let m = Manifest::empty().requires(Cap::File {
        paths: vec![PathPattern::Glob("/tmp/safe/*.json".into())],
        ops: FileOps::READ,
    });
    assert!(m.validate(&granted).is_ok());
}

#[test]
fn manifest_file_ops_must_be_subset() {
    // Path covered, but required write against a read-only grant → OutOfScope.
    let m = Manifest::empty().requires(Cap::File {
        paths: vec![PathPattern::Exact("/tmp/safe/out.log".into())],
        ops: FileOps::ALL,
    });
    let granted = Caps::empty().grant(Cap::File {
        paths: vec![PathPattern::Prefix("/tmp/safe/".into())],
        ops: FileOps::READ,
    });
    match m.validate(&granted) {
        Err(ManifestError::OutOfScope { cap_kind, .. }) => assert_eq!(cap_kind, "File"),
        other => panic!("expected OutOfScope(File), got {other:?}"),
    }
}

#[test]
fn manifest_file_union_across_grants() {
    // Two grants each cover one required path; neither covers both.
    let m = Manifest::empty().requires(Cap::File {
        paths: vec![
            PathPattern::Prefix("/tmp/safe/".into()),
            PathPattern::Prefix("/var/cache/plugin/".into()),
        ],
        ops: FileOps::READ,
    });
    let granted = Caps::empty()
        .grant(Cap::File { paths: vec![PathPattern::Prefix("/tmp/".into())], ops: FileOps::READ })
        .grant(Cap::File { paths: vec![PathPattern::Prefix("/var/".into())], ops: FileOps::READ });
    assert!(m.validate(&granted).is_ok());
}

#[test]
fn manifest_mem_range_containment() {
    let req = Manifest::empty().requires(Cap::Mem { read: 0x1000..0x2000, write: 0x1000..0x2000 });
    // Containing grant → ok.
    let wide = Caps::empty().grant(Cap::Mem { read: 0..0x1_0000, write: 0..0x1_0000 });
    assert!(req.validate(&wide).is_ok());
    // Narrower grant → OutOfScope.
    let narrow = Caps::empty().grant(Cap::Mem { read: 0x1800..0x2000, write: 0x1800..0x2000 });
    match req.validate(&narrow) {
        Err(ManifestError::OutOfScope { cap_kind, .. }) => assert_eq!(cap_kind, "Mem"),
        other => panic!("expected OutOfScope(Mem), got {other:?}"),
    }
}

#[test]
fn manifest_cycles_and_time_budgets() {
    use risky_runtime::NetTarget;
    // Cycles: granted budget below required → OutOfScope; >= or unlimited → ok.
    let m = Manifest::empty().requires(Cap::Cycles { max: 1_000_000 });
    let small = Caps::empty().grant(Cap::Cycles { max: 1_000 });
    assert!(matches!(m.validate(&small), Err(ManifestError::OutOfScope { cap_kind: "Cycles", .. })));
    assert!(m.validate(&Caps::empty().grant(Cap::Cycles { max: 2_000_000 })).is_ok());
    assert!(m.validate(&Caps::empty().grant(Cap::Cycles { max: 0 })).is_ok());

    // Time: coarser granted resolution than required → OutOfScope.
    let m = Manifest::empty().requires(Cap::Time { resolution: Duration::from_micros(1) });
    let coarse = Caps::empty().grant(Cap::Time { resolution: Duration::from_millis(10) });
    assert!(matches!(m.validate(&coarse), Err(ManifestError::OutOfScope { cap_kind: "Time", .. })));
    assert!(m.validate(&Caps::empty().grant(Cap::Time { resolution: Duration::from_nanos(1) })).is_ok());

    // Net: Any covers a specific host; a different host does not.
    let m = Manifest::empty().requires(Cap::Net {
        dial: vec![NetTarget::Host("api.example.com".into(), 443)],
        listen: vec![],
    });
    assert!(m.validate(&Caps::empty().grant(Cap::Net { dial: vec![NetTarget::Any], listen: vec![] })).is_ok());
    let other_host = Caps::empty().grant(Cap::Net {
        dial: vec![NetTarget::Host("other.example.com".into(), 443)],
        listen: vec![],
    });
    assert!(matches!(m.validate(&other_host), Err(ManifestError::OutOfScope { cap_kind: "Net", .. })));
}

#[test]
fn manifest_permissive_legacy_covers_typical_requirements() {
    // The migration grant set must keep satisfying scoped manifests.
    let m = Manifest::empty()
        .requires(Cap::Mem { read: 0..0x1000_0000, write: 0..0x1000_0000 })
        .requires(Cap::File {
            paths: vec![PathPattern::Prefix("/tmp/safe/".into())],
            ops: FileOps::ALL,
        })
        .requires(Cap::Time { resolution: Duration::from_millis(1) })
        .requires(Cap::Rng { source: RngSource::HostEntropy })
        .requires(Cap::Cycles { max: 10_000_000 });
    assert!(m.validate(&Caps::permissive_legacy()).is_ok());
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
