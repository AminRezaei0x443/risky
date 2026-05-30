//! Embedding `risky` as a safeMCP-style plugin host.
//!
//! The story: an agentic framework wants to run *untrusted* tool
//! plugins. Each plugin is an ordinary program compiled to RISC-V
//! (RV64GC) — no special SDK, no syscalls required for pure compute.
//! The host loads the plugin, hands it arguments, runs it under a
//! sandbox with hard resource limits, and reads back the result. A
//! runaway or malicious plugin can only burn its instruction budget;
//! it never escapes the guest address space.
//!
//! This example uses the `callable` fixture (exports `add_one` and
//! `square`) as a stand-in plugin. Run with:
//!
//! ```text
//! cargo run -p mcp-plugin-example -- [path/to/plugin.elf]
//! ```
//!
//! The flow is the same one a real host would follow:
//!   1. Parse the plugin once into a `Module` (the shared code cache).
//!   2. Instantiate a `Runtime` per invocation with a sandbox profile.
//!   3. `call` an exported symbol with arguments; inspect the result.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use risky_runtime::{
    CallResult, CallTarget, Engine, Limits, Module, ModuleConfig, Runtime, RuntimeConfig, Tracer,
};

/// A `Tracer` that meters plugin activity — the kind of thing a host
/// uses to bill compute or enforce policy. Counts JIT block compiles
/// (cold-start work) and syscalls (capability surface).
#[derive(Default)]
struct Metering {
    compiles: AtomicU64,
    syscalls: AtomicU64,
}

impl Tracer for Metering {
    fn on_block_compile(&self, _pc: u64, _ops: usize) {
        self.compiles.fetch_add(1, Ordering::Relaxed);
    }
    fn on_syscall(&self, _nr: u64) {
        self.syscalls.fetch_add(1, Ordering::Relaxed);
    }
}

fn main() -> ExitCode {
    // 1. Locate the plugin. Default to the in-repo fixture so the
    //    example runs with no arguments; accept an override path.
    let plugin_path = std::env::args().nth(1).map_or_else(default_plugin_path, PathBuf::from);

    let bytes = match std::fs::read(&plugin_path) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("could not read plugin {}: {e}", plugin_path.display());
            eprintln!(
                "hint: build the fixture with\n  \
                 (cd elfs/bench && cargo build --release --bin callable \
                 --target riscv64imac-unknown-none-elf)"
            );
            return ExitCode::FAILURE;
        }
    };

    // 2. Parse once. A `Module` is an immutable, shareable code cache:
    //    cloning it or spawning many runtimes from it never re-parses.
    let module = match Module::from_elf(bytes, &ModuleConfig::new()) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("not a valid RISC-V plugin: {e}");
            return ExitCode::FAILURE;
        }
    };
    println!("loaded plugin: {}", plugin_path.display());

    // 3. A sandbox profile: cap the instruction budget so a misbehaving
    //    plugin can't spin forever, and pick the fastest engine the host
    //    supports (JIT on aarch64, fast interpreter elsewhere).
    let sandbox = RuntimeConfig::default()
        .with_engine(Engine::best())
        .with_limits(Limits { instruction_limit: 10_000_000, ..Limits::default() });

    // 4. Invoke exported handlers by symbol, as a host would dispatch a
    //    tool call. One fresh runtime per call keeps invocations isolated.
    invoke(&module, &sandbox, "add_one", &[41]);
    invoke(&module, &sandbox, "square", &[9]);

    // 5. Same plugin, but show that all engines agree — the JIT result
    //    must match the reference interpreter bit-for-bit.
    println!("\nengine agreement check (square 12 -> expect 144):");
    for engine in [Engine::Reference, Engine::Fast, Engine::Jit] {
        let cfg = sandbox.clone().with_engine(engine);
        invoke(&module, &cfg, "square", &[12]);
    }

    // 6. Enforcement: a tiny budget against a large workload trips the
    //    limit instead of running to completion. `square` loops `n`
    //    times, so n=1_000_000 needs more than 1_000 instructions.
    println!("\nresource-limit enforcement (square 1_000_000, budget 1_000 insns):");
    let tight = sandbox.clone().with_limits(Limits {
        instruction_limit: 1_000,
        ..Limits::default()
    });
    invoke(&module, &tight, "square", &[1_000_000]);

    // 7. Observability: attach a metering tracer and read back how much
    //    work an invocation cost. A host uses this to bill compute or
    //    audit the capability surface a plugin touches.
    //
    //    Note: JIT blocks are cached at the Module level, so we parse a
    //    fresh Module here — a brand-new plugin instance with a cold
    //    cache — to observe the cold-start compiles. Reusing `module`
    //    above would report 0 compiles since its cache is already warm.
    println!("\nmetering via Tracer (fresh instance, square 20):");
    if let Ok(fresh_bytes) = std::fs::read(&plugin_path)
        && let Ok(fresh) = Module::from_elf(fresh_bytes, &ModuleConfig::new())
    {
        let meter = Arc::new(Metering::default());
        let metered = sandbox.clone().with_tracer(meter.clone());
        invoke(&fresh, &metered, "square", &[20]);
        println!(
            "  blocks compiled: {}, syscalls: {}",
            meter.compiles.load(Ordering::Relaxed),
            meter.syscalls.load(Ordering::Relaxed),
        );
    }

    ExitCode::SUCCESS
}

/// Instantiate a fresh sandboxed runtime and call one exported symbol.
fn invoke(module: &Module, cfg: &RuntimeConfig, symbol: &str, args: &[u64]) {
    let mut rt = match Runtime::instantiate(module, cfg.clone()) {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("  instantiate failed: {e}");
            return;
        }
    };
    match rt.call(module, CallTarget::Symbol(symbol), args) {
        Ok(CallResult::Returned { a0, .. }) => {
            println!("  [{:?}] {symbol}({args:?}) = {a0}", cfg.engine);
        }
        Ok(CallResult::LimitReached(which)) => {
            println!("  [{:?}] {symbol}({args:?}) -> limit reached: {which}", cfg.engine);
        }
        Ok(CallResult::Exited(code)) => {
            println!("  [{:?}] {symbol}({args:?}) -> guest exited with {code}", cfg.engine);
        }
        Ok(CallResult::Trapped(t)) => {
            println!("  [{:?}] {symbol}({args:?}) -> trap: {t:?}", cfg.engine);
        }
        Err(e) => {
            println!("  [{:?}] {symbol}: {e}", cfg.engine);
        }
    }
}

/// Path to the in-repo `callable` fixture, relative to this crate.
fn default_plugin_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../elfs/bench/target/riscv64imac-unknown-none-elf/release/callable")
}
