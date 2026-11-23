//! Execute a Python report in a static RISC-V CPython guest.
//!
//! Build with `bash elfs/cpython/build.sh`, then run:
//! `cargo run --release -p risky-runtime --features linux --example python`.
//! Optional arguments: `<guest-elf> <stdlib-directory>`.
mod support;

use risky_runtime::{Cap, FileOps, Module, ModuleConfig, PathPattern, Runtime};
use risky_syscall::LinuxLike;
use risky_syscall::vfs_v2::{HostDirFs, MountTable};
use std::error::Error;
use std::io;

fn main() -> Result<(), Box<dyn Error>> {
    let root = support::root();
    let mut args = std::env::args_os().skip(1);
    let binary = args
        .next()
        .map_or_else(|| root.join("elfs/cpython/python-rv64"), Into::into);
    let stdlib = args.next().map_or_else(
        || root.join("elfs/cpython/.src/Python-3.12.3/Lib"),
        Into::into,
    );
    if args.next().is_some() {
        return Err("usage: python [guest-elf [stdlib-directory]]".into());
    }
    let bytes = std::fs::read(&binary).map_err(|err| {
        io::Error::new(
            err.kind(),
            format!(
                "{}: {err}; build the guest with bash elfs/cpython/build.sh",
                binary.display()
            ),
        )
    })?;
    let module = Module::from_elf(bytes, &ModuleConfig::new())?;
    let mut config = support::config(512 * 1024 * 1024);
    config.caps = config.caps.grant(Cap::File {
        paths: vec![PathPattern::Prefix("/py/".into())],
        ops: FileOps {
            read: true,
            write: false,
            stat: true,
        },
    });
    config.argv = [
        "/py/bin/python3",
        "-S",
        "-c",
        include_str!("../../../examples/python/report.py"),
    ]
    .iter()
    .map(|arg| arg.as_bytes().to_vec())
    .collect();
    config.envp = vec![
        b"PYTHONHOME=/py".to_vec(),
        b"PYTHONDONTWRITEBYTECODE=1".to_vec(),
        b"PYTHONHASHSEED=0".to_vec(),
    ];
    // The backend enforces read-only access in addition to the declared grant.
    let mount = HostDirFs::new(stdlib).map_err(|err| io::Error::other(err.to_string()))?;
    let handler = LinuxLike::new().with_vfs(MountTable::new().mount("/py/lib/python3.12", mount));
    support::run(Runtime::instantiate_with(&module, config, handler)?)
}
