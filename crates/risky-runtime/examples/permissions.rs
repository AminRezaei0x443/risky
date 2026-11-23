//! Run a guest with file access scoped to two paths, then print the
//! permission trail. Build the guest with `bash elfs/guests/build.sh`, then
//! run `cargo run -p risky-runtime --features linux --example permissions`
//! from the repository root.
use risky_runtime::{
    Cap, CapCheck, CapDecision, Caps, FileOps, Limits, Module, ModuleConfig, PathPattern,
    RunOutcome, Runtime, RuntimeConfig, Tracer, syscall_required_cap,
};
use risky_syscall::{
    LinuxLike,
    vfs_v2::{HostDirFs, MountTable},
};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Records every capability decision for file, network, clock, randomness,
/// and process syscalls, and every denial.
#[derive(Default)]
struct PermissionTrail(Mutex<Vec<String>>);

impl Tracer for PermissionTrail {
    fn on_cap_check(&self, check: &CapCheck, decision: &CapDecision) {
        let CapCheck::Syscall { nr, .. } = check else {
            return;
        };
        let name = match nr {
            35 => "unlinkat".to_string(),
            56 => "openat".to_string(),
            79 => "newfstatat".to_string(),
            _ => format!("syscall {nr}"),
        };
        let entry = match decision {
            CapDecision::Allow if syscall_required_cap(*nr).is_some() => format!("allow {name}"),
            CapDecision::Allow => return,
            CapDecision::Deny(reason) => format!("deny  {name}: {reason}"),
            CapDecision::Halt(reason) => format!("halt  {name}: {reason}"),
        };
        self.0.lock().unwrap().push(entry);
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let guest = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "elfs/guests/file_io".into());
    let module = Module::from_elf(std::fs::read(&guest)?, &ModuleConfig::new())?;

    // A host directory that the guest sees as /data.
    let dir = std::env::temp_dir().join(format!("risky-permissions-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("in.txt"), "hello from the host\n")?;

    // The guest may read /data/in.txt and create or write /data/out.txt.
    // Every other path is denied, even though the mount is writable.
    let caps = Caps::empty()
        .grant(Cap::File {
            paths: vec![PathPattern::Exact("/data/in.txt".into())],
            ops: FileOps::READ,
        })
        .grant(Cap::File {
            paths: vec![PathPattern::Exact("/data/out.txt".into())],
            ops: FileOps {
                read: false,
                write: true,
                stat: false,
            },
        });
    let trail = Arc::new(PermissionTrail::default());
    let config = RuntimeConfig {
        caps,
        tracer: Some(trail.clone()),
        limits: Limits {
            instruction_limit: 10_000_000,
            syscall_limit: 1_000,
            output_byte_limit: 64 * 1024,
            wall_deadline: Some(Duration::from_secs(2)),
            ..Limits::default()
        },
        ..RuntimeConfig::default()
    };
    let mount = HostDirFs::new(&dir)?.writable(true);
    let mut handler = LinuxLike::new().with_vfs(MountTable::new().mount("/data", mount));
    handler.passthrough_io = false;

    let mut runtime = Runtime::instantiate_with(&module, config, handler)?;
    let outcome = runtime.run_engine();

    for entry in trail.0.lock().unwrap().iter() {
        println!("{entry}");
    }
    println!(
        "out.txt: {:?}",
        std::fs::read_to_string(dir.join("out.txt"))?
    );
    std::fs::remove_dir_all(&dir)?;
    match outcome {
        RunOutcome::Exited(0) => Ok(()),
        other => Err(format!("guest did not exit cleanly: {other:?}").into()),
    }
}
