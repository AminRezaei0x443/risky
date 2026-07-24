//! risky-syscall: `SyscallHandler` contract + Linux-like userspace ABI.
//!
//! M1 covers what static musl needs to start, print, and exit cleanly:
//! `write`/`writev`, `brk`, `mmap`/`munmap`/`mprotect` (arena-carved),
//! TTY-aware `fstat`/`ioctl`, deterministic `clock_gettime`/`getrandom`,
//! `uname`, the `getuid` family, and a batch of accept-and-ignore stubs
//! that libc startup pokes (`set_tid_address`, `rt_sigaction`,
//! `set_robust_list`, `prlimit64`, etc.). Unknown syscalls return
//! `-ENOSYS` by default.
//!
//! The handler is `&mut self` so state (brk, fd table) lives with it.

use risky_core::{Cpu64, GuestMemory};
use std::io::{self, Write};

pub mod nr;
pub mod vfs;
pub mod vfs_v2;

use vfs::{VirtualFs, vfs_errno};

/// Host-side allocation failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AllocError {
    /// Guest mmap region is full (or otherwise refused the allocation).
    OutOfMemory,
    /// Handler doesn't implement host-driven allocation. The
    /// [`SyscallHandler`] default returns this; concrete handlers like
    /// [`LinuxLike`] override to do real mmap-backed allocation.
    Unsupported,
    /// Allocation denied by the runtime's capability mediator. The
    /// embedder hasn't granted the required `Cap::Mem`.
    Denied,
}

impl std::fmt::Display for AllocError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AllocError::OutOfMemory => write!(f, "guest mmap region is full"),
            AllocError::Unsupported => write!(f, "handler does not support host_alloc"),
            AllocError::Denied => write!(f, "denied by capability mediator"),
        }
    }
}

impl std::error::Error for AllocError {}

/// Outcome of a syscall invocation.
#[derive(Clone, Debug)]
pub enum SyscallOutcome {
    /// Syscall completed; return value already placed in `a0`; resume.
    Continue,
    /// Guest asked to exit.
    Exit(i32),
}

pub struct SyscallContext<'a> {
    pub cpu: &'a mut Cpu64,
    pub mem: &'a mut dyn GuestMemory,
    pub nr: u64,
    pub args: [u64; 6],
}

pub trait SyscallHandler {
    fn dispatch(&mut self, ctx: SyscallContext<'_>) -> SyscallOutcome;

    /// Host-driven anonymous allocation in guest memory. Used by
    /// `Runtime::typed_call` to stage buffer arguments (`&[u8]`,
    /// `&str`) without requiring the guest to export an allocator.
    ///
    /// Default returns [`AllocError::Unsupported`] — custom handlers
    /// without an mmap-equivalent inherit this and reject buffer args
    /// at typed_call time. [`LinuxLike`] overrides to carve from the
    /// guest's mmap region.
    fn host_alloc(&mut self, _len: u64) -> Result<u64, AllocError> {
        Err(AllocError::Unsupported)
    }

    /// Release an allocation previously returned by
    /// [`host_alloc`](Self::host_alloc). Default is a no-op.
    fn host_free(&mut self, _addr: u64, _len: u64) {}

    /// Configure the guest heap/mmap layout computed by the loader.
    /// Called once at instantiate so a handler that services `brk`/`mmap`
    /// (like [`LinuxLike`]) knows the region bounds. Default is a no-op
    /// for handlers that don't manage guest memory.
    ///
    /// **M25.1 fix:** previously only `Runtime::instantiate` (the
    /// LinuxLike-default path) configured this; `instantiate_with` (a
    /// custom handler, e.g. `LinuxLike::with_vfs`) left `mmap_top = 0`,
    /// so guest `mmap` returned `-4096`. Routing through the trait fixes
    /// every construction path.
    fn configure_layout(&mut self, _brk_base: u64, _brk_max: u64, _mmap_floor: u64, _mmap_top: u64) {}
}

/// Linux-like userspace handler. Holds the brk pointer and a small fd table.
pub struct LinuxLike {
    /// Configured initial program break (top of `.bss`, page-aligned).
    pub brk_base: u64,
    /// Current program break. `brk(0)` returns this.
    pub brk_current: u64,
    /// Upper bound for `brk` growth. Past this `brk` is no-op.
    pub brk_max: u64,
    /// Where `mmap(NULL, ...)` carves out anonymous regions. Bumps down on
    /// each allocation. Initialized to a configured ceiling.
    pub mmap_top: u64,
    /// Lower bound for the mmap region. mmap fails past this.
    pub mmap_floor: u64,

    /// Bytes written to stdout/stderr — collected so embedders can see them
    /// without going through host I/O. Empty means writes pass through.
    pub captured_stdout: Vec<u8>,
    pub captured_stderr: Vec<u8>,
    pub passthrough_io: bool,

    /// Counts of unknown syscalls (number -> count) for observability.
    pub unknown_counts: std::collections::BTreeMap<u64, u64>,

    /// Virtual filesystem routing for `openat`/`close`/`read`/`lseek`/
    /// `fstat`. Default is [`vfs::Empty`] — no files visible to the guest.
    pub vfs: Box<dyn VirtualFs + Send>,
}

impl std::fmt::Debug for LinuxLike {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // `vfs` is `dyn VirtualFs + Send` (no Debug bound). Format only
        // the introspectable fields; this is for diagnostics, not for
        // round-tripping state.
        f.debug_struct("LinuxLike")
            .field("brk_base", &self.brk_base)
            .field("brk_current", &self.brk_current)
            .field("brk_max", &self.brk_max)
            .field("mmap_top", &self.mmap_top)
            .field("mmap_floor", &self.mmap_floor)
            .field("captured_stdout_len", &self.captured_stdout.len())
            .field("captured_stderr_len", &self.captured_stderr.len())
            .field("passthrough_io", &self.passthrough_io)
            .field("unknown_counts", &self.unknown_counts)
            .field("vfs", &"<dyn VirtualFs>")
            .finish()
    }
}

impl Default for LinuxLike {
    fn default() -> Self {
        Self::new()
    }
}

impl LinuxLike {
    pub fn new() -> Self {
        Self {
            brk_base: 0,
            brk_current: 0,
            brk_max: 0,
            mmap_top: 0,
            mmap_floor: 0,
            captured_stdout: Vec::new(),
            captured_stderr: Vec::new(),
            passthrough_io: true,
            unknown_counts: std::collections::BTreeMap::new(),
            vfs: Box::new(vfs::Empty),
        }
    }

    /// Install a custom `VirtualFs`. Default is [`vfs::Empty`].
    #[must_use]
    pub fn with_vfs(mut self, vfs: impl VirtualFs + Send + 'static) -> Self {
        self.vfs = Box::new(vfs);
        self
    }

    /// Capture the handler's snapshotable state. `vfs` is **not** included
    /// (it's `dyn` and may hold non-cloneable resources); embedders that
    /// need stateful VFS snapshots wrap their VFS in their own snapshot
    /// scheme outside this struct.
    pub fn snapshot(&self) -> LinuxLikeSnapshot {
        LinuxLikeSnapshot {
            brk_base: self.brk_base,
            brk_current: self.brk_current,
            brk_max: self.brk_max,
            mmap_top: self.mmap_top,
            mmap_floor: self.mmap_floor,
            captured_stdout: self.captured_stdout.clone(),
            captured_stderr: self.captured_stderr.clone(),
            passthrough_io: self.passthrough_io,
            unknown_counts: self.unknown_counts.clone(),
        }
    }

    /// Restore handler state from a snapshot. Leaves the `vfs` field
    /// untouched — see [`Self::snapshot`].
    pub fn restore_from(&mut self, s: &LinuxLikeSnapshot) {
        self.brk_base = s.brk_base;
        self.brk_current = s.brk_current;
        self.brk_max = s.brk_max;
        self.mmap_top = s.mmap_top;
        self.mmap_floor = s.mmap_floor;
        self.captured_stdout.clone_from(&s.captured_stdout);
        self.captured_stderr.clone_from(&s.captured_stderr);
        self.passthrough_io = s.passthrough_io;
        self.unknown_counts.clone_from(&s.unknown_counts);
    }
}

/// Captured `LinuxLike` state (excluding the `vfs` field).
#[derive(Clone, Debug)]
pub struct LinuxLikeSnapshot {
    pub brk_base: u64,
    pub brk_current: u64,
    pub brk_max: u64,
    pub mmap_top: u64,
    pub mmap_floor: u64,
    pub captured_stdout: Vec<u8>,
    pub captured_stderr: Vec<u8>,
    pub passthrough_io: bool,
    pub unknown_counts: std::collections::BTreeMap<u64, u64>,
}

impl LinuxLike {
    /// Configure the initial program break and mmap region. Called by the
    /// runtime once the loader has placed `.bss`.
    pub fn configure(&mut self, brk_base: u64, brk_max: u64, mmap_floor: u64, mmap_top: u64) {
        self.brk_base = brk_base;
        self.brk_current = brk_base;
        self.brk_max = brk_max;
        self.mmap_floor = mmap_floor;
        self.mmap_top = mmap_top;
    }

}

/// Deny everything. Useful for sandbox-only profiles.
#[derive(Default, Debug)]
pub struct Deny;

impl SyscallHandler for Deny {
    fn dispatch(&mut self, ctx: SyscallContext<'_>) -> SyscallOutcome {
        ctx.cpu.set_x(10, (-EPERM) as u64);
        SyscallOutcome::Continue
    }
}

/// Extract syscall number from `a7` and args from `a0..a5`.
pub fn extract_args(cpu: &Cpu64) -> (u64, [u64; 6]) {
    let nr = cpu.x(17);
    let args = [cpu.x(10), cpu.x(11), cpu.x(12), cpu.x(13), cpu.x(14), cpu.x(15)];
    (nr, args)
}

// ---- errno values (Linux RISC-V uses generic Linux errno numbers)
pub const EPERM: i64 = 1;
pub const ENOENT: i64 = 2;
pub const EBADF: i64 = 9;
pub const EAGAIN: i64 = 11;
pub const ENOMEM: i64 = 12;
pub const EFAULT: i64 = 14;
pub const EINVAL: i64 = 22;
pub const ENOTTY: i64 = 25;
pub const ENOSYS: i64 = 38;

// ---- dispatcher

impl SyscallHandler for LinuxLike {
    #[allow(clippy::too_many_lines)]
    fn dispatch(&mut self, ctx: SyscallContext<'_>) -> SyscallOutcome {
        let SyscallContext { cpu, mem, nr, args } = ctx;
        let ret: i64 = match nr {
            nr::EXIT | nr::EXIT_GROUP => return SyscallOutcome::Exit(args[0] as i32),

            nr::WRITE => self.sys_write(mem, args[0], args[1], args[2]),
            nr::WRITEV => self.sys_writev(mem, args[0], args[1], args[2]),
            nr::GETDENTS64 => self.sys_getdents64(mem, args[0] as i32, args[1], args[2]),
            nr::UNLINKAT => self.sys_unlinkat(mem, args[0] as i32, args[1]),
            nr::GETCWD => self.sys_getcwd(mem, args[0], args[1]),
            nr::FCNTL => self.sys_fcntl(args[0] as i32, args[1], args[2]),

            nr::BRK => self.sys_brk(args[0]),

            nr::MMAP => self.sys_mmap(args[0], args[1], args[2] as i64, args[3] as i64,
                                     args[4] as i64, args[5] as i64),
            nr::MUNMAP => self.sys_munmap(args[0], args[1]),
            nr::MPROTECT => 0, // accept; arena doesn't enforce per-page perms in M1
            nr::MADVISE => 0,

            nr::CLOCK_GETTIME => self.sys_clock_gettime(mem, args[0], args[1]),
            nr::GETTIMEOFDAY => self.sys_gettimeofday(mem, args[0]),
            nr::GETRANDOM => self.sys_getrandom(mem, args[0], args[1], args[2]),

            nr::UNAME => self.sys_uname(mem, args[0]),
            nr::IOCTL => self.sys_ioctl(args[0], args[1]),
            nr::FSTAT => self.sys_fstat(mem, args[0], args[1]),
            nr::NEWFSTATAT => self.sys_newfstatat(mem, args[0] as i32, args[1], args[2]),
            nr::READLINKAT => -EINVAL,
            nr::OPENAT => self.sys_openat(mem, args[0] as i32, args[1], args[2] as i32, args[3] as u32),
            nr::CLOSE => self.sys_close(args[0] as i32),
            nr::LSEEK => self.sys_lseek(args[0] as i32, args[1] as i64, args[2] as i32),
            nr::READ => self.sys_read(mem, args[0] as i32, args[1], args[2]),
            nr::READV => -EAGAIN,

            // Process-identity
            nr::GETPID | nr::GETTID => 1,
            nr::GETUID | nr::GETEUID => 1000,
            nr::GETGID | nr::GETEGID => 1000,

            // libc startup compatibility stubs (accept and ignore)
            nr::SET_TID_ADDRESS => 1,
            nr::SET_ROBUST_LIST => 0,
            nr::RSEQ => -ENOSYS,
            nr::PRLIMIT64 => self.sys_prlimit64(mem, args[0], args[1], args[2], args[3]),
            nr::RT_SIGACTION => 0,
            nr::RT_SIGPROCMASK => 0,
            nr::SIGALTSTACK => 0,
            nr::FUTEX => -EAGAIN,

            other => {
                *self.unknown_counts.entry(other).or_insert(0) += 1;
                -ENOSYS
            }
        };
        cpu.set_x(10, ret as u64);
        SyscallOutcome::Continue
    }

    /// Carve `len` bytes (page-rounded up) of anonymous RW memory from
    /// the guest's mmap region. Same path as a guest
    /// `mmap(NULL, len, RW, ANON, ...)` call — from the guest's
    /// perspective the buffer was just mmap'd by "someone" and handed
    /// to it.
    fn host_alloc(&mut self, len: u64) -> Result<u64, AllocError> {
        // PROT_READ | PROT_WRITE = 3; MAP_PRIVATE | MAP_ANONYMOUS = 0x22.
        let r = self.sys_mmap(0, len, 3, 0x22, -1, 0);
        if r < 0 {
            Err(AllocError::OutOfMemory)
        } else {
            Ok(r as u64)
        }
    }

    /// Counterpart to [`host_alloc`](Self::host_alloc). LIFO frees are
    /// reclaimed; out-of-order frees leak address space until the
    /// region is reset.
    fn host_free(&mut self, addr: u64, len: u64) {
        self.sys_munmap(addr, len);
    }

    fn configure_layout(&mut self, brk_base: u64, brk_max: u64, mmap_floor: u64, mmap_top: u64) {
        self.configure(brk_base, brk_max, mmap_floor, mmap_top);
    }
}

const ESPIPE: i64 = 29;
// Linux asm-generic RV64 `struct stat` is 128 bytes. Writing the host
// x86_64 size (144) corrupts adjacent guest stack slots.
const RV64_STAT_SIZE: u64 = 128;

impl LinuxLike {
    fn sys_write(&mut self, mem: &mut dyn GuestMemory, fd: u64, buf: u64, len: u64) -> i64 {
        match fd {
            0 => -EBADF,
            1 | 2 => {
                let bytes = match read_bytes(mem, buf, len as usize) {
                    Ok(b) => b,
                    Err(_) => return -EFAULT,
                };
                self.write_to_fd(fd, &bytes);
                len as i64
            }
            // M18: route real fds through the VFS (write to a HostDirFs
            // file, etc). The fd's rights were frozen at open.
            _ => {
                let bytes = match read_bytes(mem, buf, len.min(1 << 20) as usize) {
                    Ok(b) => b,
                    Err(_) => return -EFAULT,
                };
                match self.vfs.write(fd as i32, &bytes) {
                    Ok(n) => n as i64,
                    Err(e) => vfs_errno(e),
                }
            }
        }
    }

    /// M18: path-based stat via the VFS mount (`newfstatat` with a real
    /// path argument; `AT_EMPTY_PATH` fd-stat falls back to `fstat`).
    fn sys_newfstatat(&mut self, mem: &mut dyn GuestMemory, dirfd: i32, path_ptr: u64, statbuf: u64) -> i64 {
        let path = match read_cstr(mem, path_ptr) {
            Ok(p) => p,
            Err(e) => return e,
        };
        for i in 0..RV64_STAT_SIZE {
            if mem.write_u8(statbuf + i, 0).is_err() {
                return -EFAULT;
            }
        }
        let st = match self.vfs.statat(dirfd, &path) {
            Ok(s) => s,
            Err(e) => return vfs_errno(e),
        };
        if mem.write_u32(statbuf + 16, st.mode).is_err()
            || mem.write_u64(statbuf + 48, st.size).is_err()
            || mem.write_u64(statbuf, st.ino).is_err()
        {
            return -EFAULT;
        }
        0
    }

    /// M18: `getdents64` — serialize the VFS directory listing into the
    /// Linux `struct linux_dirent64` layout the guest expects.
    fn sys_getdents64(&mut self, mem: &mut dyn GuestMemory, fd: i32, buf_ptr: u64, count: u64) -> i64 {
        let entries = match self.vfs.readdir(fd) {
            Ok(e) => e,
            Err(e) => return vfs_errno(e),
        };
        let mut out = Vec::<u8>::new();
        for e in entries {
            let name = e.name.as_bytes();
            // header: d_ino(8) d_off(8) d_reclen(2) d_type(1) + name + NUL,
            // padded to 8 bytes.
            let raw = 19 + name.len() + 1;
            let reclen = (raw + 7) & !7;
            if out.len() + reclen > count as usize {
                break; // guest buffer full; it'll call again
            }
            let start = out.len();
            out.extend_from_slice(&1u64.to_le_bytes()); // d_ino
            out.extend_from_slice(&(out.len() as i64 + reclen as i64).to_le_bytes()); // d_off (approx)
            out.extend_from_slice(&(reclen as u16).to_le_bytes()); // d_reclen
            out.push(e.d_type); // d_type
            out.extend_from_slice(name);
            out.push(0);
            out.resize(start + reclen, 0); // pad
        }
        for (i, b) in out.iter().enumerate() {
            if mem.write_u8(buf_ptr + i as u64, *b).is_err() {
                return -EFAULT;
            }
        }
        out.len() as i64
    }

    /// Minimal `fcntl` for the fd-flag commands guests poke at startup
    /// (close-on-exec, status flags). No file-descriptor duplication or
    /// locking; unhandled commands accept-and-return 0.
    fn sys_fcntl(&mut self, _fd: i32, cmd: u64, _arg: u64) -> i64 {
        const F_GETFD: u64 = 1;
        const F_SETFD: u64 = 2;
        const F_GETFL: u64 = 3;
        const F_SETFL: u64 = 4;
        match cmd {
            F_GETFD | F_GETFL => 0, // no flags set
            F_SETFD | F_SETFL => 0, // accept
            _ => 0,                 // accept-and-ignore
        }
    }

    /// `getcwd(buf, size)` — the guest cwd is always the VFS root `/`
    /// (there is no host cwd). Writes `"/\0"`, returns the buffer length
    /// used (Linux returns the length including the NUL).
    fn sys_getcwd(&mut self, mem: &mut dyn GuestMemory, buf: u64, size: u64) -> i64 {
        let cwd = b"/\0";
        if size < cwd.len() as u64 {
            return -34; // -ERANGE
        }
        for (i, b) in cwd.iter().enumerate() {
            if mem.write_u8(buf + i as u64, *b).is_err() {
                return -EFAULT;
            }
        }
        cwd.len() as i64
    }

    /// M18: `unlinkat` via the VFS mount.
    fn sys_unlinkat(&mut self, mem: &mut dyn GuestMemory, dirfd: i32, path_ptr: u64) -> i64 {
        let path = match read_cstr(mem, path_ptr) {
            Ok(p) => p,
            Err(e) => return e,
        };
        match self.vfs.unlinkat(dirfd, &path) {
            Ok(()) => 0,
            Err(e) => vfs_errno(e),
        }
    }

    fn sys_writev(&mut self, mem: &mut dyn GuestMemory, fd: u64, iov: u64, iovcnt: u64) -> i64 {
        if fd != 1 && fd != 2 {
            return -EBADF;
        }
        let mut total: i64 = 0;
        for i in 0..iovcnt {
            let base_addr = iov + i * 16;
            let Ok(base) = mem.read_u64(base_addr) else { return -EFAULT };
            let Ok(len) = mem.read_u64(base_addr + 8) else { return -EFAULT };
            if len == 0 {
                continue;
            }
            let bytes = match read_bytes(mem, base, len as usize) {
                Ok(b) => b,
                Err(_) => return -EFAULT,
            };
            self.write_to_fd(fd, &bytes);
            total = total.saturating_add(len as i64);
        }
        total
    }

    fn write_to_fd(&mut self, fd: u64, bytes: &[u8]) {
        // Always capture; optionally also forward to host.
        let buf = if fd == 1 { &mut self.captured_stdout } else { &mut self.captured_stderr };
        buf.extend_from_slice(bytes);
        if self.passthrough_io {
            if fd == 1 {
                let _ = io::stdout().write_all(bytes);
                let _ = io::stdout().flush();
            } else {
                let _ = io::stderr().write_all(bytes);
                let _ = io::stderr().flush();
            }
        }
    }

    fn sys_brk(&mut self, new_brk: u64) -> i64 {
        // Linux brk: brk(0) -> current; brk(addr) -> try to set, return new
        // value (which may equal old on failure).
        if new_brk == 0 {
            return self.brk_current as i64;
        }
        if new_brk >= self.brk_base && new_brk <= self.brk_max {
            self.brk_current = new_brk;
        }
        self.brk_current as i64
    }

    fn sys_mmap(
        &mut self,
        addr: u64,
        length: u64,
        _prot: i64,
        flags: i64,
        fd: i64,
        _offset: i64,
    ) -> i64 {
        const MAP_FIXED: i64 = 0x10;
        const MAP_ANONYMOUS: i64 = 0x20;
        if fd != -1 && (flags & MAP_ANONYMOUS) == 0 {
            // M1 doesn't back mmap with files.
            return -ENOSYS;
        }
        if (flags & MAP_FIXED) != 0 && addr != 0 {
            // We don't honor MAP_FIXED in M1 (would require carving at a
            // specific address; the arena doesn't track that).
            return -EINVAL;
        }
        let page = 0x1000u64;
        let aligned_len = length.div_ceil(page) * page;
        if aligned_len == 0 {
            return -EINVAL;
        }
        if self.mmap_top.saturating_sub(aligned_len) < self.mmap_floor {
            return -ENOMEM;
        }
        self.mmap_top -= aligned_len;
        self.mmap_top as i64
    }

    fn sys_munmap(&mut self, addr: u64, len: u64) -> i64 {
        // LIFO reclaim: if the freed region is the most recent allocation
        // (`addr == mmap_top`), bump mmap_top back up. Out-of-order frees
        // leak address space — the typed_call wrapper releases args in
        // reverse order to make this work for nested staging.
        let page = 0x1000u64;
        let aligned_len = len.div_ceil(page) * page;
        if aligned_len > 0 && addr == self.mmap_top {
            self.mmap_top = self.mmap_top.saturating_add(aligned_len);
        }
        0
    }

    fn sys_clock_gettime(&mut self, mem: &mut dyn GuestMemory, _clock_id: u64, tp: u64) -> i64 {
        // Deterministic: always return zero. Embedders override via custom handler.
        let _ = (mem.write_u64(tp, 0), mem.write_u64(tp + 8, 0));
        0
    }

    fn sys_gettimeofday(&mut self, mem: &mut dyn GuestMemory, tv: u64) -> i64 {
        if tv != 0 {
            let _ = (mem.write_u64(tv, 0), mem.write_u64(tv + 8, 0));
        }
        0
    }

    fn sys_getrandom(&mut self, mem: &mut dyn GuestMemory, buf: u64, len: u64, _flags: u64) -> i64 {
        // Deterministic: zero-fill. Real RNG comes with the Random component.
        for i in 0..len {
            if mem.write_u8(buf + i, 0).is_err() {
                return -EFAULT;
            }
        }
        len as i64
    }

    fn sys_uname(&mut self, mem: &mut dyn GuestMemory, buf: u64) -> i64 {
        // struct utsname { char sysname[65]; nodename[65]; release[65];
        //                  version[65]; machine[65]; domainname[65]; }
        let fields = [
            ("Linux", 0),
            ("risky", 65),
            ("6.6.0-risky", 130),
            ("#1", 195),
            ("riscv64", 260),
            ("(none)", 325),
        ];
        for (s, off) in fields {
            for i in 0..65 {
                let b = if i < s.len() { s.as_bytes()[i] } else { 0 };
                if mem.write_u8(buf + off + i as u64, b).is_err() {
                    return -EFAULT;
                }
            }
        }
        0
    }

    fn sys_ioctl(&mut self, _fd: u64, _request: u64) -> i64 {
        // M1: pretend nothing is a TTY. musl's isatty() reads as false; OK.
        -ENOTTY
    }

    fn sys_fstat(&mut self, mem: &mut dyn GuestMemory, fd: u64, statbuf: u64) -> i64 {
        for i in 0..RV64_STAT_SIZE {
            if mem.write_u8(statbuf + i, 0).is_err() {
                return -EFAULT;
            }
        }
        // st_mode is at offset 16 in struct stat.
        if fd <= 2 {
            // stdio is a character device.
            let m: u32 = vfs::mode::S_IFCHR | 0o666;
            if mem.write_u32(statbuf + 16, m).is_err() {
                return -EFAULT;
            }
            return 0;
        }
        // Route through the VFS for any other fd.
        let st = match self.vfs.fstat(fd as i32) {
            Ok(s) => s,
            Err(e) => return vfs_errno(e),
        };
        if mem.write_u32(statbuf + 16, st.mode).is_err()
            || mem.write_u64(statbuf + 48, st.size).is_err()
            || mem.write_u64(statbuf + 0, st.ino).is_err()
        {
            return -EFAULT;
        }
        0
    }

    fn sys_openat(
        &mut self,
        mem: &mut dyn GuestMemory,
        dirfd: i32,
        path_ptr: u64,
        flags: i32,
        mode: u32,
    ) -> i64 {
        // Read a NUL-terminated path string from guest memory (cap 4096).
        let mut path = Vec::with_capacity(64);
        for i in 0..4096u64 {
            let Ok(b) = mem.read_u8(path_ptr + i) else {
                return -EFAULT;
            };
            if b == 0 {
                break;
            }
            path.push(b);
            if path.len() >= 4096 {
                return -EINVAL;
            }
        }
        match self.vfs.openat(dirfd, &path, flags, mode) {
            Ok(fd) => fd as i64,
            Err(e) => vfs_errno(e),
        }
    }

    fn sys_close(&mut self, fd: i32) -> i64 {
        if (0..=2).contains(&fd) {
            // Don't close stdio — embedders rely on it staying open.
            return 0;
        }
        match self.vfs.close(fd) {
            Ok(()) => 0,
            Err(e) => vfs_errno(e),
        }
    }

    fn sys_read(&mut self, mem: &mut dyn GuestMemory, fd: i32, buf_ptr: u64, count: u64) -> i64 {
        if fd == 0 {
            // No stdin in M3.
            return -EAGAIN;
        }
        let mut tmp = vec![0u8; count.min(1 << 20) as usize];
        let n = match self.vfs.read(fd, &mut tmp) {
            Ok(n) => n,
            Err(e) => return vfs_errno(e),
        };
        for (i, b) in tmp[..n].iter().enumerate() {
            if mem.write_u8(buf_ptr + i as u64, *b).is_err() {
                return -EFAULT;
            }
        }
        n as i64
    }

    fn sys_lseek(&mut self, fd: i32, offset: i64, whence: i32) -> i64 {
        if (0..=2).contains(&fd) {
            return -ESPIPE;
        }
        match self.vfs.lseek(fd, offset, whence) {
            Ok(off) => off,
            Err(e) => vfs_errno(e),
        }
    }

    fn sys_prlimit64(
        &mut self,
        mem: &mut dyn GuestMemory,
        _pid: u64,
        _resource: u64,
        _new_limit: u64,
        old_limit: u64,
    ) -> i64 {
        if old_limit != 0 {
            // rlim_t cur, max — return "no limit" (-1).
            let _ = (mem.write_u64(old_limit, u64::MAX), mem.write_u64(old_limit + 8, u64::MAX));
        }
        0
    }
}

fn read_bytes(mem: &mut dyn GuestMemory, addr: u64, len: usize) -> Result<Vec<u8>, ()> {
    let mut out = Vec::with_capacity(len);
    for i in 0..len {
        let Ok(b) = mem.read_u8(addr + i as u64) else { return Err(()) };
        out.push(b);
    }
    Ok(out)
}

/// Read a NUL-terminated path (cap 4096) from guest memory. Returns a
/// negative errno on fault / overlong path.
fn read_cstr(mem: &mut dyn GuestMemory, addr: u64) -> Result<Vec<u8>, i64> {
    let mut out = Vec::with_capacity(64);
    for i in 0..4096u64 {
        let Ok(b) = mem.read_u8(addr + i) else { return Err(-EFAULT) };
        if b == 0 {
            return Ok(out);
        }
        out.push(b);
    }
    Err(-EINVAL)
}
