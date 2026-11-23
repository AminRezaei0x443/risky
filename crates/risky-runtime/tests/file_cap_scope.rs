//! `Cap::File` scope and operation checks for path-taking syscalls.
//!
//! Each test runs a tiny in-memory guest that issues one syscall on an
//! embedded path and exits with the syscall's return value, against a
//! `MountTable` that mounts a temporary host directory at `/data`. The
//! grant covers only `/data/x/`, so `/data/secret.txt` is mounted but out of
//! scope. A denied syscall returns `-EPERM` (-1) without reaching the VFS.

use risky_runtime::{
    Cap, CapCheck, CapDecision, Caps, FileOps, Module, ModuleConfig, PathPattern, RunOutcome,
    Runtime, RuntimeConfig, Tracer,
};
use risky_syscall::LinuxLike;
use risky_syscall::vfs_v2::{HostDirFs, MountTable};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

const ENTRY: u64 = 0x10000;
const EPERM: i32 = -1;
const AT_FDCWD: i32 = -100;
const AT_EMPTY_PATH: i32 = 0x1000;
const O_RDONLY: i32 = 0;
const O_WRONLY: i32 = 1;
const NR_UNLINKAT: u32 = 35;
const NR_OPENAT: u32 = 56;
const NR_NEWFSTATAT: u32 = 79;

/// Third syscall argument.
#[derive(Clone, Copy)]
enum Arg2 {
    Imm(i32),
    /// A stack buffer for `newfstatat`'s `statbuf`.
    StackBuf,
}

fn addi(rd: u32, rs1: u32, imm: i32) -> u32 {
    ((imm as u32 & 0xfff) << 20) | (rs1 << 15) | (rd << 7) | 0x13
}

/// `syscall(nr, dirfd, path, arg2, arg3)` followed by `exit(result)`. The
/// NUL-terminated path follows the code in the same readable segment.
fn guest(nr: u32, dirfd: i32, path: &[u8], arg2: Arg2, arg3: i32) -> Vec<u8> {
    let code = [
        (11 << 7) | 0x17, // auipc a1, 0
        addi(11, 11, 4 * 9),
        addi(10, 0, dirfd),
        match arg2 {
            Arg2::Imm(v) => addi(12, 0, v),
            Arg2::StackBuf => addi(12, 2, -256),
        },
        // Values such as AT_EMPTY_PATH (0x1000) exceed addi's 12-bit range.
        if arg3 != 0 && arg3 & 0xfff == 0 {
            (arg3 as u32 & 0xffff_f000) | (13 << 7) | 0x37 // lui a3, arg3 >> 12
        } else {
            addi(13, 0, arg3)
        },
        addi(17, 0, nr as i32),
        0x0000_0073, // ecall
        addi(17, 0, 93),
        0x0000_0073, // ecall: exit(a0)
    ];
    let mut text: Vec<u8> = code.iter().flat_map(|w| w.to_le_bytes()).collect();
    text.extend_from_slice(path);
    text.push(0);
    elf(&text)
}

fn elf(text: &[u8]) -> Vec<u8> {
    let off = 0x1000usize;
    let mut out = vec![0u8; off + text.len()];
    out[0..4].copy_from_slice(b"\x7fELF");
    out[4] = 2;
    out[5] = 1;
    out[6] = 1;
    let put = |out: &mut Vec<u8>, at: usize, bytes: &[u8]| {
        out[at..at + bytes.len()].copy_from_slice(bytes)
    };
    put(&mut out, 0x10, &2u16.to_le_bytes());
    put(&mut out, 0x12, &243u16.to_le_bytes());
    put(&mut out, 0x14, &1u32.to_le_bytes());
    put(&mut out, 0x18, &ENTRY.to_le_bytes());
    put(&mut out, 0x20, &0x40u64.to_le_bytes());
    put(&mut out, 0x34, &64u16.to_le_bytes());
    put(&mut out, 0x36, &56u16.to_le_bytes());
    put(&mut out, 0x38, &1u16.to_le_bytes());
    let ph = 0x40;
    put(&mut out, ph, &1u32.to_le_bytes());
    put(&mut out, ph + 4, &5u32.to_le_bytes()); // R | X
    put(&mut out, ph + 8, &(off as u64).to_le_bytes());
    put(&mut out, ph + 0x10, &ENTRY.to_le_bytes());
    put(&mut out, ph + 0x18, &ENTRY.to_le_bytes());
    put(&mut out, ph + 0x20, &(text.len() as u64).to_le_bytes());
    put(&mut out, ph + 0x28, &(text.len() as u64).to_le_bytes());
    put(&mut out, ph + 0x30, &0x1000u64.to_le_bytes());
    out[off..].copy_from_slice(text);
    out
}

/// A host directory with `x/ok.txt` and `secret.txt`, removed on drop.
struct HostTree(PathBuf);

impl HostTree {
    fn new(name: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("risky-file-cap-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("x")).unwrap();
        std::fs::write(dir.join("x/ok.txt"), b"ok").unwrap();
        std::fs::write(dir.join("secret.txt"), b"secret").unwrap();
        Self(dir)
    }
}

impl Drop for HostTree {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Default)]
struct Decisions(Mutex<Vec<String>>);

impl Tracer for Decisions {
    fn on_cap_check(&self, op: &CapCheck, decision: &CapDecision) {
        // Skip the guest's closing exit call.
        if matches!(op, CapCheck::Syscall { nr: 93, .. }) {
            return;
        }
        let d = match decision {
            CapDecision::Allow => "allow",
            CapDecision::Deny(_) => "deny",
            CapDecision::Halt(_) => "halt",
        };
        self.0.lock().unwrap().push(d.to_string());
    }
}

struct Run {
    result: i32,
    decisions: Vec<String>,
}

fn run(tree: &HostTree, ops: FileOps, writable: bool, program: Vec<u8>) -> Run {
    let module = Module::from_elf(program, &ModuleConfig::new()).unwrap();
    let tracer = Arc::new(Decisions::default());
    let config = RuntimeConfig {
        caps: Caps::empty().grant(Cap::File {
            paths: vec![PathPattern::Prefix("/data/x/".into())],
            ops,
        }),
        tracer: Some(tracer.clone()),
        ..RuntimeConfig::default()
    };
    let mount = HostDirFs::new(&tree.0).unwrap().writable(writable);
    let mut handler = LinuxLike::new().with_vfs(MountTable::new().mount("/data", mount));
    handler.passthrough_io = false;
    let mut runtime = Runtime::instantiate_with(&module, config, handler).unwrap();
    let RunOutcome::Exited(result) = runtime.run() else {
        panic!("guest did not exit");
    };
    let decisions = tracer.0.lock().unwrap().clone();
    Run { result, decisions }
}

fn open(tree: &HostTree, ops: FileOps, path: &[u8], flags: i32) -> Run {
    run(
        tree,
        ops,
        true,
        guest(NR_OPENAT, AT_FDCWD, path, Arg2::Imm(flags), 0),
    )
}

#[test]
fn open_inside_scope_is_allowed() {
    let tree = HostTree::new("inside");
    let r = open(&tree, FileOps::READ, b"/data/x/ok.txt", O_RDONLY);
    assert!(r.result >= 3, "expected an fd, got {}", r.result);
    assert_eq!(r.decisions, ["allow"]);
}

#[test]
fn open_outside_scope_is_denied() {
    let tree = HostTree::new("outside");
    let r = open(&tree, FileOps::READ, b"/data/secret.txt", O_RDONLY);
    assert_eq!(r.result, EPERM);
    assert_eq!(r.decisions, ["deny"]);
}

#[test]
fn parent_segments_cannot_leave_scope() {
    let tree = HostTree::new("dotdot");
    let r = open(&tree, FileOps::READ, b"/data/x/../secret.txt", O_RDONLY);
    assert_eq!(
        r.result, EPERM,
        "`..` reached a file outside the granted prefix"
    );
    let r = open(&tree, FileOps::READ, b"/data/x/./../x/ok.txt", O_RDONLY);
    assert!(
        r.result >= 3,
        "a path that normalizes into scope is allowed, got {}",
        r.result
    );
}

#[test]
fn unreadable_paths_are_denied() {
    let tree = HostTree::new("utf8");
    let r = open(&tree, FileOps::READ, b"/data/x/\xff", O_RDONLY);
    assert_eq!(r.result, EPERM);
    assert_eq!(r.decisions, ["deny"]);
}

#[test]
fn open_for_writing_requires_the_write_operation() {
    let tree = HostTree::new("writeop");
    let r = open(&tree, FileOps::READ, b"/data/x/ok.txt", O_WRONLY);
    assert_eq!(r.result, EPERM);
    let r = open(&tree, FileOps::ALL, b"/data/x/ok.txt", O_WRONLY);
    assert!(
        r.result >= 3,
        "write grant should allow O_WRONLY, got {}",
        r.result
    );
}

#[test]
fn open_for_reading_requires_the_read_operation() {
    let tree = HostTree::new("readop");
    let r = open(&tree, FileOps::STAT, b"/data/x/ok.txt", O_RDONLY);
    assert_eq!(r.result, EPERM);
}

#[test]
fn unlink_requires_scope_and_write() {
    let tree = HostTree::new("unlink");
    let unlink = |path: &[u8]| guest(NR_UNLINKAT, AT_FDCWD, path, Arg2::Imm(0), 0);
    let r = run(&tree, FileOps::ALL, true, unlink(b"/data/secret.txt"));
    assert_eq!(r.result, EPERM);
    assert!(
        tree.0.join("secret.txt").exists(),
        "out-of-scope file was deleted"
    );
    let r = run(&tree, FileOps::READ, true, unlink(b"/data/x/ok.txt"));
    assert_eq!(r.result, EPERM);
    assert!(
        tree.0.join("x/ok.txt").exists(),
        "file deleted without the write operation"
    );
    let r = run(&tree, FileOps::ALL, true, unlink(b"/data/x/ok.txt"));
    assert_eq!(r.result, 0);
    assert!(!tree.0.join("x/ok.txt").exists());
}

#[test]
fn stat_requires_scope_and_stat() {
    let tree = HostTree::new("stat");
    let stat = |path: &[u8]| guest(NR_NEWFSTATAT, AT_FDCWD, path, Arg2::StackBuf, 0);
    let r = run(&tree, FileOps::ALL, false, stat(b"/data/secret.txt"));
    assert_eq!(r.result, EPERM);
    let r = run(
        &tree,
        FileOps {
            read: true,
            write: false,
            stat: false,
        },
        false,
        stat(b"/data/x/ok.txt"),
    );
    assert_eq!(r.result, EPERM);
    let r = run(&tree, FileOps::STAT, false, stat(b"/data/x/ok.txt"));
    assert_eq!(r.result, 0);
}

#[test]
fn stat_of_an_open_descriptor_is_not_path_checked() {
    // musl implements fstat(fd) as newfstatat(fd, "", AT_EMPTY_PATH).
    let tree = HostTree::new("fstat");
    let r = run(
        &tree,
        FileOps::READ,
        false,
        guest(NR_NEWFSTATAT, 1, b"", Arg2::StackBuf, AT_EMPTY_PATH),
    );
    assert_ne!(r.result, EPERM);
    assert!(r.decisions.iter().all(|d| d == "allow"));
}

#[test]
fn the_granted_directory_itself_can_be_opened() {
    let tree = HostTree::new("dir");
    let r = open(&tree, FileOps::READ, b"/data/x", O_RDONLY);
    assert!(
        r.result >= 3,
        "expected an fd for the granted directory, got {}",
        r.result
    );
}

#[test]
fn paths_relative_to_a_directory_descriptor_are_denied() {
    let tree = HostTree::new("dirfd");
    let r = run(
        &tree,
        FileOps::READ,
        true,
        guest(NR_OPENAT, 3, b"ok.txt", Arg2::Imm(O_RDONLY), 0),
    );
    assert_eq!(r.result, EPERM);
    assert_eq!(r.decisions, ["deny"]);
}

#[test]
fn scope_checks_and_mount_routing_normalize_paths_identically() {
    for path in [
        "",
        "/",
        "//",
        ".",
        "..",
        "/data/x/../secret",
        "/other/../data/./x//ok.txt",
        "../../etc/passwd",
        "/data/",
        "a/b/../../..",
        "/a/./b/./",
        "/../..",
        "x//y/.//z/..",
    ] {
        assert_eq!(
            risky_runtime::normalize_guest_path(path),
            risky_syscall::vfs_v2::normalize_guest_path(path),
            "{path:?}"
        );
    }
}
