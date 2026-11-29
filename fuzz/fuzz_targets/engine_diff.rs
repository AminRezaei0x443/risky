#![no_main]
//! Differential fuzzing of the execution engines.
//!
//! The input becomes the text segment of a guest with one writable data
//! page. The reference interpreter runs it first with a small instruction
//! limit. If it stops for any other reason (exit, trap, denied host call),
//! the predecoded interpreter and, on x86-64/AArch64, the baseline JIT must
//! stop the same way with the same registers, PC, `instret`, `fcsr`, and
//! guest memory. They get a larger limit because they check limits only at
//! batch or block boundaries. Runs the reference stops on its limit are
//! skipped, since random code often loops.
use libfuzzer_sys::fuzz_target;
use risky_runtime::{Module, ModuleConfig, RunOutcome, Runtime, RuntimeConfig};

const TEXT: u64 = 0x10000;
const DATA: u64 = 0x20000;
const REFERENCE_LIMIT: u64 = 4_096;
const ENGINE_LIMIT: u64 = 1_000_000;

fn elf(text: &[u8]) -> Vec<u8> {
    let text_off = 0x1000usize;
    let mut out = vec![0u8; text_off + text.len()];
    out[0..4].copy_from_slice(b"\x7fELF");
    out[4] = 2;
    out[5] = 1;
    out[6] = 1;
    let mut put = |at: usize, bytes: &[u8]| out[at..at + bytes.len()].copy_from_slice(bytes);
    put(0x10, &2u16.to_le_bytes());
    put(0x12, &243u16.to_le_bytes());
    put(0x14, &1u32.to_le_bytes());
    put(0x18, &TEXT.to_le_bytes());
    put(0x20, &0x40u64.to_le_bytes());
    put(0x34, &64u16.to_le_bytes());
    put(0x36, &56u16.to_le_bytes());
    put(0x38, &2u16.to_le_bytes());
    let segments = [
        (
            5u32,
            text_off as u64,
            TEXT,
            text.len() as u64,
            text.len() as u64,
        ), // R | X
        (6u32, 0, DATA, 0, 0x1000), // R | W, zeroed
    ];
    for (i, (flags, offset, vaddr, filesz, memsz)) in segments.into_iter().enumerate() {
        let ph = 0x40 + i * 56;
        put(ph, &1u32.to_le_bytes());
        put(ph + 4, &flags.to_le_bytes());
        put(ph + 8, &offset.to_le_bytes());
        put(ph + 0x10, &vaddr.to_le_bytes());
        put(ph + 0x18, &vaddr.to_le_bytes());
        put(ph + 0x20, &filesz.to_le_bytes());
        put(ph + 0x28, &memsz.to_le_bytes());
        put(ph + 0x30, &0x1000u64.to_le_bytes());
    }
    out[text_off..].copy_from_slice(text);
    out
}

struct Observed {
    outcome: String,
    cpu: String,
    memory: Vec<u8>,
}

fn observe(
    module: &Module,
    limit: u64,
    engine: fn(&mut Runtime) -> RunOutcome,
) -> Option<Observed> {
    let mut config = RuntimeConfig {
        mem_base: 0,
        mem_size: 0x30000,
        linux_stack: false,
        ..RuntimeConfig::default()
    };
    config.limits.instruction_limit = limit;
    let mut runtime = Runtime::instantiate(module, config).ok()?;
    let outcome = engine(&mut runtime);
    let cpu = runtime.cpu();
    let cpu = format!(
        "{:?} {:?} pc={:#x} instret={} fcsr={:#x}",
        cpu.xregs, cpu.fregs, cpu.pc, cpu.instret, cpu.fcsr
    );
    let mem = runtime.mem();
    let memory = mem
        .read_bytes_unchecked(mem.base(), mem.size())
        .ok()?
        .to_vec();
    Some(Observed {
        outcome: format!("{outcome:?}"),
        cpu,
        memory,
    })
}

fuzz_target!(|data: &[u8]| {
    if data.len() < 4 || data.len() > 1024 {
        return;
    }
    // An all-zero word after the input is an illegal instruction, so falling
    // off the end traps instead of running into unmapped memory.
    let mut text = data[..data.len() & !1].to_vec();
    text.extend_from_slice(&[0; 4]);
    let Ok(module) = Module::from_elf(elf(&text), &ModuleConfig::new()) else {
        return;
    };
    let Some(reference) = observe(&module, REFERENCE_LIMIT, <Runtime>::run) else {
        return;
    };
    if reference.outcome.starts_with("LimitReached") {
        return;
    }
    let mut engines: Vec<(&str, fn(&mut Runtime) -> RunOutcome)> =
        vec![("predecoded", <Runtime>::run_fast)];
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    engines.push(("jit", <Runtime>::run_jit));
    for (name, engine) in engines {
        let other = observe(&module, ENGINE_LIMIT, engine).expect("instantiated once already");
        assert_eq!(reference.outcome, other.outcome, "{name} outcome");
        assert_eq!(reference.cpu, other.cpu, "{name} CPU state");
        if let Some(i) = reference
            .memory
            .iter()
            .zip(&other.memory)
            .position(|(a, b)| a != b)
        {
            panic!("{name} memory differs at {i:#x}");
        }
    }
});
