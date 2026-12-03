//! File-syscall family driven end-to-end through `LinuxLike::dispatch`
//! against a real `ContigArena` guest memory + a `HostDirFs` mount.
//! Exercises the syscall-number wiring (openat/write/read/newfstatat/
//! getdents64/unlinkat), not just the VFS layer.

use risky_core::{Cpu64, GuestMemory, Perm};
use risky_memory::ContigArena;
use risky_syscall::vfs_v2::{HostDirFs, MountTable, O_CREAT};
use risky_syscall::{nr, LinuxLike, SyscallContext, SyscallHandler, SyscallOutcome};

const O_RDONLY: u64 = 0;
const O_WRONLY: u64 = 1;

fn scratch(tag: &str) -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let mut d = std::env::temp_dir();
    d.push(format!("risky-file-syscalls-{}-{}-{}", std::process::id(), tag, n));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Drive one syscall through the dispatcher; return a0.
fn call(h: &mut LinuxLike, mem: &mut ContigArena, cpu: &mut Cpu64, nr: u64, args: [u64; 6]) -> i64 {
    let out = h.dispatch(SyscallContext { cpu, mem, nr, args });
    assert!(matches!(out, SyscallOutcome::Continue));
    cpu.x(10) as i64
}

fn put_str(mem: &mut ContigArena, addr: u64, s: &str) {
    for (i, b) in s.bytes().enumerate() {
        mem.write_u8(addr + i as u64, b).unwrap();
    }
    mem.write_u8(addr + s.len() as u64, 0).unwrap();
}

#[test]
fn rv64_stat_does_not_overwrite_adjacent_guest_stack() {
    let root = scratch("stat-size");
    std::fs::write(root.join("f"), "payload").unwrap();
    let mut h = LinuxLike::new()
       .with_vfs(MountTable::new().mount("/data", HostDirFs::new(&root).unwrap()));
    let mut mem = ContigArena::new(0x1000, 0x8000);
    mem.map(0x1000, 0x8000, Perm::RW).unwrap();
    let mut cpu = Cpu64::new();

    let path = 0x1000;
    let statbuf = 0x2000;
    put_str(&mut mem, path, "/data/f");
    // The RV64 ABI ends struct stat at +128. This sentinel models a
    // compiler's adjacent callee-saved register slot.
    mem.write_u64(statbuf + 128, 0x0123_4567_89ab_cdef).unwrap();

    let rc = call(
        &mut h,
        &mut mem,
        &mut cpu,
        nr::NEWFSTATAT,
        [(-100i64) as u64, path, statbuf, 0, 0, 0],
    );
    assert_eq!(rc, 0);
    assert_eq!(mem.read_u32(statbuf + 16).unwrap() & 0o170000, 0o100000);
    assert_eq!(mem.read_u64(statbuf + 48).unwrap(), 7);
    assert_eq!(
        mem.read_u64(statbuf + 128).unwrap(),
        0x0123_4567_89ab_cdef
    );

    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn openat_write_read_roundtrip_through_dispatch() {
    let root = scratch("rw");
    let mut h = LinuxLike::new()
       .with_vfs(MountTable::new().mount("/data", HostDirFs::new(&root).unwrap().writable(true)));
    let mut mem = ContigArena::new(0x1000, 0x8000);
    mem.map(0x1000, 0x8000, Perm::RW).unwrap();
    let mut cpu = Cpu64::new();

    // openat(AT_FDCWD, "/data/f.txt", O_WRONLY|O_CREAT, 0644)
    let path = 0x1000u64;
    put_str(&mut mem, path, "/data/f.txt");
    let fd = call(&mut h, &mut mem, &mut cpu, nr::OPENAT,
        [(-100i64) as u64, path, O_WRONLY | O_CREAT as u64, 0o644, 0, 0]);
    assert!(fd >= 3, "openat should return a real fd, got {fd}");

    // write(fd, "payload", 7)
    let data = 0x2000u64;
    put_str(&mut mem, data, "payload");
    let n = call(&mut h, &mut mem, &mut cpu, nr::WRITE, [fd as u64, data, 7, 0, 0, 0]);
    assert_eq!(n, 7);
    call(&mut h, &mut mem, &mut cpu, nr::CLOSE, [fd as u64, 0, 0, 0, 0, 0]);

    // The bytes really hit the host file.
    assert_eq!(std::fs::read_to_string(root.join("f.txt")).unwrap(), "payload");

    // openat read-only, read it back.
    let rfd = call(&mut h, &mut mem, &mut cpu, nr::OPENAT, [(-100i64) as u64, path, O_RDONLY, 0, 0, 0]);
    let rbuf = 0x3000u64;
    let rn = call(&mut h, &mut mem, &mut cpu, nr::READ, [rfd as u64, rbuf, 64, 0, 0, 0]);
    assert_eq!(rn, 7);
    let got: Vec<u8> = (0..7).map(|i| mem.read_u8(rbuf + i).unwrap()).collect();
    assert_eq!(&got, b"payload");

    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn getdents64_and_unlinkat_through_dispatch() {
    let root = scratch("dents");
    std::fs::write(root.join("a"), "1").unwrap();
    std::fs::write(root.join("b"), "2").unwrap();
    let mut h = LinuxLike::new()
       .with_vfs(MountTable::new().mount("/d", HostDirFs::new(&root).unwrap().writable(true)));
    let mut mem = ContigArena::new(0x1000, 0x8000);
    mem.map(0x1000, 0x8000, Perm::RW).unwrap();
    let mut cpu = Cpu64::new();

    let path = 0x1000u64;
    put_str(&mut mem, path, "/d");
    let fd = call(&mut h, &mut mem, &mut cpu, nr::OPENAT, [(-100i64) as u64, path, O_RDONLY, 0, 0, 0]);
    let dbuf = 0x2000u64;
    let n = call(&mut h, &mut mem, &mut cpu, nr::GETDENTS64, [fd as u64, dbuf, 512, 0, 0, 0]);
    assert!(n > 0, "getdents64 should return bytes, got {n}");
    // parse names out of the dirent buffer
    let raw: Vec<u8> = (0..n as u64).map(|i| mem.read_u8(dbuf + i).unwrap()).collect();
    let mut names = Vec::new();
    let mut off = 0usize;
    while off < raw.len() {
        let reclen = u16::from_le_bytes([raw[off + 16], raw[off + 17]]) as usize;
        if reclen == 0 { break; }
        let name_bytes = &raw[off + 19..off + reclen];
        let end = name_bytes.iter().position(|&b| b == 0).unwrap_or(name_bytes.len());
        names.push(String::from_utf8_lossy(&name_bytes[..end]).into_owned());
        off += reclen;
    }
    names.sort();
    assert_eq!(names, vec![".", "..", "a", "b"]);

    // unlinkat(AT_FDCWD, "/d/a")
    put_str(&mut mem, path, "/d/a");
    let r = call(&mut h, &mut mem, &mut cpu, nr::UNLINKAT, [(-100i64) as u64, path, 0, 0, 0, 0]);
    assert_eq!(r, 0);
    assert!(!root.join("a").exists());

    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn write_to_readonly_mount_is_eperm_through_dispatch() {
    let root = scratch("ro");
    std::fs::write(root.join("f"), "x").unwrap();
    let mut h = LinuxLike::new()
       .with_vfs(MountTable::new().mount("/ro", HostDirFs::new(&root).unwrap())); // not writable
    let mut mem = ContigArena::new(0x1000, 0x8000);
    mem.map(0x1000, 0x8000, Perm::RW).unwrap();
    let mut cpu = Cpu64::new();

    let path = 0x1000u64;
    put_str(&mut mem, path, "/ro/f");
    // O_WRONLY on a read-only mount → -EPERM (1).
    let fd = call(&mut h, &mut mem, &mut cpu, nr::OPENAT, [(-100i64) as u64, path, O_WRONLY, 0, 0, 0]);
    assert_eq!(fd, -1, "write-open on RO mount must fail with -EPERM");

    std::fs::remove_dir_all(&root).ok();
}
