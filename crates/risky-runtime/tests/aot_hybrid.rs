//! M27 hybrid-AOT runtime integration: artifact -> W^X image -> fallback
//! dispatcher, including the exact-fuel terminal path.

#![cfg(all(feature = "cranelift", target_arch = "x86_64"))]

use risky_runtime::aot::{AotCompileConfig, compile_module};
use risky_runtime::{Module, ModuleConfig, RunOutcome, Runtime, RuntimeConfig};

fn fixture() -> Vec<u8> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../elfs/guests/aot_loop");
    std::fs::read(path).expect("run elfs/guests/build.sh")
}

fn artifact_path() -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "risky-aot-hybrid-{}-{}.bin",
        std::process::id(),
        std::thread::current().name().unwrap_or("test")
    ))
}

#[test]
fn hybrid_image_matches_jit_and_fuel_exit_never_overshoots() {
    let bytes = fixture();
    let baseline_module = Module::from_elf(bytes.clone(), &ModuleConfig::new()).unwrap();
    let (artifact, report) =
        compile_module(&baseline_module, &AotCompileConfig::default()).unwrap();
    assert_eq!(report.compiled_functions, 1);
    assert!(report.entry_pcs >= 2);

    let path = artifact_path();
    artifact.write(&path).unwrap();
    let aot_module = Module::from_elf(bytes, &ModuleConfig::new().with_aot_image(&path)).unwrap();
    assert!(aot_module.aot_mapped_pcs() >= 2);

    let config = RuntimeConfig::default();
    let mut baseline = Runtime::instantiate(&baseline_module, config.clone()).unwrap();
    let mut aot = Runtime::instantiate(&aot_module, config.clone()).unwrap();
    assert!(matches!(baseline.run_jit(), RunOutcome::Exited(0)));
    assert!(matches!(aot.run_jit(), RunOutcome::Exited(0)));
    assert_eq!(aot.cpu().x(5), 100_000);
    assert_eq!(aot.cpu().xregs, baseline.cpu().xregs);
    assert_eq!(aot.cpu().instret, baseline.cpu().instret);

    let mut limited_config = config;
    limited_config.limits.instruction_limit = 1_000;
    let mut limited = Runtime::instantiate(&aot_module, limited_config).unwrap();
    assert!(matches!(
        limited.run_jit(),
        RunOutcome::LimitReached("instruction_limit")
    ));
    assert!(limited.cpu().instret <= 1_000, "AOT fuel overshot");
    assert!(limited.cpu().instret > 0);

    std::fs::remove_file(path).ok();
}
