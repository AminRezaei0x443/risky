//! Benchmarks driving the prebuilt RV64 ELFs in `elfs/`.
//!
//! Each bench loads the ELF once (parses + builds Module), then in the
//! hot loop instantiates a fresh Runtime and runs to completion. This
//! mirrors the realistic embedding pattern: amortize parsing, measure the
//! per-invocation execute cost.
//!
//! Run: `cargo bench -p risky-runtime`.
//!
//! Each fixture also reports a *throughput* derived from the retired
//! instruction count, making the absolute hardware ms numbers easier to
//! reason about (e.g. "MIPS").

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use risky_runtime::{Module, ModuleConfig, Runtime, RuntimeConfig};
use std::hint::black_box;
use std::path::PathBuf;
use std::sync::Arc;

fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../elfs/bench/target/riscv64imac-unknown-none-elf/release")
        .join(name)
}

fn elfs_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../elfs")
        .join(name)
        .join("target/riscv64imac-unknown-none-elf/release")
        .join(name)
}

fn load_module(path: &PathBuf) -> Option<Module> {
    if !path.exists() {
        eprintln!("skip: {path:?} not built (run ./elfs/build.sh && cargo build --release \
            --manifest-path elfs/bench/Cargo.toml)");
        return None;
    }
    let bytes = std::fs::read(path).expect("read elf");
    Some(Module::from_elf(bytes, &ModuleConfig::new()).expect("parse elf"))
}

/// Run once to learn how many instructions a given fixture retires —
/// needed for throughput reporting.
fn measure_instret(module: &Module) -> u64 {
    let mut rt = Runtime::instantiate(module, RuntimeConfig::default()).expect("instantiate");
    rt.syscalls.passthrough_io = false;
    let _ = rt.run();
    rt.cpu().instret
}

/// Bench one fixture under both the reference and the fast interpreter,
/// reporting throughput in instructions/sec.
///
/// Each fixture is exercised on *both* memory backends:
/// - `.ref` / `.fast` / `.jit` — `ContigArena` (the M5/M7/M8 default).
/// - `.ref.sparse` / `.fast.sparse` / `.jit.sparse` — `SparsePages`
///   (M10.6 JIT shipped, M10.6b inline page-walk).
///
/// Same instret across backends, so throughput numbers are directly
/// comparable. The .sparse engines pay a heavier per-access cost
/// (BTreeMap lookups in fallback, inline page-walk in JIT) — the
/// gap is the per-bench measure of the SparsePages overhead.
fn bench_fixture(c: &mut Criterion, name: &str, group: &str, path: PathBuf) {
    let Some(module) = load_module(&path) else { return };
    let instret = measure_instret(&module);
    let mut g = c.benchmark_group(group);
    g.throughput(Throughput::Elements(instret));
    // ---- ContigArena variants (the historical baseline).
    g.bench_function(format!("{name}.ref"), |b| {
        b.iter(|| {
            let mut rt = Runtime::instantiate(black_box(&module), RuntimeConfig::default())
                .expect("instantiate");
            rt.syscalls.passthrough_io = false;
            black_box(rt.run());
        });
    });
    g.bench_function(format!("{name}.fast"), |b| {
        b.iter(|| {
            let mut rt = Runtime::instantiate(black_box(&module), RuntimeConfig::default())
                .expect("instantiate");
            rt.syscalls.passthrough_io = false;
            black_box(rt.run_fast());
        });
    });
    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    g.bench_function(format!("{name}.jit"), |b| {
        b.iter(|| {
            let mut rt = Runtime::instantiate(black_box(&module), RuntimeConfig::default())
                .expect("instantiate");
            rt.syscalls.passthrough_io = false;
            black_box(rt.run_jit());
        });
    });
    // ---- SparsePages variants.
    g.bench_function(format!("{name}.ref.sparse"), |b| {
        b.iter(|| {
            let mut rt = Runtime::instantiate_sparse(black_box(&module), RuntimeConfig::default())
                .expect("instantiate_sparse");
            rt.syscalls.passthrough_io = false;
            black_box(rt.run());
        });
    });
    g.bench_function(format!("{name}.fast.sparse"), |b| {
        b.iter(|| {
            let mut rt = Runtime::instantiate_sparse(black_box(&module), RuntimeConfig::default())
                .expect("instantiate_sparse");
            rt.syscalls.passthrough_io = false;
            black_box(rt.run_fast());
        });
    });
    // M11.9: SparsePages JIT now runs on x86_64 too, so `.jit.sparse` is no
    // longer an aarch64-only Criterion variant.
    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    g.bench_function(format!("{name}.jit.sparse"), |b| {
        b.iter(|| {
            let mut rt = Runtime::instantiate_sparse(black_box(&module), RuntimeConfig::default())
                .expect("instantiate_sparse");
            rt.syscalls.passthrough_io = false;
            black_box(rt.run_jit());
        });
    });
    g.finish();
}

fn bench_loop_int(c: &mut Criterion) {
    bench_fixture(c, "loop_int", "interp", fixture_path("loop_int"));
}
fn bench_loop_branch(c: &mut Criterion) {
    bench_fixture(c, "loop_branch", "interp", fixture_path("loop_branch"));
}
fn bench_memcpy(c: &mut Criterion) {
    bench_fixture(c, "memcpy_1mib", "interp", fixture_path("memcpy"));
}
fn bench_write_throughput(c: &mut Criterion) {
    bench_fixture(c, "write_1byte_x10k", "syscall", fixture_path("write_throughput"));
}
fn bench_fib(c: &mut Criterion) {
    bench_fixture(c, "fib28", "interp", fixture_path("fib"));
}
fn bench_sha256(c: &mut Criterion) {
    bench_fixture(c, "sha256_1mib", "workload", fixture_path("sha256_1mib"));
}
fn bench_base64(c: &mut Criterion) {
    bench_fixture(c, "base64_decode_1k_x1k", "workload", fixture_path("base64_decode"));
}
fn bench_string_scan(c: &mut Criterion) {
    bench_fixture(c, "string_scan_256k_x100", "workload", fixture_path("string_scan"));
}

/// End-to-end musl "hello-world": parse, load, instantiate, run to exit.
/// Measures the full one-shot pipeline.
fn bench_musl_hello(c: &mut Criterion) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../elfs/musl_hello/musl_hello");
    if !path.exists() {
        eprintln!("skip: {path:?} not built");
        return;
    }
    let bytes: Arc<[u8]> = std::fs::read(&path).expect("read").into();
    let mut g = c.benchmark_group("one_shot");
    g.bench_function("musl_hello_world.ref", |b| {
        b.iter(|| {
            let module =
                Module::from_elf(black_box(Arc::clone(&bytes)), &ModuleConfig::new()).unwrap();
            let mut rt = Runtime::instantiate(&module, RuntimeConfig::default()).unwrap();
            rt.syscalls.passthrough_io = false;
            black_box(rt.run());
        });
    });
    g.bench_function("musl_hello_world.fast", |b| {
        b.iter(|| {
            let module =
                Module::from_elf(black_box(Arc::clone(&bytes)), &ModuleConfig::new()).unwrap();
            let mut rt = Runtime::instantiate(&module, RuntimeConfig::default()).unwrap();
            rt.syscalls.passthrough_io = false;
            black_box(rt.run_fast());
        });
    });
    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    g.bench_function("musl_hello_world.jit", |b| {
        b.iter(|| {
            let module =
                Module::from_elf(black_box(Arc::clone(&bytes)), &ModuleConfig::new()).unwrap();
            let mut rt = Runtime::instantiate(&module, RuntimeConfig::default()).unwrap();
            rt.syscalls.passthrough_io = false;
            black_box(rt.run_jit());
        });
    });
    // OnDisk cache: two *distinct* scenarios, measured separately so neither
    // number can hide behind the other. The shared `bytes` Arc is alive for the
    // whole group, so the SHA-256 module hash is memoized away here — both
    // numbers below isolate the *cache* cost (disk decode/rehydrate vs
    // in-process reuse), not the hash. The full fresh-process cost, which
    // re-pays the hash and the ELF read, is measured by `bench_cold_start`.
    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    {
        let cache_dir = std::env::temp_dir().join(format!(
            "risky-criterion-ondisk-cache-{}-musl-hello",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&cache_dir);
        let cache_cfg = ModuleConfig::new().with_ondisk_cache_dir(&cache_dir);

        // Populate the .rjc file once, then drop BOTH the producer module and
        // its runtime so the process-local JIT-cache registry holds no live
        // entry. The scope matters: `Runtime` keeps its own `Arc` clone of the
        // cache (runtime.rs `jit_cache: module.jit_cache.clone()`), so dropping
        // only the module would leave the cache alive and the reload bench below
        // would silently reuse it in-process and never touch disk — the exact
        // M11.5/M11.6 trap this correction exists to close.
        {
            let producer = Module::from_elf(Arc::clone(&bytes), &cache_cfg).unwrap();
            let mut rt = Runtime::instantiate(&producer, RuntimeConfig::default()).unwrap();
            rt.syscalls.passthrough_io = false;
            black_box(rt.run_jit());
        }

        // (1) TRUE on-disk reload. Nothing is pinned, and each iteration's
        // `module` (and its runtime) drop at the end of the closure, so every
        // iteration re-reads the .rjc file, decodes it, maps a fresh ExecMem,
        // rehydrates blocks, and patches links. This is the cross-process /
        // cold-JIT-cache cost the OnDisk cache exists to amortize.
        g.bench_function("musl_hello_world.jit.ondisk_reload", |b| {
            b.iter(|| {
                let module = Module::from_elf(black_box(Arc::clone(&bytes)), &cache_cfg).unwrap();
                let mut rt = Runtime::instantiate(&module, RuntimeConfig::default()).unwrap();
                rt.syscalls.passthrough_io = false;
                black_box(rt.run_jit());
            });
        });

        // (2) In-process cache reuse. A sibling Module of the same bytes is kept
        // alive, so `from_elf` finds the already-rehydrated native code in the
        // process-local registry and skips the disk read entirely. This is the
        // many-live-instances scenario, NOT cold start — kept as its own label
        // so the two are never conflated again.
        let pinned = Module::from_elf(Arc::clone(&bytes), &cache_cfg).unwrap();
        g.bench_function("musl_hello_world.jit.inproc_reuse", |b| {
            black_box(&pinned);
            b.iter(|| {
                let module = Module::from_elf(black_box(Arc::clone(&bytes)), &cache_cfg).unwrap();
                let mut rt = Runtime::instantiate(&module, RuntimeConfig::default()).unwrap();
                rt.syscalls.passthrough_io = false;
                black_box(rt.run_jit());
            });
        });
        drop(pinned);

        let _ = std::fs::remove_dir_all(&cache_dir);
    }
    g.finish();
}

/// Cold-start proxy: model an ephemeral plugin spawn where *nothing* is warm
/// in-process. Each iteration reads the ELF afresh and drops everything at the
/// end, so the full per-spawn cost is measured — file read, SHA-256 module
/// hash, parse/predecode, JIT cache decode+rehydrate (or full recompile),
/// instantiate, and run. This is the closest in-process proxy to the
/// cross-process cold start the OnDisk cache exists to speed up, and the number
/// the `<= 1.5 ms` cold-start target should be judged against. (A genuinely
/// separate process additionally pays exec + dynamic-link overhead on top.)
///
/// The two variants answer the question the old warm-cache benchmark obscured:
/// does the OnDisk cache actually make cold start *faster* than recompiling?
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
fn bench_cold_start(c: &mut Criterion) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../elfs/musl_hello/musl_hello");
    if !path.exists() {
        eprintln!("skip: {path:?} not built");
        return;
    }
    let mut g = c.benchmark_group("cold_start");

    // (a) No cache: every spawn recompiles every hot block from scratch.
    g.bench_function("musl_hello.nocache.jit", |b| {
        b.iter(|| {
            let bytes: Arc<[u8]> = std::fs::read(&path).expect("read").into();
            let module = Module::from_elf(black_box(bytes), &ModuleConfig::new()).unwrap();
            let mut rt = Runtime::instantiate(&module, RuntimeConfig::default()).unwrap();
            rt.syscalls.passthrough_io = false;
            black_box(rt.run_jit());
        });
    });

    // (b) Warm on-disk cache, cold process. The .rjc file exists, but the
    // in-process registry and SHA memo are cold every iteration (fresh bytes,
    // everything dropped each iter), so this pays the real reload cost a fresh
    // process would. Compare against (a) to see whether the cache helps at all.
    let cache_dir = std::env::temp_dir().join(format!(
        "risky-criterion-coldstart-cache-{}-musl-hello",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&cache_dir);
    let cache_cfg = ModuleConfig::new().with_ondisk_cache_dir(&cache_dir);
    {
        let bytes: Arc<[u8]> = std::fs::read(&path).expect("read").into();
        let producer = Module::from_elf(bytes, &cache_cfg).unwrap();
        let mut rt = Runtime::instantiate(&producer, RuntimeConfig::default()).unwrap();
        rt.syscalls.passthrough_io = false;
        black_box(rt.run_jit());
    } // producer + runtime dropped: the in-process registry no longer holds it.
    g.bench_function("musl_hello.ondisk.jit", |b| {
        b.iter(|| {
            let bytes: Arc<[u8]> = std::fs::read(&path).expect("read").into();
            let module = Module::from_elf(black_box(bytes), &cache_cfg).unwrap();
            let mut rt = Runtime::instantiate(&module, RuntimeConfig::default()).unwrap();
            rt.syscalls.passthrough_io = false;
            black_box(rt.run_jit());
        });
    });
    let _ = std::fs::remove_dir_all(&cache_dir);
    g.finish();
}

/// Non-JIT hosts have no `run_jit`; the cold-start cache comparison is
/// JIT-only, so it is a no-op there (kept registered for a uniform harness).
#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
fn bench_cold_start(_c: &mut Criterion) {}

/// Hello-world but skip parsing — measure pure instantiate + run.
fn bench_hello_run_only(c: &mut Criterion) {
    let Some(module) = load_module(&elfs_path("hello")) else { return };
    let mut g = c.benchmark_group("instance");
    g.bench_function("hello_run_only.ref", |b| {
        b.iter(|| {
            let mut rt = Runtime::instantiate(black_box(&module), RuntimeConfig::default())
                .expect("instantiate");
            rt.syscalls.passthrough_io = false;
            black_box(rt.run());
        });
    });
    g.bench_function("hello_run_only.fast", |b| {
        b.iter(|| {
            let mut rt = Runtime::instantiate(black_box(&module), RuntimeConfig::default())
                .expect("instantiate");
            rt.syscalls.passthrough_io = false;
            black_box(rt.run_fast());
        });
    });
    g.finish();
}

/// Time `Module::from_elf` (parse + symbol table + eager predecode)
/// — the cost amortized across all instances by the in-memory code cache.
fn bench_module_load(c: &mut Criterion) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../elfs/musl_hello/musl_hello");
    if !path.exists() {
        eprintln!("skip: musl_hello not built");
        return;
    }
    let bytes = std::fs::read(&path).expect("read");
    let mut g = c.benchmark_group("module");
    g.bench_function("musl_hello.from_elf", |b| {
        b.iter(|| {
            let module = Module::from_elf(black_box(bytes.clone()), &ModuleConfig::new())
                .expect("parse");
            black_box(module);
        });
    });
    // M14: the same Module built from a pre-laid-out `.risky` blob, which skips
    // ELF parsing and the predecode pass (only deserialization remains).
    let blob = Module::from_elf(bytes.clone(), &ModuleConfig::new())
        .expect("parse")
        .to_risky();
    g.bench_function("musl_hello.from_risky", |b| {
        b.iter(|| {
            let module =
                Module::from_risky(black_box(&blob), &ModuleConfig::new()).expect("from_risky");
            black_box(module);
        });
    });
    g.finish();
}

/// Demonstrates the multi-instance pattern: load once, instantiate many.
/// Per-instance cost should be much smaller than the load cost.
fn bench_instantiate_many(c: &mut Criterion) {
    let Some(module) = load_module(&elfs_path("arith")) else { return };
    let mut g = c.benchmark_group("module");
    g.bench_function("arith.instantiate_only", |b| {
        b.iter(|| {
            let rt = Runtime::instantiate(black_box(&module), RuntimeConfig::default())
                .expect("instantiate");
            black_box(rt);
        });
    });
    // Snapshot + reset path: snapshot once, restore many times.
    let rt0 = Runtime::instantiate(&module, RuntimeConfig::default()).unwrap();
    let snap = rt0.snapshot();
    g.bench_function("arith.instantiate_from_snapshot", |b| {
        b.iter(|| {
            let rt = Runtime::instantiate_from(black_box(&module), black_box(&snap))
                .expect("instantiate_from");
            black_box(rt);
        });
    });
    g.finish();
}

criterion_group!(
    benches,
    bench_loop_int,
    bench_loop_branch,
    bench_memcpy,
    bench_fib,
    bench_sha256,
    bench_base64,
    bench_string_scan,
    bench_write_throughput,
    bench_musl_hello,
    bench_cold_start,
    bench_hello_run_only,
    bench_module_load,
    bench_instantiate_many,
);
criterion_main!(benches);
