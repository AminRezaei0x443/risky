//! Embed Risky as a host for compiled tool plugins.
//!
//! The story: an agentic framework wants to run *untrusted* tool
//! plugins. Each plugin is an ordinary program compiled to RISC-V
//! (RV64GC) — no special SDK, no syscalls required for pure compute.
//! The host loads the plugin, supplies arguments, runs it with checked guest
//! memory and an instruction budget, and reads back the result. Budget checks
//! occur at engine checkpoints; host adapters remain part of the trust boundary.
//!
//! This example uses the `callable` fixture (exports `add_one` and
//! `square`) as a stand-in plugin. Run with:
//!
//! ```text
//! cargo run -p mcp-plugin-example -- [path/to/plugin.elf]
//! ```

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use risky_runtime::{
    Cap, CapCheck, CapDecision, Caps, Engine, Limits, Manifest, Module, ModuleConfig, Runtime,
    Tracer, TypedCallError, TypedCallResult, declare_calls,
};

// Declare the plugin's exported ABI on the host side. Each line
// generates a type-safe wrapper that handles argument marshalling
// and return-value unpacking; the symbol name is taken from the
// function name. Add a line per export the plugin advertises.
// `&[u8]` / `&str` args auto-marshal: the host writes them into the
// guest's mmap region and passes (ptr, len) — no plugin-side ABI.
declare_calls! {
    fn add_one(x: u64) -> u64;
    fn square(x: u64) -> u64;
    fn sum_bytes(input: &[u8]) -> u64;
}

/// A `Tracer` that meters plugin activity — the kind of thing a host
/// uses to bill compute or enforce policy. Counts JIT block compiles
/// (cold-start work), syscalls (host-touchpoint surface), and
/// capability checks (the audit trail).
#[derive(Default)]
struct Metering {
    compiles: AtomicU64,
    syscalls: AtomicU64,
    cap_allows: AtomicU64,
    cap_denies: AtomicU64,
}

impl Tracer for Metering {
    fn on_block_compile(&self, _pc: u64, _ops: usize) {
        self.compiles.fetch_add(1, Ordering::Relaxed);
    }
    fn on_syscall(&self, _nr: u64, _args: &[u64; 6]) {
        self.syscalls.fetch_add(1, Ordering::Relaxed);
    }
    fn on_cap_check(&self, _op: &CapCheck, decision: &CapDecision) {
        match decision {
            CapDecision::Allow => self.cap_allows.fetch_add(1, Ordering::Relaxed),
            CapDecision::Deny(_) | CapDecision::Halt(_) => {
                self.cap_denies.fetch_add(1, Ordering::Relaxed)
            }
        };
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
    //    supports (JIT on aarch64, fast interpreter elsewhere). The
    //    `Runtime::builder()` chain is the recommended construction
    //    surface — each setter chains, `.build(&module)` finalizes.
    let sandbox_limits = Limits { instruction_limit: 10_000_000, ..Limits::default() };

    // 4. Invoke exported handlers through the typed wrappers — no
    //    `CallTarget::Symbol` strings, no manual argument packing.
    //    Buffer args are auto-staged into guest memory: the host
    //    mmap's a region inside the guest's address space, copies
    //    the payload in, and hands the guest (ptr, len) — exactly
    //    as if the guest had called mmap itself.
    {
        // caps now default-deny, so the host buffer alloc behind a
        // `&[u8]` arg needs an explicit Cap::Mem grant. Grant exactly that.
        let mut rt = Runtime::builder()
            .engine(Engine::best())
            .limits(sandbox_limits.clone())
            .caps(Caps::empty().grant(Cap::Mem { read: 0..u64::MAX, write: 0..u64::MAX }))
            .build(&module)
            .unwrap();
        report("add_one(41)", add_one(&mut rt, &module, 41));
        report("square(9)", square(&mut rt, &module, 9));
        report(
            "sum_bytes(\"hello, plugin!\")",
            sum_bytes(&mut rt, &module, b"hello, plugin!"),
        );
    }

    // 5. Engine-agreement check: every engine must produce identical
    //    results. JIT (the default) must match the reference interp.
    println!("\nengine agreement check (square 12 -> expect 144):");
    for engine in [Engine::Reference, Engine::Fast, Engine::Jit] {
        let mut rt = Runtime::builder()
            .engine(engine)
            .limits(sandbox_limits.clone())
            .build(&module)
            .unwrap();
        report(&format!("[{engine:?}] square(12)"), square(&mut rt, &module, 12));
    }

    // 6. Enforcement: a tiny budget against a large workload trips
    //    the limit instead of running to completion. The typed
    //    wrapper surfaces this as `TypedCallResult::LimitReached`.
    println!("\nresource-limit enforcement (square 1_000_000, budget 1_000 insns):");
    let mut rt = Runtime::builder()
        .limits(Limits { instruction_limit: 1_000, ..Limits::default() })
        .build(&module)
        .unwrap();
    report("square(1_000_000)", square(&mut rt, &module, 1_000_000));

    // 6b. Manifest validation: plugins advertise required caps; the
    //     host's grant set is checked at instantiate. Missing kinds
    //     fail fast — the guest never runs.
    println!("\nmanifest mismatch fails fast (plugin wants Net, host grants empty):");
    let strict_manifest = Manifest::empty().requires(Cap::Net {
        dial: vec![],
        listen: vec![],
    });
    match Runtime::builder()
        .caps(Caps::empty())
        .manifest(strict_manifest)
        .build(&module)
    {
        Ok(_) => println!("  unexpectedly built"),
        Err(e) => println!("  refused at build: {e}"),
    }

    // 7. Observability: attach a metering tracer and read back how
    //    much work an invocation cost. Used in production hosts to
    //    bill compute or audit the capability surface a plugin
    //    touches.
    //
    //    Note: JIT blocks are cached at the Module level, so we parse
    //    a fresh Module here — a brand-new plugin instance with a
    //    cold cache — to observe the cold-start compiles. Reusing
    //    `module` above would report 0 compiles since its cache is
    //    already warm.
    println!("\nmetering via Tracer (fresh instance, square 20):");
    if let Ok(fresh_bytes) = std::fs::read(&plugin_path)
        && let Ok(fresh) = Module::from_elf(fresh_bytes, &ModuleConfig::new())
    {
        let meter = Arc::new(Metering::default());
        let mut rt = Runtime::builder()
            .limits(sandbox_limits.clone())
            .tracer(meter.clone())
            .build(&fresh)
            .unwrap();
        report("square(20)", square(&mut rt, &fresh, 20));
        // Exercise a buffer call too so the cap audit has something
        // to show.
        report("sum_bytes(b\"hi\")", sum_bytes(&mut rt, &fresh, b"hi"));
        println!(
            "  blocks compiled: {}, syscalls: {}, cap allows: {}, cap denies: {}",
            meter.compiles.load(Ordering::Relaxed),
            meter.syscalls.load(Ordering::Relaxed),
            meter.cap_allows.load(Ordering::Relaxed),
            meter.cap_denies.load(Ordering::Relaxed),
        );
    }

    ExitCode::SUCCESS
}

/// Pretty-print a typed-call outcome.
fn report(label: &str, r: Result<TypedCallResult<u64>, TypedCallError>) {
    match r {
        Ok(TypedCallResult::Returned(v)) => println!("  {label} = {v}"),
        Ok(TypedCallResult::LimitReached(which)) => {
            println!("  {label} -> limit reached: {which}");
        }
        Ok(TypedCallResult::Exited(c)) => println!("  {label} -> guest exited with {c}"),
        Ok(TypedCallResult::Trapped(t)) => println!("  {label} -> trap: {t:?}"),
        Ok(TypedCallResult::Halted(r)) => println!("  {label} -> halted by policy: {r}"),
        Ok(TypedCallResult::TestSignal { raw }) => {
            println!("  {label} -> test-runner signal {raw:#x}");
        }
        Err(e) => println!("  {label} -> error: {e}"),
    }
}

/// Path to the in-repo `callable` fixture, relative to this crate.
fn default_plugin_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../elfs/bench/target/riscv64imac-unknown-none-elf/release/callable")
}
