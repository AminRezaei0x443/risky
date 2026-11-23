//! Execute a JavaScript report in a static RISC-V QuickJS guest.
//!
//! Build with `bash elfs/runtimes/build-quickjs.sh`, then run:
//! `cargo run --release -p risky-runtime --features linux --example javascript`.
//! Optional argument: `<guest-elf>`.
mod support;

use risky_runtime::{Cap, Module, ModuleConfig, Runtime};
use std::error::Error;
use std::io;

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args_os().skip(1);
    let binary = args
        .next()
        .map_or_else(|| support::root().join("elfs/runtimes/qjs"), Into::into);
    if args.next().is_some() {
        return Err("usage: javascript [guest-elf]".into());
    }
    let bytes = std::fs::read(&binary).map_err(|err| {
        io::Error::new(
            err.kind(),
            format!(
                "{}: {err}; build the guest with bash elfs/runtimes/build-quickjs.sh",
                binary.display()
            ),
        )
    })?;
    let module = Module::from_elf(bytes, &ModuleConfig::new())?;
    let mut config = support::config(256 * 1024 * 1024);
    // QuickJS initializes its runtime using clock_gettime.
    config.caps = config.caps.grant(Cap::Time {
        resolution: std::time::Duration::from_nanos(1),
    });
    config.argv = [
        "qjs",
        "-e",
        include_str!("../../../examples/javascript/report.js"),
    ]
    .iter()
    .map(|arg| arg.as_bytes().to_vec())
    .collect();
    // The default Linux adapter exposes no files; source is supplied in argv.
    support::run(Runtime::instantiate(&module, config)?)
}
