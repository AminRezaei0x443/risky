//! Shared configuration for the language examples.
use risky_runtime::{Cap, Caps, Engine, Limits, RunOutcome, Runtime, RuntimeConfig};
use std::error::Error;
use std::path::PathBuf;
use std::time::Duration;

pub(super) fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

pub(super) fn config(memory: usize) -> RuntimeConfig {
    RuntimeConfig {
        engine: Engine::best(),
        mem_size: memory,
        stack_top: memory as u64,
        // Allow allocation without granting filesystem, network, or process access.
        caps: Caps::empty().grant(Cap::Mem {
            read: 0..memory as u64,
            write: 0..memory as u64,
        }),
        limits: Limits {
            instruction_limit: 2_000_000_000,
            syscall_limit: 100_000,
            output_byte_limit: 64 * 1024,
            wall_deadline: Some(Duration::from_secs(30)),
            ..Limits::default()
        },
        ..RuntimeConfig::default()
    }
}

pub(super) fn run(mut runtime: Runtime) -> Result<(), Box<dyn Error>> {
    runtime.syscalls.passthrough_io = false;
    let outcome = runtime.run_engine();
    print!(
        "{}",
        String::from_utf8_lossy(&runtime.syscalls.captured_stdout)
    );
    eprint!(
        "{}",
        String::from_utf8_lossy(&runtime.syscalls.captured_stderr)
    );
    if !matches!(outcome, RunOutcome::Exited(0)) {
        return Err(format!("guest execution failed: {outcome:?}").into());
    }
    Ok(())
}
