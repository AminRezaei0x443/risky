//! End-to-end: drive `LinuxLike` (the syscall handler) with an `InMemory`
//! VFS and verify openat/read/close/lseek work as expected when invoked
//! via the syscall dispatch surface.

use risky_core::{Cpu64, GuestMemory, MemFault, Perm};
use risky_syscall::vfs::{self, InMemory, AT_FDCWD, O_RDONLY, SEEK_SET};
use risky_syscall::{LinuxLike, SyscallContext, SyscallHandler, SyscallOutcome};

/// Tiny in-test memory backing the syscall ctx. Mirrors a small subset
/// of the ContigArena API needed here.
struct Mem {
    base: u64,
    bytes: Vec<u8>,
}
impl Mem {
    fn new(base: u64, size: usize) -> Self {
        Self { base, bytes: vec![0; size] }
    }
    fn off(&self, addr: u64, len: u64) -> Result<usize, MemFault> {
        if addr < self.base || addr + len > self.base + self.bytes.len() as u64 {
            return Err(MemFault::OutOfBounds { addr, len });
        }
        Ok((addr - self.base) as usize)
    }
}
impl GuestMemory for Mem {
    fn read_u8(&self, a: u64) -> Result<u8, MemFault> { Ok(self.bytes[self.off(a, 1)?]) }
    fn read_u16(&self, a: u64) -> Result<u16, MemFault> {
        let o = self.off(a, 2)?;
        Ok(u16::from_le_bytes(self.bytes[o..o + 2].try_into().unwrap()))
    }
    fn read_u32(&self, a: u64) -> Result<u32, MemFault> {
        let o = self.off(a, 4)?;
        Ok(u32::from_le_bytes(self.bytes[o..o + 4].try_into().unwrap()))
    }
    fn read_u64(&self, a: u64) -> Result<u64, MemFault> {
        let o = self.off(a, 8)?;
        Ok(u64::from_le_bytes(self.bytes[o..o + 8].try_into().unwrap()))
    }
    fn write_u8(&mut self, a: u64, v: u8) -> Result<(), MemFault> {
        let o = self.off(a, 1)?; self.bytes[o] = v; Ok(())
    }
    fn write_u16(&mut self, a: u64, v: u16) -> Result<(), MemFault> {
        let o = self.off(a, 2)?; self.bytes[o..o + 2].copy_from_slice(&v.to_le_bytes()); Ok(())
    }
    fn write_u32(&mut self, a: u64, v: u32) -> Result<(), MemFault> {
        let o = self.off(a, 4)?; self.bytes[o..o + 4].copy_from_slice(&v.to_le_bytes()); Ok(())
    }
    fn write_u64(&mut self, a: u64, v: u64) -> Result<(), MemFault> {
        let o = self.off(a, 8)?; self.bytes[o..o + 8].copy_from_slice(&v.to_le_bytes()); Ok(())
    }
    fn fetch_u16(&self, a: u64) -> Result<u16, MemFault> { self.read_u16(a) }
    fn fetch_u32(&self, a: u64) -> Result<u32, MemFault> { self.read_u32(a) }
}
// Allow Perm to be unused in this minimal test impl.
#[allow(dead_code)]
const _: Perm = Perm::R;

const PATH_ADDR: u64 = 0x1000;
const BUF_ADDR: u64 = 0x2000;

fn write_path(mem: &mut Mem, path: &str) {
    for (i, b) in path.bytes().enumerate() {
        mem.write_u8(PATH_ADDR + i as u64, b).unwrap();
    }
    mem.write_u8(PATH_ADDR + path.len() as u64, 0).unwrap();
}

fn dispatch(handler: &mut LinuxLike, cpu: &mut Cpu64, mem: &mut Mem, nr: u64, args: [u64; 6]) -> i64 {
    let outcome = handler.dispatch(SyscallContext { cpu, mem, nr, args });
    assert!(matches!(outcome, SyscallOutcome::Continue), "expected Continue");
    cpu.x(10) as i64
}

#[test]
fn openat_read_close_via_linuxlike() {
    let mut fs = InMemory::new();
    fs.insert("/data/quote", "to be or not to be".as_bytes().to_vec());
    let mut h = LinuxLike::new().with_vfs(fs);
    let mut cpu = Cpu64::new();
    let mut mem = Mem::new(0, 0x4000);
    write_path(&mut mem, "/data/quote");

    // openat(AT_FDCWD, "/data/quote", O_RDONLY, 0)
    let fd = dispatch(
        &mut h, &mut cpu, &mut mem,
        risky_syscall::nr::OPENAT,
        [AT_FDCWD as i64 as u64, PATH_ADDR, O_RDONLY as u64, 0, 0, 0],
    );
    assert!(fd >= 3, "got fd {fd}");

    // read(fd, buf, 10)
    let n = dispatch(&mut h, &mut cpu, &mut mem, risky_syscall::nr::READ,
        [fd as u64, BUF_ADDR, 10, 0, 0, 0]);
    assert_eq!(n, 10);
    let mut got = [0u8; 10];
    for (i, b) in got.iter_mut().enumerate() {
        *b = mem.read_u8(BUF_ADDR + i as u64).unwrap();
    }
    assert_eq!(&got, b"to be or n");

    // lseek(fd, 13, SEEK_SET)
    let off = dispatch(&mut h, &mut cpu, &mut mem, risky_syscall::nr::LSEEK,
        [fd as u64, 13, SEEK_SET as u64, 0, 0, 0]);
    assert_eq!(off, 13);

    // read remaining
    let n2 = dispatch(&mut h, &mut cpu, &mut mem, risky_syscall::nr::READ,
        [fd as u64, BUF_ADDR, 32, 0, 0, 0]);
    assert_eq!(n2, 5);
    for (i, ch) in b"to be".iter().enumerate() {
        assert_eq!(mem.read_u8(BUF_ADDR + i as u64).unwrap(), *ch);
    }

    // close(fd)
    let r = dispatch(&mut h, &mut cpu, &mut mem, risky_syscall::nr::CLOSE,
        [fd as u64, 0, 0, 0, 0, 0]);
    assert_eq!(r, 0);

    // Second close returns -EBADF.
    let r2 = dispatch(&mut h, &mut cpu, &mut mem, risky_syscall::nr::CLOSE,
        [fd as u64, 0, 0, 0, 0, 0]);
    assert_eq!(r2, -(risky_syscall::EBADF));
}

#[test]
fn openat_missing_file_returns_enoent() {
    let h = &mut LinuxLike::new().with_vfs(InMemory::new());
    let mut cpu = Cpu64::new();
    let mut mem = Mem::new(0, 0x4000);
    write_path(&mut mem, "/nope");
    let r = dispatch(h, &mut cpu, &mut mem, risky_syscall::nr::OPENAT,
        [AT_FDCWD as i64 as u64, PATH_ADDR, O_RDONLY as u64, 0, 0, 0]);
    assert_eq!(r, -(risky_syscall::ENOENT));
}

#[test]
fn empty_vfs_is_default() {
    // Without with_vfs(), openat must return -ENOENT.
    let h = &mut LinuxLike::new();
    let mut cpu = Cpu64::new();
    let mut mem = Mem::new(0, 0x4000);
    write_path(&mut mem, "/anything");
    let r = dispatch(h, &mut cpu, &mut mem, risky_syscall::nr::OPENAT,
        [AT_FDCWD as i64 as u64, PATH_ADDR, O_RDONLY as u64, 0, 0, 0]);
    assert_eq!(r, -(risky_syscall::ENOENT));
    let _ = vfs::Empty; // make sure the type is reachable for embedders
}
