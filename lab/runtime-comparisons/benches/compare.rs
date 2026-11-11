//! Cross-engine comparison benchmark — runs our prebuilt RV64 bench
//! ELFs through risky and ckb-vm (interpreter + ASM engine) so the
//! absolute numbers can be read side-by-side with statistical
//! confidence intervals.
//!
//! Each fixture lives in its own criterion group so the HTML report
//! puts the engines next to each other for the same workload.
//!
//! ## Engines
//!
//! - **risky/fast** — our predecoded interpreter (M2).
//! - **risky/jit** — our native baseline JIT (AArch64, x86_64).
//! - **ckb-vm/interp** — `DefaultMachine` — pure-Rust interpreter, no JIT.
//! - **ckb-vm/asm** — `AsmMachine` — hand-coded aarch64 dispatch loop,
//!   ckb-vm's fastest non-JIT engine. (Only built on aarch64 unix.)
//!
//! Not included:
//! - **rvemu** — wants raw binary at DRAM_BASE (0x80000000); would
//!   need a separate linker target for the bench ELFs. Skipped for M6.
//! - **libriscv** — wants a C++ CMake build; tracked separately.
//! - **PolkaVM** — uses its own bytecode/ABI; can't run our Linux
//!   userspace ELFs unmodified.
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

/// One benchmark group per fixture; one bench per engine. Throughput
/// is the (risky-measured) retired instruction count for the program.
fn bench_fixture(c: &mut Criterion, name: &str) {
    let Some(bytes) = load_bytes(name) else {
        return;
    };
    let module = Module::from_elf(bytes.clone(), &ModuleConfig::new()).expect("parse");
    let instret = measure_risky_instret(&module);

    let mut g = c.benchmark_group(name);
    g.throughput(Throughput::Elements(instret));

    g.bench_function("risky/fast", |b| {
        b.iter(|| {
            let mut rt =
                Runtime::instantiate(black_box(&module), RuntimeConfig::default()).unwrap();
            rt.syscalls.passthrough_io = false;
            black_box(rt.run_fast());
        });
    });

    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    g.bench_function("risky/jit", |b| {
        b.iter(|| {
            let mut rt =
                Runtime::instantiate(black_box(&module), RuntimeConfig::default()).unwrap();
            rt.syscalls.passthrough_io = false;
            black_box(rt.run_jit());
        });
    });

    g.bench_function("ckb-vm/interp", |b| {
        b.iter(|| black_box(ckb_run_interp(black_box(&bytes))));
    });

    g.bench_function("ckb-vm/asm", |b| {
        b.iter(|| black_box(ckb_run_asm(black_box(&bytes))));
    });

    g.bench_function("libriscv", |b| {
        b.iter(|| black_box(libriscv_run(black_box(&bytes))));
    });

    g.finish();
}

// ---- libriscv adapter -----------------------------------------------

/// Run an ELF through libriscv (Yarkov's C++ emulator). libriscv has
/// a built-in Linux-style syscall layer; an empty SyscallRegistry is
/// enough for our bench ELFs since they all exit via the natively-
/// handled SYS_exit (a7 = 93).
fn libriscv_run(elf: &[u8]) -> i64 {
    use libriscv::{Machine, Options, SyscallRegistry};
    let options = Options::builder()
        .max_memory(64 * 1024 * 1024)
        .args(std::iter::once("prog"))
        .build()
        .expect("libriscv options");
    let registry = SyscallRegistry::empty();
    let mut machine = Machine::new(elf, options, &registry).expect("libriscv new");
    machine.run(u64::MAX).expect("libriscv run");
    machine.return_value()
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
