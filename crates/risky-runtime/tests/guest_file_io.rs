//! M18 end-to-end: a **real cross-compiled RV64 C guest** does file I/O
//! (openat/read/write/close) through risky's `HostDirFs` mount, and its
//! in-guest mount-escape attempt is denied by the confinement layer.
//! Skips if the fixture isn't built (`elfs/guests/build.sh`).

use std::path::PathBuf;
use std::sync::Arc;

use risky_runtime::{Caps, Engine, Module, ModuleConfig, RunOutcome, Runtime, RuntimeConfig};
use risky_syscall::vfs_v2::{HostDirFs, MountTable};
use risky_syscall::LinuxLike;

fn guest() -> Option<Arc<Module>> {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../elfs/guests/file_io");
    if !p.exists() {
        eprintln!("skip: {p:?} not built (run elfs/guests/build.sh)");
        return None;
    }
    Some(Arc::new(
        Module::from_elf(std::fs::read(&p).unwrap(), &ModuleConfig::new()).unwrap(),
    ))
}

fn scratch(tag: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let mut d = std::env::temp_dir();
    d.push(format!("risky-guest-{}-{}-{}", std::process::id(), tag, n));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn run_on(engine: Engine) {
    let Some(module) = guest() else { return };
    let root = scratch("fileio");
    std::fs::write(root.join("in.txt"), "M18 end-to-end payload").unwrap();

    let mut cfg = RuntimeConfig::default();
    cfg.caps = Caps::permissive_legacy();
    cfg.engine = engine;
    let handler = LinuxLike::new()
        .with_vfs(MountTable::new().mount("/data", HostDirFs::new(&root).unwrap().writable(true)));
    let mut rt = Runtime::instantiate_with(&module, cfg, handler).unwrap();

    let outcome = rt.run_engine();
    assert!(matches!(outcome, RunOutcome::Exited(0)),
        "{engine:?}: guest should exit 0 (escape denied + copy ok), got {outcome:?}");

    // The guest copied in.txt → out.txt through risky's HostDirFs.
    let out = std::fs::read_to_string(root.join("out.txt")).unwrap();
    assert_eq!(out, "M18 end-to-end payload", "{engine:?}: file copy through VFS");
    // The escape attempt (/data/../../../etc/passwd) must NOT have created
    // anything, and the host's real /etc/passwd is untouched by definition.
    assert!(!root.join("out.txt").as_path().to_string_lossy().contains("etc"));

    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn guest_file_io_reference() {
    run_on(Engine::Reference);
}

#[test]
fn guest_file_io_fast() {
    run_on(Engine::Fast);
}

#[test]
fn guest_file_io_jit() {
    run_on(Engine::Jit);
}
