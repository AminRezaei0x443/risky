//! Replay behaviors of the `DescriptorLifecycle` TLA+ model against the
//! runtime.
//!
//! `scripts/tla-traces.sh` asks TLC for random behaviors of
//! `tools/tla/DescriptorLifecycleTrace.tla`, which records every attempted
//! `openat`, `read`/`write`, and `close` and whether the model allows it, and
//! writes them to `tools/tla/traces/*.trace`. This test performs each step as
//! a real system call, through the capability mediator, `LinuxLike`, and a
//! writable `HostDirFs`, and checks that:
//!
//! - every step the model allows succeeds, and every step it refuses fails;
//! - `openat` returns the descriptor the model assigns (the lowest free);
//! - only allowed writes change the granted file, and the file outside the
//!   grant never changes.
//!
//! The model's `inside` path is `/data/inside.txt`, granted with the
//! configuration's operations; `outside` is `/data/outside.txt`, with no
//! grant.

#![cfg(feature = "linux")]

use risky_runtime::{Cap, Caps, FileOps, Module, ModuleConfig, PathPattern, RunOutcome, Runtime, RuntimeConfig, Trap};
use risky_syscall::LinuxLike;
use risky_syscall::vfs_v2::{HostDirFs, MountTable};
use std::path::{Path, PathBuf};

const CODE: u64 = 0x1_0000;
const DATA: u64 = 0x1_1000;
const BUF: u64 = DATA + 0x100;

/// An ELF with `ecall; ebreak` at [`CODE`] and a writable page at [`DATA`].
fn elf() -> Vec<u8> {
    let mut o = vec![0u8; 0x2000];
    o[0..4].copy_from_slice(b"\x7fELF");
    o[4] = 2;
    o[5] = 1;
    o[6] = 1;
    o[0x10] = 2;
    o[0x12] = 243;
    o[0x14] = 1;
    o[0x18..0x20].copy_from_slice(&CODE.to_le_bytes());
    o[0x20] = 0x40;
    o[0x34] = 64;
    o[0x36] = 56;
    o[0x38] = 2;
    for (i, (vaddr, off, flags, size)) in [(CODE, 0x1000u64, 5u32, 8u64), (DATA, 0x1008, 6, 0x1000)].into_iter().enumerate() {
        let ph = 0x40 + 56 * i;
        o[ph] = 1;
        o[ph + 4..ph + 8].copy_from_slice(&flags.to_le_bytes());
        o[ph + 8..ph + 16].copy_from_slice(&off.to_le_bytes());
        o[ph + 16..ph + 24].copy_from_slice(&vaddr.to_le_bytes());
        o[ph + 24..ph + 32].copy_from_slice(&vaddr.to_le_bytes());
        let filesz: u64 = if i == 0 { size } else { 0 };
        o[ph + 32..ph + 40].copy_from_slice(&filesz.to_le_bytes());
        o[ph + 40..ph + 48].copy_from_slice(&size.to_le_bytes());
        o[ph + 48..ph + 56].copy_from_slice(&0x1000u64.to_le_bytes());
    }
    o[0x1000..0x1004].copy_from_slice(&0x0000_0073u32.to_le_bytes()); // ecall
    o[0x1004..0x1008].copy_from_slice(&0x0010_0073u32.to_le_bytes()); // ebreak
    o
}

struct Replay {
    rt: Runtime,
    dir: PathBuf,
}

impl Replay {
    fn new(module: &Module, ops: FileOps, tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("risky-tla-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("inside.txt"), "inside").unwrap();
        std::fs::write(dir.join("outside.txt"), "outside").unwrap();
        let caps = Caps::empty().grant(Cap::File { paths: vec![PathPattern::Exact("/data/inside.txt".into())], ops });
        let fs = MountTable::new().mount("/data", HostDirFs::new(&dir).unwrap().writable(true));
        let mut handler = LinuxLike::new().with_vfs(fs);
        handler.passthrough_io = false;
        let mut rt = Runtime::instantiate_with(module, RuntimeConfig { caps, ..RuntimeConfig::default() }, handler).unwrap();
        let mem = rt.mem();
        risky_core::LoaderMemory::write_bytes_unchecked(mem, DATA, b"/data/inside.txt\0").unwrap();
        risky_core::LoaderMemory::write_bytes_unchecked(mem, DATA + 0x40, b"/data/outside.txt\0").unwrap();
        Self { rt, dir }
    }

    /// Perform one system call and return `a0`.
    fn syscall(&mut self, nr: u64, args: [u64; 4]) -> i64 {
        let cpu = self.rt.cpu_mut();
        cpu.set_x(17, nr);
        for (i, a) in args.into_iter().enumerate() {
            cpu.set_x(10 + i as u8, a);
        }
        cpu.pc = CODE;
        let outcome = self.rt.run();
        assert!(matches!(outcome, RunOutcome::Trapped(Trap::Breakpoint { .. })), "{outcome:?}");
        self.rt.cpu().x(10) as i64
    }

    fn file(&self, name: &str) -> String {
        std::fs::read_to_string(self.dir.join(name)).unwrap()
    }
}

impl Drop for Replay {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn replay(trace_file: &str, ops: FileOps) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/tla/traces").join(trace_file);
    let text = std::fs::read_to_string(&path).unwrap();
    let module = Module::from_elf(elf(), &ModuleConfig::new()).unwrap();
    let (mut steps, mut allowed) = (0, 0);
    for (n, trace) in text.split("\n\n").enumerate() {
        let mut r = Replay::new(&module, ops, &format!("{trace_file}-{n}"));
        let mut wrote = false;
        for line in trace.lines() {
            let w: Vec<&str> = line.split(' ').collect();
            let what = format!("trace {n}, `{line}`");
            let ok = |s: &str| s == "ok";
            match w[..] {
                ["open", path, rights, outcome, fd] => {
                    let addr = if path == "inside" { DATA } else { DATA + 0x40 };
                    let flags = match rights {
                        "read" => 0,
                        "write" => 1,
                        _ => 2,
                    };
                    let got = r.syscall(56, [(-100i64) as u64, addr, flags, 0]);
                    if ok(outcome) {
                        assert_eq!(got, fd.parse::<i64>().unwrap(), "{what}: wrong descriptor");
                    } else {
                        assert!(got < 0, "{what}: allowed, returned {got}");
                    }
                    allowed += usize::from(ok(outcome));
                }
                ["use", fd, op, outcome] => {
                    let fd: u64 = fd.parse().unwrap();
                    let got = match op {
                        "read" => r.syscall(63, [fd, BUF, 16, 0]),
                        _ => r.syscall(64, [fd, DATA, 1, 0]), // writes "/"
                    };
                    assert_eq!(got >= 0, ok(outcome), "{what}: returned {got}");
                    wrote |= op == "write" && ok(outcome);
                    allowed += usize::from(ok(outcome));
                }
                ["close", fd, outcome] => {
                    let got = r.syscall(57, [fd.parse().unwrap(), 0, 0, 0]);
                    assert_eq!(got == 0, ok(outcome), "{what}: returned {got}");
                    allowed += usize::from(ok(outcome));
                }
                _ => panic!("bad step `{line}`"),
            }
            steps += 1;
            assert_eq!(r.file("outside.txt"), "outside", "{what}: the file outside the grant changed");
            if !wrote {
                assert_eq!(r.file("inside.txt"), "inside", "{what}: changed without an allowed write");
            }
        }
    }
    eprintln!("{trace_file}: {steps} steps replayed, {allowed} allowed by the model");
    assert!(steps > 1000 && allowed > 100, "too few steps exercised");
}

#[test]
fn read_only_grant_matches_the_model() {
    replay("DescriptorLifecycle.trace", FileOps::READ);
}

#[test]
fn read_write_grant_matches_the_model() {
    replay("DescriptorLifecycle_rw.trace", FileOps::ALL);
}
