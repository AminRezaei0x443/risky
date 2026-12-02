#![cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]

use risky_runtime::{Engine, Module, ModuleConfig, RunOutcome, Runtime, RuntimeConfig, Tracer};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const EM_RISCV: u16 = 243;
const ET_EXEC: u16 = 2;
const PT_LOAD: u32 = 1;
const PF_R: u32 = 4;
const PF_X: u32 = 1;
const ENTRY: u64 = 0x10000;

fn build_elf(prog: &[u32]) -> Vec<u8> {
    let text: Vec<u8> = prog.iter().flat_map(|w| w.to_le_bytes()).collect();
    let text_file_off: u64 = 0x1000;
    let mut out = vec![0u8; text_file_off as usize + text.len()];

    out[0..4].copy_from_slice(b"\x7fELF");
    out[4] = 2;
    out[5] = 1;
    out[6] = 1;
    write_u16(&mut out, 0x10, ET_EXEC);
    write_u16(&mut out, 0x12, EM_RISCV);
    write_u32(&mut out, 0x14, 1);
    write_u64(&mut out, 0x18, ENTRY);
    write_u64(&mut out, 0x20, 0x40);
    write_u64(&mut out, 0x28, 0);
    write_u32(&mut out, 0x30, 0);
    write_u16(&mut out, 0x34, 64);
    write_u16(&mut out, 0x36, 56);
    write_u16(&mut out, 0x38, 1);
    write_u16(&mut out, 0x3a, 0);
    write_u16(&mut out, 0x3c, 0);
    write_u16(&mut out, 0x3e, 0);

    let ph = 0x40;
    write_u32(&mut out, ph, PT_LOAD);
    write_u32(&mut out, ph + 4, PF_R | PF_X);
    write_u64(&mut out, ph + 8, text_file_off);
    write_u64(&mut out, ph + 0x10, ENTRY);
    write_u64(&mut out, ph + 0x18, ENTRY);
    write_u64(&mut out, ph + 0x20, text.len() as u64);
    write_u64(&mut out, ph + 0x28, text.len() as u64);
    write_u64(&mut out, ph + 0x30, 0x1000);

    out[text_file_off as usize..].copy_from_slice(&text);
    out
}

fn write_u16(buf: &mut [u8], off: usize, val: u16) {
    buf[off..off + 2].copy_from_slice(&val.to_le_bytes());
}

fn write_u32(buf: &mut [u8], off: usize, val: u32) {
    buf[off..off + 4].copy_from_slice(&val.to_le_bytes());
}

fn write_u64(buf: &mut [u8], off: usize, val: u64) {
    buf[off..off + 8].copy_from_slice(&val.to_le_bytes());
}

fn temp_cache_dir() -> PathBuf {
    // A per-call atomic counter makes the path unique even when two parallel
    // tests hit the same clock tick — the clock resolution is coarser on some
    // platforms (macOS), so `pid + nanos` alone can collide and let one test's
    // `remove_dir_all` nuke another's cache dir.
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("risky-jit-cache-{}-{nanos}-{seq}", std::process::id()))
}

fn loop_elf() -> Vec<u8> {
    let prog = [
        0x00000513, // addi x10, x0, 0
        0x00a00293, // addi x5, x0, 10
        0x00150513, // addi x10, x10, 1
        0xfff28293, // addi x5, x5, -1
        0xfe029ce3, // bne x5, x0, -8
        0x05d00893, // addi x17, x0, 93
        0x00000073, // ecall
    ];
    build_elf(&prog)
}

fn run_jit_loop(module: &Module) {
    run_jit_loop_with_config(module, RuntimeConfig::default().with_engine(Engine::Jit));
}

fn run_jit_loop_with_config(module: &Module, mut cfg: RuntimeConfig) {
    cfg.mem_size = 16 * 1024 * 1024;
    cfg.stack_top = 0x800000;
    let mut rt = Runtime::instantiate(module, cfg).unwrap();
    let outcome = rt.run_engine();
    assert!(matches!(outcome, RunOutcome::Exited(10)), "got {outcome:?}");
}

#[derive(Default)]
struct CompileCounter {
    compiles: AtomicUsize,
}

impl Tracer for CompileCounter {
    fn on_block_compile(&self, _pc: u64, _ops: usize) {
        self.compiles.fetch_add(1, Ordering::Relaxed);
    }
}

fn cache_file_count(cache_dir: &PathBuf) -> usize {
    std::fs::read_dir(cache_dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "rjc"))
        .count()
}

fn only_cache_file(cache_dir: &PathBuf) -> PathBuf {
    let files: Vec<_> = std::fs::read_dir(cache_dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "rjc"))
        .collect();
    assert_eq!(files.len(), 1, "expected one on-disk cache file");
    files.into_iter().next().unwrap()
}

#[test]
fn ondisk_cache_reloads_compiled_blocks() {
    let bytes = loop_elf();
    let cache_dir = temp_cache_dir();
    let _ = std::fs::remove_dir_all(&cache_dir);

    let cfg = ModuleConfig::new().with_ondisk_cache_dir(&cache_dir);
    let module = Module::from_elf(bytes.clone(), &cfg).unwrap();
    assert!(module.jit_stats().is_empty());

    run_jit_loop(&module);
    let first_stats = module.jit_stats();
    assert!(
        !first_stats.is_empty(),
        "first run did not compile JIT blocks"
    );

    assert_eq!(
        cache_file_count(&cache_dir),
        1,
        "expected one on-disk cache file"
    );
    drop(module);

    let module2 = Module::from_elf(bytes, &cfg).unwrap();
    let loaded_stats = module2.jit_stats();
    assert!(
        loaded_stats.len() >= first_stats.len(),
        "fresh module did not preload cached blocks"
    );
    let counter = Arc::new(CompileCounter::default());
    run_jit_loop_with_config(
        &module2,
        RuntimeConfig::default()
            .with_engine(Engine::Jit)
            .with_tracer(counter.clone()),
    );
    assert_eq!(
        counter.compiles.load(Ordering::Relaxed),
        0,
        "warm on-disk cache should not recompile loaded blocks"
    );

    let _ = std::fs::remove_dir_all(&cache_dir);
}

#[test]
fn ondisk_cache_treats_corrupt_file_as_miss() {
    let bytes = loop_elf();
    let cache_dir = temp_cache_dir();
    let _ = std::fs::remove_dir_all(&cache_dir);

    let cfg = ModuleConfig::new().with_ondisk_cache_dir(&cache_dir);
    let module = Module::from_elf(bytes.clone(), &cfg).unwrap();
    run_jit_loop(&module);

    let cache_file = only_cache_file(&cache_dir);
    drop(module);
    std::fs::write(&cache_file, b"not a risky jit cache").unwrap();

    let module2 = Module::from_elf(bytes, &cfg).unwrap();
    assert!(
        module2.jit_stats().is_empty(),
        "corrupt on-disk cache should be treated as a miss"
    );
    run_jit_loop(&module2);
    assert!(
        !module2.jit_stats().is_empty(),
        "JIT should repopulate cache after corrupt file miss"
    );

    let _ = std::fs::remove_dir_all(&cache_dir);
}

/// Like [`loop_elf`], but each iteration runs `amoadd.w`, which the JIT
/// compiles to a call through a helper's absolute address.
fn helper_loop_elf() -> Vec<u8> {
    let prog = [
        0x00000513, // addi x10, x0, 0
        0x00a00293, // addi x5, x0, 10
        0x00150513, // loop: addi x10, x10, 1
        0x0051232f, // amoadd.w x6, x5, (x2)
        0xfff28293, // addi x5, x5, -1
        0xfe029ae3, // bne x5, x0, loop
        0x05d00893, // addi x17, x0, 93
        0x00000073, // ecall
    ];
    build_elf(&prog)
}

const WRITER_ENV: &str = "RISKY_TEST_CACHE_WRITER_DIR";
const CROSS_PROCESS_TEST: &str = "cache_written_by_another_process_never_runs_stale_helper_addresses";

/// A cache file written by another process records that process's helper
/// addresses, which differ under address-space randomization. The reader
/// must not run its blocks unless the addresses are the same; either way
/// the program runs correctly.
#[cfg(feature = "jit")]
#[test]
fn cache_written_by_another_process_never_runs_stale_helper_addresses() {
    let bytes = helper_loop_elf();
    if let Some(dir) = std::env::var_os(WRITER_ENV) {
        // The writer: compile the program and persist its blocks.
        let module = Module::from_elf(bytes, &ModuleConfig::new().with_ondisk_cache_dir(&dir)).unwrap();
        run_jit_loop(&module);
        return;
    }
    let cache_dir = temp_cache_dir();
    let _ = std::fs::remove_dir_all(&cache_dir);
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([CROSS_PROCESS_TEST, "--exact", "--test-threads=1", "--quiet"])
        .env(WRITER_ENV, &cache_dir)
        .status()
        .unwrap();
    assert!(status.success(), "writer process failed");
    let file = std::fs::read(only_cache_file(&cache_dir)).unwrap();
    // magic (8), format (4), ABI (4), then the writer's helper fingerprint.
    let writer_helpers = u64::from_le_bytes(file[16..24].try_into().unwrap());
    let same_addresses = writer_helpers == risky_jit::helper_fingerprint();

    let module = Module::from_elf(bytes, &ModuleConfig::new().with_ondisk_cache_dir(&cache_dir)).unwrap();
    assert_eq!(
        !module.jit_stats().is_empty(),
        same_addresses,
        "cached blocks are loaded exactly when the helper addresses match"
    );
    run_jit_loop(&module);
    let _ = std::fs::remove_dir_all(&cache_dir);
}
