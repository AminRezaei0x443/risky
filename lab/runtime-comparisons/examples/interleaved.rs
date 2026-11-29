//! Interleaved in-process comparison of RV64 engines on the bench fixtures.
//!
//! Each round runs every engine once, in a rotating order, on a fresh machine
//! built from the same ELF bytes. Interleaving matters on hosts whose clock
//! changes with load: if engines were measured one after another, a change in
//! CPU frequency between them would look like a difference between engines.
//! Each run is checked against Risky's reference interpreter's exit code. The
//! core clock is sampled after every run so unstable measurements are visible.
//!
//! Engine code is warm: Risky's JIT cache lives in the shared `Module`, and
//! every engine has run the program once before measurement starts.
//!
//! ```sh
//! cargo run --release --manifest-path lab/runtime-comparisons/Cargo.toml --example interleaved > results.json
//! ```
use risky_runtime::{Module, ModuleConfig, RunOutcome, Runtime, RuntimeConfig};
use std::path::PathBuf;
use std::time::Instant;

const FIXTURES: [&str; 7] = [
    "loop_int",
    "loop_branch",
    "memcpy",
    "fib",
    "sha256_1mib",
    "base64_decode",
    "string_scan",
];
/// Target wall time spent per fixture across all engines and rounds.
const BUDGET_SECS: f64 = 20.0;

type Run = fn(&Module, &[u8]) -> Result<i64, String>;

fn libriscv_name() -> &'static str {
    if cfg!(feature = "libriscv-binary-translation") {
        "libriscv-bintr"
    } else {
        "libriscv-interp"
    }
}

fn engines() -> Vec<(&'static str, Run)> {
    let mut v: Vec<(&'static str, Run)> = vec![
        ("risky-ref", |m, _| risky(m, <Runtime>::run)),
        ("risky-fast", |m, _| risky(m, <Runtime>::run_fast)),
    ];
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    v.push(("risky-jit", |m, _| risky(m, <Runtime>::run_jit)));
    v.push((libriscv_name(), |_, elf| libriscv(elf)));
    v.push(("ckb-vm-interp", |_, elf| ckb_interp(elf)));
    v.push(("ckb-vm-asm", |_, elf| ckb_asm(elf)));
    v
}

fn risky(module: &Module, run: fn(&mut Runtime) -> RunOutcome) -> Result<i64, String> {
    let mut rt =
        Runtime::instantiate(module, RuntimeConfig::default()).map_err(|e| e.to_string())?;
    rt.syscalls.passthrough_io = false;
    match run(&mut rt) {
        RunOutcome::Exited(code) => Ok(i64::from(code)),
        other => Err(format!("{other:?}")),
    }
}

fn libriscv(elf: &[u8]) -> Result<i64, String> {
    use libriscv::{Machine, Options, SyscallRegistry};
    let options = Options::builder()
        .max_memory(64 << 20)
        .args(std::iter::once("prog"))
        .build()
        .map_err(|e| format!("{e:?}"))?;
    let registry = SyscallRegistry::empty();
    let mut machine = Machine::new(elf, options, &registry).map_err(|e| format!("new: {e:?}"))?;
    machine.run(u64::MAX).map_err(|e| format!("run: {e:?}"))?;
    Ok(machine.return_value())
}

fn ckb_interp(elf: &[u8]) -> Result<i64, String> {
    use ckb_vm::{
        DefaultCoreMachine, DefaultMachineBuilder, ISA_A, ISA_B, ISA_IMC, SparseMemory,
        SupportMachine, machine::VERSION2,
    };
    let core = <DefaultCoreMachine<u64, SparseMemory<u64>> as SupportMachine>::new(
        ISA_IMC | ISA_A | ISA_B,
        VERSION2,
        u64::MAX,
    );
    let mut machine = DefaultMachineBuilder::new(core).build();
    let arg = ckb_vm::Bytes::from(b"prog".to_vec());
    machine
        .load_program(&ckb_vm::Bytes::copy_from_slice(elf), [Ok(arg)].into_iter())
        .map_err(|e| format!("{e:?}"))?;
    machine.run().map(i64::from).map_err(|e| format!("{e:?}"))
}

fn ckb_asm(elf: &[u8]) -> Result<i64, String> {
    use ckb_vm::{
        DefaultMachineRunner, ISA_A, ISA_B, ISA_IMC, SupportMachine,
        machine::{
            VERSION2,
            asm::{AsmCoreMachine, AsmMachine},
        },
    };
    let core =
        <Box<AsmCoreMachine> as SupportMachine>::new(ISA_IMC | ISA_A | ISA_B, VERSION2, u64::MAX);
    let mut asm = AsmMachine::new(ckb_vm::DefaultMachineBuilder::new(core).build());
    let arg = ckb_vm::Bytes::from(b"prog".to_vec());
    asm.load_program(&ckb_vm::Bytes::copy_from_slice(elf), [Ok(arg)].into_iter())
        .map_err(|e| format!("{e:?}"))?;
    asm.run().map(i64::from).map_err(|e| format!("{e:?}"))
}

/// Current clock of the core this thread runs on, in MHz, if the kernel
/// exposes it.
fn core_mhz() -> Option<u64> {
    let stat = std::fs::read_to_string("/proc/thread-self/stat").ok()?;
    let cpu: usize = stat
        .rsplit(')')
        .next()?
        .split_whitespace()
        .nth(36)?
        .parse()
        .ok()?;
    let khz = std::fs::read_to_string(format!(
        "/sys/devices/system/cpu/cpu{cpu}/cpufreq/scaling_cur_freq"
    ))
    .ok()?;
    khz.trim().parse::<u64>().ok().map(|k| k / 1000)
}

fn median(v: &mut [f64]) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

fn main() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../elfs/bench/target/riscv64imac-unknown-none-elf/release");
    let engines = engines();
    let mut results = Vec::new();
    let mut clock = Vec::new();
    for fixture in FIXTURES {
        let elf = std::fs::read(dir.join(fixture)).expect("bench fixture built");
        let module = Module::from_elf(elf.clone(), &ModuleConfig::new()).expect("parse");
        let expected = risky(&module, <Runtime>::run).expect("reference exits") & 0xff;
        // Warm-up run per engine: checks agreement, compiles JIT code, and
        // estimates how many rounds fit in the time budget.
        let mut active = Vec::new();
        let mut round_secs = 0.0;
        for (name, run) in &engines {
            let start = Instant::now();
            match run(&module, &elf) {
                Ok(code) if code & 0xff == expected => {
                    round_secs += start.elapsed().as_secs_f64();
                    active.push((*name, *run));
                }
                Ok(code) => results.push(error_row(
                    fixture,
                    name,
                    &format!("exit {code}, expected {expected}"),
                )),
                Err(error) => results.push(error_row(fixture, name, &error)),
            }
        }
        let rounds = ((BUDGET_SECS / round_secs) as usize).clamp(5, 200);
        let mut samples: Vec<Vec<f64>> = vec![Vec::new(); active.len()];
        for round in 0..rounds {
            for k in 0..active.len() {
                let i = (round + k) % active.len();
                let (_, run) = active[i];
                let start = Instant::now();
                run(&module, &elf).expect("run already succeeded once");
                samples[i].push(start.elapsed().as_secs_f64() * 1e3);
                if let Some(mhz) = core_mhz() {
                    clock.push(mhz as f64);
                }
            }
        }
        for ((name, _), mut s) in active.iter().zip(samples) {
            let p50 = median(&mut s);
            eprintln!("{fixture:14} {name:16} {p50:9.3} ms ({rounds} rounds)");
            results.push(format!(
                "{{\"fixture\":\"{fixture}\",\"engine\":\"{name}\",\"rounds\":{rounds},\"median_ms\":{p50:.4},\"min_ms\":{:.4},\"max_ms\":{:.4}}}",
                s[0],
                s[s.len() - 1]
            ));
        }
    }
    let (lo, mid, hi) = if clock.is_empty() {
        (0.0, 0.0, 0.0)
    } else {
        let m = median(&mut clock);
        (clock[clock.len() / 20], m, clock[clock.len() * 19 / 20])
    };
    println!(
        "{{\"measure\":\"in-process, interleaved, warm\",\"libriscv\":\"{}\",\"core_mhz\":{{\"p5\":{lo},\"median\":{mid},\"p95\":{hi}}},\"results\":[{}]}}",
        libriscv_name(),
        results.join(",")
    );
}

fn error_row(fixture: &str, engine: &str, error: &str) -> String {
    eprintln!("{fixture:14} {engine:16} not timed: {error}");
    format!(
        "{{\"fixture\":\"{fixture}\",\"engine\":\"{engine}\",\"error\":{:?}}}",
        error
    )
}
