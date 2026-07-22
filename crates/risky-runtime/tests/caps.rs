//! M13.1 — capability vocabulary + builder integration. Enforcement
//! lands in M13.2; for now these tests only verify the API shape.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use risky_runtime::{
    Cap, Caps, FileOps, Module, ModuleConfig, NetTarget, PathPattern, RngSource, Runtime,
    RuntimeConfig,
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
fn caps_empty_is_default_deny_baseline() {
    let caps = Caps::empty();
    assert!(caps.is_empty());
    assert_eq!(caps.len(), 0);
}

#[test]
fn caps_permissive_legacy_grants_every_kind() {
    let caps = Caps::permissive_legacy();
    let kinds: Vec<&'static str> = caps
        .iter()
        .map(|c| match c {
            Cap::Mem { .. } => "Mem",
            Cap::File { .. } => "File",
            Cap::Net { .. } => "Net",
            Cap::Spawn { .. } => "Spawn",
            Cap::Time { .. } => "Time",
            Cap::Rng { .. } => "Rng",
            Cap::Cycles { .. } => "Cycles",
        })
        .collect();
    for expected in ["Mem", "File", "Net", "Spawn", "Time", "Rng", "Cycles"] {
        assert!(kinds.contains(&expected), "missing {expected} in permissive_legacy");
    }
}

#[test]
fn caps_chain_grants() {
    let caps = Caps::empty()
        .grant(Cap::Cycles { max: 1_000_000 })
        .grant(Cap::File {
            paths: vec![PathPattern::Prefix("/tmp/safe/".into())],
            ops: FileOps::READ,
        })
        .grant(Cap::Time { resolution: Duration::from_millis(1) });
    assert_eq!(caps.len(), 3);
    let cycles_grant = caps.iter().find_map(|c| match c {
        Cap::Cycles { max } => Some(*max),
        _ => None,
    });
    assert_eq!(cycles_grant, Some(1_000_000));
}

#[test]
fn default_config_is_deny_by_default() {
    // M13.6: the default is now secure-by-default — Caps::empty(). Pre-M13
    // callers opt back in with `.caps(Caps::permissive_legacy())`.
    let cfg = RuntimeConfig::default();
    assert!(cfg.caps.is_empty(), "default caps must be empty (default-deny)");
    assert_eq!(Caps::permissive_legacy().len(), 7);
}

#[test]
fn builder_caps_setter() {
    let Some(module) = load_callable() else { return };
    let _rt = Runtime::builder()
        .caps(
            Caps::empty()
                .grant(Cap::Cycles { max: 10_000_000 })
                .grant(Cap::Mem { read: 0..u64::MAX, write: 0..u64::MAX }),
        )
        .build(&module)
        .unwrap();
    // No enforcement yet — the runtime constructs and runs as usual.
    // M13.2 will add the gating tests.
}

#[test]
fn path_pattern_any_is_empty_prefix() {
    match PathPattern::any() {
        PathPattern::Prefix(s) => assert!(s.is_empty()),
        other => panic!("expected Prefix, got {other:?}"),
    }
}

#[test]
fn file_ops_constants() {
    assert_eq!(FileOps::STAT, FileOps { read: false, write: false, stat: true });
    assert_eq!(FileOps::READ, FileOps { read: true, write: false, stat: true });
    assert_eq!(FileOps::ALL, FileOps { read: true, write: true, stat: true });
}

#[test]
fn cap_variants_construct() {
    // Smoke test: every variant is constructible from public API.
    let _: Cap = Cap::Mem { read: 0..1024, write: 0..1024 };
    let _: Cap = Cap::File {
        paths: vec![PathPattern::Exact("/etc/passwd".into())],
        ops: FileOps::STAT,
    };
    let _: Cap = Cap::Net {
        dial: vec![NetTarget::Host("example.com".into(), 443), NetTarget::Cidr("10.0.0.0/8".into())],
        listen: vec![8080],
    };
    let _: Cap = Cap::Spawn { children: vec![[0u8; 32]] };
    let _: Cap = Cap::Time { resolution: Duration::from_micros(100) };
    let _: Cap = Cap::Rng { source: RngSource::Deterministic { seed: 42 } };
    let _: Cap = Cap::Cycles { max: 0 };
}

/// M13.7: PathPattern matching (exact / prefix / glob) and Cap::File scope.
#[test]
fn path_pattern_matching_and_file_scope() {
    use risky_runtime::{Cap, Caps, FileOps, PathPattern};

    assert!(PathPattern::Exact("/etc/hosts".into()).matches("/etc/hosts"));
    assert!(!PathPattern::Exact("/etc/hosts".into()).matches("/etc/hostsX"));
    assert!(PathPattern::Prefix("/tmp/safe/".into()).matches("/tmp/safe/a.txt"));
    assert!(!PathPattern::Prefix("/tmp/safe/".into()).matches("/etc/passwd"));
    assert!(PathPattern::any().matches("/anything/at/all"));
    assert!(PathPattern::Glob("/var/log/*.log".into()).matches("/var/log/app.log"));
    assert!(!PathPattern::Glob("/var/log/*.log".into()).matches("/var/log/app.txt"));
    assert!(PathPattern::Glob("/data/202?/*".into()).matches("/data/2026/jan"));

    // Cap::File scope: only /tmp/safe/* is allowed.
    let caps = Caps::empty().grant(Cap::File {
        paths: vec![PathPattern::Prefix("/tmp/safe/".into())],
        ops: FileOps::ALL,
    });
    assert!(caps.allows_file_path("/tmp/safe/data.bin"));
    assert!(!caps.allows_file_path("/etc/passwd"));

    // permissive_legacy allows every path.
    assert!(Caps::permissive_legacy().allows_file_path("/etc/passwd"));
    // empty grants nothing.
    assert!(!Caps::empty().allows_file_path("/tmp/safe/x"));
}
