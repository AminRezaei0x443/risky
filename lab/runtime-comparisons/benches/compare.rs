//! In-process comparison of RV64 engines on the bench fixtures.
//!
//! Each iteration creates a fresh machine from the same ELF bytes and runs
//! it to exit, so the time includes loading and setup for every engine.
//! Before timing, every engine's exit code is checked against Risky's
//! reference interpreter; an engine that disagrees is reported and skipped
//! rather than timed.
//!
//! ## Engines
//!
//! - **risky/ref**: reference interpreter (decodes every instruction).
//! - **risky/fast**: predecoded interpreter.
//! - **risky/jit**: baseline JIT (x86-64, AArch64).
//! - **ckb-vm/interp**: ckb-vm's Rust interpreter.
//! - **ckb-vm/asm**: ckb-vm's assembly dispatch loop (x86-64, AArch64).
//! - **libriscv/interp**: libriscv's threaded interpreter (the default), or
//!   **libriscv/bintr** when built with `--features libriscv-binary-translation`.
//!
//! QEMU user mode runs as a separate process, so it is compared by
//! `compare-processes.py` instead. PolkaVM is not included: it runs its own
//! program format and cannot load these Linux ELF fixtures.
//!
//! Run: `cargo bench --manifest-path lab/runtime-comparisons/Cargo.toml --bench compare`.

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use risky_runtime::{Module, ModuleConfig, Runtime, RuntimeConfig};
use std::hint::black_box;
use std::path::PathBuf;

fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../elfs/bench/target/riscv64imac-unknown-none-elf/release")
        .join(name)
}

fn load_bytes(name: &str) -> Option<Vec<u8>> {
    let p = fixture_path(name);
    if !p.exists() {
        eprintln!("skip: {p:?} not built");
        return None;
    }
    Some(std::fs::read(p).expect("read"))
}

fn measure_risky_instret(module: &Module) -> u64 {
    let mut rt = Runtime::instantiate(module, RuntimeConfig::default()).expect("instantiate");
    rt.syscalls.passthrough_io = false;
    let _ = rt.run();
    rt.cpu().instret
}

/// Exit code of one run on a fresh Risky instance with the given engine.
fn risky_exit(module: &Module, engine: fn(&mut Runtime) -> risky_runtime::RunOutcome) -> i32 {
    let mut rt = Runtime::instantiate(module, RuntimeConfig::default()).expect("instantiate");
    rt.syscalls.passthrough_io = false;
    match engine(&mut rt) {
        risky_runtime::RunOutcome::Exited(code) => code,
        other => panic!("reference run did not exit: {other:?}"),
    }
}

/// One benchmark group per fixture; one bench per engine. Throughput
/// is the (risky-measured) retired instruction count for the program.
fn bench_fixture(c: &mut Criterion, name: &str) {
    let Some(bytes) = load_bytes(name) else {
        return;
    };
    let module = Module::from_elf(bytes.clone(), &ModuleConfig::new()).expect("parse");
    let instret = measure_risky_instret(&module);
    let expected = risky_exit(&module, <Runtime>::run);
    let agrees = |engine: &str, code: i64| {
        let ok = code & 0xff == i64::from(expected) & 0xff;
        if !ok {
            eprintln!("{name}: {engine} exited {code}, reference exited {expected}; not timed");
        }
        ok
    };
    let runs_and_agrees = |engine: &str, result: Result<i64, String>| match result {
        Ok(code) => agrees(engine, code),
        Err(error) => {
            eprintln!("{name}: {engine} failed ({error}); not timed");
            false
        }
    };
    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    let jit_ok = agrees("risky/jit", risky_exit(&module, <Runtime>::run_jit).into());
    let fast_ok = agrees(
        "risky/fast",
        risky_exit(&module, <Runtime>::run_fast).into(),
    );
    let interp_ok = agrees("ckb-vm/interp", ckb_run_interp(&bytes).into());
    let asm_ok = agrees("ckb-vm/asm", ckb_run_asm(&bytes).into());
    let libriscv_ok = runs_and_agrees(LIBRISCV, libriscv_run(&bytes));

    let mut g = c.benchmark_group(name);
    g.throughput(Throughput::Elements(instret));

    // The reference interpreter defines the expected exit code.
    g.bench_function("risky/ref", |b| {
        b.iter(|| {
            let mut rt =
                Runtime::instantiate(black_box(&module), RuntimeConfig::default()).unwrap();
            rt.syscalls.passthrough_io = false;
            black_box(rt.run());
        });
    });
    if fast_ok {
        g.bench_function("risky/fast", |b| {
            b.iter(|| {
                let mut rt =
                    Runtime::instantiate(black_box(&module), RuntimeConfig::default()).unwrap();
                rt.syscalls.passthrough_io = false;
                black_box(rt.run_fast());
            });
        });
    }

    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    if jit_ok {
        g.bench_function("risky/jit", |b| {
            b.iter(|| {
                let mut rt =
                    Runtime::instantiate(black_box(&module), RuntimeConfig::default()).unwrap();
                rt.syscalls.passthrough_io = false;
                black_box(rt.run_jit());
            });
        });
    }

    if interp_ok {
        g.bench_function("ckb-vm/interp", |b| {
            b.iter(|| black_box(ckb_run_interp(black_box(&bytes))));
        });
    }

    if asm_ok {
        g.bench_function("ckb-vm/asm", |b| {
            b.iter(|| black_box(ckb_run_asm(black_box(&bytes))));
        });
    }

    if libriscv_ok {
        g.bench_function(LIBRISCV, |b| {
            b.iter(|| black_box(libriscv_run(black_box(&bytes))));
        });
    }

    g.finish();
}

/// libriscv's execution mode, fixed when it is built.
const LIBRISCV: &str = if cfg!(feature = "libriscv-binary-translation") {
    "libriscv/bintr"
} else {
    "libriscv/interp"
};

// ---- libriscv adapter -----------------------------------------------

/// Run an ELF through libriscv (Yarkov's C++ emulator). libriscv has
/// a built-in Linux-style syscall layer; an empty SyscallRegistry is
/// enough for our bench ELFs since they all exit via the natively-
/// handled SYS_exit (a7 = 93).
fn libriscv_run(elf: &[u8]) -> Result<i64, String> {
    use libriscv::{Machine, Options, SyscallRegistry};
    let options = Options::builder()
        .max_memory(64 * 1024 * 1024)
        .args(std::iter::once("prog"))
        .build()
        .expect("libriscv options");
    let registry = SyscallRegistry::empty();
    let mut machine = Machine::new(elf, options, &registry).map_err(|e| format!("new: {e:?}"))?;
    machine.run(u64::MAX).map_err(|e| format!("run: {e:?}"))?;
    Ok(machine.return_value())
}

// ---- ckb-vm adapters ------------------------------------------------

/// Run via ckb-vm's pure-Rust `DefaultMachine` interpreter.
/// `DefaultMachine` handles SYS_exit (a7 = 93) natively — the exit
/// code lands in the machine's `exit_code` field, returned by `run()`.
fn ckb_run_interp(elf: &[u8]) -> i32 {
    use ckb_vm::{
        DefaultCoreMachine, DefaultMachineBuilder, ISA_A, ISA_B, ISA_IMC, SparseMemory,
        SupportMachine, machine::VERSION2,
    };

    let core: DefaultCoreMachine<u64, SparseMemory<u64>> =
        <DefaultCoreMachine<u64, SparseMemory<u64>> as SupportMachine>::new(
            ISA_IMC | ISA_A | ISA_B,
            VERSION2,
            u64::MAX,
        );
    let mut machine = DefaultMachineBuilder::new(core).build();
    let bytes = ckb_vm::Bytes::copy_from_slice(elf);
    let arg = ckb_vm::Bytes::from(b"prog".to_vec());
    machine
        .load_program(&bytes, [Ok(arg)].into_iter())
        .expect("ckb-vm load_program");
    let exit = machine.run().expect("ckb-vm run");
    i32::from(exit)
}

/// Run via ckb-vm's `AsmMachine` — a hand-coded dispatch loop in
/// assembly (x86_64 / aarch64). Fastest non-JIT ckb-vm engine.
fn ckb_run_asm(elf: &[u8]) -> i32 {
    use ckb_vm::{
        DefaultMachineRunner, ISA_A, ISA_B, ISA_IMC, SupportMachine,
        machine::{
            VERSION2,
            asm::{AsmCoreMachine, AsmMachine},
        },
    };

    let core =
        <Box<AsmCoreMachine> as SupportMachine>::new(ISA_IMC | ISA_A | ISA_B, VERSION2, u64::MAX);
    let machine = ckb_vm::DefaultMachineBuilder::new(core).build();
    let mut asm = AsmMachine::new(machine);
    let bytes = ckb_vm::Bytes::copy_from_slice(elf);
    let arg = ckb_vm::Bytes::from(b"prog".to_vec());
    asm.load_program(&bytes, [Ok(arg)].into_iter())
        .expect("ckb-vm asm load_program");
    let exit = asm.run().expect("ckb-vm asm run");
    i32::from(exit)
}

// ---- Bench registrations -------------------------------------------

fn bench_loop_int(c: &mut Criterion) {
    bench_fixture(c, "loop_int")
}
fn bench_loop_branch(c: &mut Criterion) {
    bench_fixture(c, "loop_branch")
}
fn bench_memcpy(c: &mut Criterion) {
    bench_fixture(c, "memcpy")
}
fn bench_fib(c: &mut Criterion) {
    bench_fixture(c, "fib")
}
fn bench_sha256(c: &mut Criterion) {
    bench_fixture(c, "sha256_1mib")
}
fn bench_base64(c: &mut Criterion) {
    bench_fixture(c, "base64_decode")
}
fn bench_string_scan(c: &mut Criterion) {
    bench_fixture(c, "string_scan")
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
);
criterion_main!(benches);
