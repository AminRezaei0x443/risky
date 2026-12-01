//! Linux RV64 userspace syscall adapter and virtual filesystems.
//!
//! [`LinuxLike`] implements [`SyscallHandler`] for a subset of the Linux
//! RISC-V syscall ABI: the number is in `a7`, arguments in `a0`..`a5`, and the
//! result is written to `a0`, with failures returned as a negative errno. The
//! [`LinuxLike`] documentation lists every handled syscall and what it does.
//!
//! `LinuxLike` affects the host in two ways only:
//!
//! - Guest writes to fds 1 and 2 are appended to in-memory buffers and, if
//!   [`LinuxLike::passthrough_io`] is `true` (the default), also written to
//!   the host process's stdout and stderr.
//! - File syscalls are forwarded to the installed [`vfs::VirtualFs`]
//!   backend. The default backend, [`vfs::Empty`], exposes no files. Host
//!   files become visible only through a backend such as
//!   [`vfs_v2::HostDirFs`] that the embedder installs.
//!
//! Time and process identity are fixed values: clocks read zero, and the
//! guest runs as pid 1 with uid and gid 1000. Randomness for `getrandom`
//! and `AT_RANDOM` comes from an [`entropy::Entropy`] source, which by
//! default returns zero bytes so runs are reproducible. `brk` and `mmap` only hand out addresses inside regions
//! set with [`LinuxLike::configure`], which the embedder must map read-write
//! in advance. `mmap`, `munmap`, and `mprotect` change permissions inside
//! those mappings with [`GuestMemory::protect_range`], and `mmap` zeroes the
//! memory it returns.
//!
//! # Example
//!
//! ```
//! use risky_core::Cpu64;
//! use risky_memory::{ContigArena, GuestMemory, MemFault, Perm};
//! use risky_syscall::{ENOENT, LinuxLike, SyscallContext, SyscallHandler, nr};
//!
//! let mut mem = ContigArena::new(0x1000, 0x1000);
//! mem.map(0x1000, 0x1000, Perm::RW)?;
//! mem.write_bytes(0x1000, b"hi\n")?;
//! mem.write_bytes(0x1100, b"/etc/passwd\0")?;
//!
//! let mut sys = LinuxLike::new();
//! sys.passthrough_io = false; // capture only; do not print on the host
//! let mut cpu = Cpu64::new();
//!
//! // write(1, 0x1000, 3)
//! let args = [1, 0x1000, 3, 0, 0, 0];
//! sys.dispatch(SyscallContext { cpu: &mut cpu, mem: &mut mem, nr: nr::WRITE, args });
//! assert_eq!(cpu.x(10), 3);
//! assert_eq!(sys.captured_stdout, b"hi\n");
//!
//! // openat(AT_FDCWD, "/etc/passwd", O_RDONLY): the default VFS has no files.
//! let args = [-100i64 as u64, 0x1100, 0, 0, 0, 0];
//! sys.dispatch(SyscallContext { cpu: &mut cpu, mem: &mut mem, nr: nr::OPENAT, args });
//! assert_eq!(cpu.x(10) as i64, -ENOENT);
//! # Ok::<(), MemFault>(())
//! ```

#![warn(missing_docs)]

use risky_core::{GuestMemory, Perm};
use std::io::{self, Write};

pub mod nr;
pub mod entropy;
pub mod vfs;
pub mod vfs_v2;

use vfs::{VirtualFs, vfs_errno};

pub use risky_core::host::{
    AllocError, Deny, SyscallContext, SyscallHandler, SyscallOutcome, extract_args,
};

/// Linux RV64 userspace syscall handler with a program break, an mmap
/// address region, captured stdio, and a [`VirtualFs`] backend.
///
/// [`dispatch`](SyscallHandler::dispatch) reads the syscall number and
/// arguments from the [`SyscallContext`], writes the result to `a0` (x10),
/// and returns [`SyscallOutcome::Continue`], except for `exit` and
/// `exit_group`. Pointer arguments are guest addresses accessed through
/// [`GuestMemory`] with normal permission checks. A fault, or a buffer that
/// would extend past the end of the 64-bit address space, returns `-EFAULT`
/// unless noted otherwise. Guest buffers are copied one byte at a time, so
/// an `-EFAULT` can follow a partial write to a guest buffer. Guest-supplied
/// lengths never size a host allocation directly: copies are bounded or done
/// in fixed-size chunks.
///
/// # Process and memory
///
/// - `exit` (93), `exit_group` (94): return
///   `SyscallOutcome::Exit(a0 as i32)`. Both end the whole guest.
/// - `brk` (214): `brk(0)` returns the current break. `brk(addr)` sets the
///   break to `addr` if `brk_base <= addr <= brk_max` and otherwise leaves
///   it unchanged; either way it returns the current break.
/// - `mmap` (222): returns `-ENOSYS` for file mappings (`fd != -1` without
///   `MAP_ANONYMOUS`), `-EINVAL` for `MAP_FIXED` with a nonzero address or a
///   zero length, and `-ENOMEM` if the length cannot be rounded up to 4 KiB
///   in 64 bits or the rounded length would move
///   [`mmap_top`](Self::mmap_top) below [`mmap_floor`](Self::mmap_floor) or
///   below 0. Otherwise it lowers `mmap_top` by the rounded length and
///   returns the new value. The range is zeroed with
///   [`GuestMemory::zero_range`], so it reads as zero even if an earlier
///   mapping or a stray guest store left data there, and gets the
///   permissions `prot` asks for, with
///   `PROT_WRITE` implying `PROT_READ` as on RISC-V Linux; other `prot` bits
///   are ignored, as Linux does. The address hint
///   and `offset` are ignored. If zeroing or setting permissions fails,
///   `mmap` returns `-ENOMEM` and `mmap_top` is unchanged.
/// - `munmap` (215): returns `-EINVAL` if `addr` is not 4 KiB aligned, `len`
///   is 0, or `len` cannot be rounded up to 4 KiB in 64 bits, and 0
///   otherwise. The
///   part of the range that `mmap` has handed out becomes inaccessible
///   ([`Perm::NONE`](risky_core::Perm::NONE)). If `addr == mmap_top`, it also
///   raises `mmap_top` by `len` rounded up to 4 KiB, but not above the
///   `mmap_top` last set by [`configure`](Self::configure), so address space
///   is reclaimed only in LIFO order. Ranges outside the handed-out part of
///   the mmap region are left as they are.
/// - `mprotect` (226): returns `-EINVAL` if `addr` is not 4 KiB aligned or
///   `prot` has bits other than `PROT_READ`, `PROT_WRITE`, `PROT_EXEC`, and
///   `PROT_SEM` (which has no effect),
///   and `-ENOMEM` if the rounded length overflows or
///   [`GuestMemory::protect_range`] fails, for example because part of the
///   range is unmapped. Otherwise it gives every page of the range the
///   permissions `prot` asks for, anywhere in guest memory, and returns 0.
///   `PROT_WRITE` implies `PROT_READ`.
/// - `madvise` (233): with `MADV_DONTNEED` (4), zeroes the 4 KiB-rounded
///   range with [`GuestMemory::zero_range`], as Linux does for private
///   anonymous memory, returning `-EINVAL` for an unaligned `addr` and
///   `-ENOMEM` if the range is not mapped. Other advice that Linux 6.12
///   accepts returns 0 and does nothing; unknown advice returns `-EINVAL`.
///
/// A [`GuestMemory`] that does not override
/// [`protect_range`](GuestMemory::protect_range) ignores the permission
/// changes; `risky-memory`'s backends implement them.
///
/// # Files and stdio
///
/// - `write` (64): fd 0 returns `-EBADF`. For fds 1 and 2, at most
///   `0x7fff_f000` bytes (Linux `MAX_RW_COUNT`) are copied from the guest in
///   64 KiB chunks. Each chunk is appended to
///   [`captured_stdout`](Self::captured_stdout) or
///   [`captured_stderr`](Self::captured_stderr) and, if
///   [`passthrough_io`](Self::passthrough_io) is set, written and flushed to
///   the host's stdout or stderr (host errors are ignored). The call returns
///   the number of bytes copied; if a byte is unreadable, it stops there,
///   after writing the bytes before it, and returns `-EFAULT` only if no
///   byte was copied. Other fds: up to 1 MiB is read from the guest
///   (`-EFAULT` if any of it is unreadable, with nothing written) and
///   passed to [`VirtualFs::write`], which may write fewer bytes.
/// - `writev` (66): more than 1024 iovecs, or an iovec length above
///   `i64::MAX`, returns `-EINVAL`; an unreadable iovec array returns
///   `-EFAULT`. Both are checked before anything is written. fd 0 then
///   returns `-EBADF`. For fds 1 and 2 the buffers are written like `write`,
///   up to `0x7fff_f000` bytes in total, and the call returns the total; a
///   fault in a buffer stops the call and returns the bytes written so far
///   (`-EFAULT` if none). Other fds get one `write` per buffer, stopping
///   after a short write or an error (whose errno is returned only if
///   nothing was written).
/// - `read` (63): fd 0 returns `-EAGAIN`. Other fds read up to
///   `min(count, 1 MiB)` bytes with [`VirtualFs::read`] and copy them to the
///   guest. If the copy faults, `-EFAULT` is returned after the file offset
///   has advanced.
/// - `readv` (65): checks the iovec array like `writev`, then does one
///   `read` per buffer, stopping after a short read or an error (whose errno
///   is returned only if nothing was read), and returns the total.
/// - `openat` (56): reads a NUL-terminated path of at most 4095 bytes
///   (longer returns `-EINVAL`) and passes `dirfd`, the path, `flags`, and
///   `mode` to [`VirtualFs::openat`].
/// - `close` (57): fds 0-2 return 0 and stay open; other fds are passed to
///   [`VirtualFs::close`].
/// - `lseek` (62): fds 0-2 return `-ESPIPE`; others use
///   [`VirtualFs::lseek`].
/// - `fstat` (80): zeroes the 128-byte RV64 `struct stat`, then for fds 0-2
///   sets `st_mode = S_IFCHR | 0o666`. For other fds it fills `st_ino`,
///   `st_mode`, and `st_size` from [`VirtualFs::fstat`]; all other fields
///   stay zero, including when the backend returns an error.
/// - `newfstatat` (79): reads the path. An empty path returns `-ENOENT`
///   unless `flags` has [`vfs::AT_EMPTY_PATH`], in which case `dirfd` is
///   handled like `fstat` (or `/` is stat'ed for `AT_FDCWD`). Otherwise
///   zeroes `struct stat` and fills it like `fstat` from
///   [`VirtualFs::statat`]. Other flags, including `AT_SYMLINK_NOFOLLOW`,
///   are ignored.
/// - `getdents64` (61): returns `linux_dirent64` records (`d_ino` is always
///   1; `d_off` counts entries returned so far on this fd) for as many
///   entries as fit in `count` bytes, and the number of bytes written. A
///   listing from the start (after `open` or a rewinding `lseek`) begins
///   with `.` and `..`, as on Linux.
///   Entries from [`VirtualFs::readdir`] that do not fit are kept per fd and
///   returned by the next call, so none are lost; the list is fetched again
///   only when no entries are pending, and an empty list returns 0. A
///   buffer too small for the next entry returns `-EINVAL`, and a fault
///   returns `-EFAULT`; neither consumes entries. `close` and a successful
///   `lseek` on the fd discard pending entries.
/// - `unlinkat` (35): reads the path and calls [`VirtualFs::unlinkat`] with
///   the guest's `flags` (`AT_REMOVEDIR`).
/// - `readlinkat` (78): returns `-EINVAL`. [`VirtualFs::readlinkat`] is not
///   called.
/// - `getcwd` (17): writes `"/\0"` and returns 2, or `-ERANGE` (-34) if
///   `size < 2`.
/// - `fcntl` (25): returns 0 for every fd and command and changes nothing.
/// - `ioctl` (29): returns `-ENOTTY` for every request.
///
/// # Time, identity, and other stubs
///
/// - `clock_gettime` (113): returns `-EINVAL` for a clock id Linux does not
///   have (above 11, or 10); otherwise writes a zero `timespec` and returns
///   0, even if the write faults. Negative ids (CPU-time clocks) are
///   accepted.
/// - `gettimeofday` (169): writes a zero `timeval` if `tv` is nonzero,
///   ignores `tz`, and returns 0, even if the write faults.
/// - `getrandom` (278): writes `min(len, 32 MiB - 1)` bytes from
///   [`entropy`](Self::entropy) and returns that count, or the number
///   written before a fault (`-EFAULT` if none). `flags` is ignored. With
///   the default [`Zeros`](entropy::Zeros) source the bytes are all zero.
/// - `uname` (160): fills the 390-byte `struct utsname` with `"Linux"`,
///   `"risky"`, `"6.6.0-risky"`, `"#1"`, `"riscv64"`, and `"(none)"`.
/// - `getpid` (172), `gettid` (178): return 1. `getuid`, `geteuid`,
///   `getgid`, `getegid` (174-177): return 1000.
/// - `set_tid_address` (96): returns 1 and does not record the address.
/// - `rt_sigaction` (134) and `rt_sigprocmask` (135): return `-EINVAL` if
///   the sigset size is not 8, otherwise 0. `set_robust_list` (99): returns
///   `-EINVAL` if the length is not 24, otherwise 0. `sigaltstack` (132):
///   returns 0. None of them writes old-value buffers or records anything,
///   and no signals are delivered.
/// - `prlimit64` (261): if `old_limit` is nonzero, writes `RLIM_INFINITY`
///   to both fields (faults ignored); ignores `new_limit`; returns 0.
/// - `futex` (98): `FUTEX_WAKE` returns 0 (there are no waiters).
///   `FUTEX_WAIT` returns `-EAGAIN` whether or not the word matches, since
///   in a single-threaded guest nothing could wake the caller, or `-EFAULT`
///   if the word is unreadable. Other operations return `-ENOSYS`. `rseq`
///   (293): returns `-ENOSYS`.
/// - Any other number returns `-ENOSYS` and is counted in
///   [`unknown_counts`](Self::unknown_counts).
pub struct LinuxLike {
    /// Lowest address `brk` accepts and the initial break. Set by
    /// [`configure`](Self::configure).
    pub brk_base: u64,
    /// Current program break, returned by every `brk` call.
    pub brk_current: u64,
    /// Highest address `brk` accepts. Requests above it leave the break
    /// unchanged.
    pub brk_max: u64,
    /// Exclusive top of the unallocated part of the mmap region. Each
    /// successful `mmap` lowers it by the page-rounded length and returns the
    /// new value.
    pub mmap_top: u64,
    /// `mmap` returns `-ENOMEM` instead of lowering
    /// [`mmap_top`](Self::mmap_top) below this address.
    pub mmap_floor: u64,

    /// Every byte the guest wrote to fd 1 with `write` or `writev`. Bytes are
    /// appended whether or not [`passthrough_io`](Self::passthrough_io) is
    /// set, and the buffer grows without limit until the embedder clears it.
    pub captured_stdout: Vec<u8>,
    /// Every byte the guest wrote to fd 2, kept like
    /// [`captured_stdout`](Self::captured_stdout).
    pub captured_stderr: Vec<u8>,
    /// If `true` (the default), writes to fds 1 and 2 are also written and
    /// flushed to the host process's stdout and stderr.
    pub passthrough_io: bool,

    /// Number of times each unhandled syscall number was dispatched. These
    /// calls returned `-ENOSYS`.
    pub unknown_counts: std::collections::BTreeMap<u64, u64>,

    /// Backend for the file syscalls listed above. The default,
    /// [`vfs::Empty`], has no files.
    pub vfs: Box<dyn VirtualFs + Send>,

    /// Source of the bytes `getrandom` returns and of the 16 `AT_RANDOM`
    /// bytes ([`SyscallHandler::at_random`]). The default,
    /// [`entropy::Zeros`], returns zeros.
    pub entropy: Box<dyn entropy::Entropy>,

    /// `mmap_top` as last set by `configure`; `munmap` never raises
    /// `mmap_top` above it. 0 if `configure` was never called.
    mmap_ceiling: u64,
    /// Per-fd `getdents64` state: entries read from the VFS but not yet
    /// returned to the guest.
    dir_cursors: std::collections::HashMap<i32, DirCursor>,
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
            .field("entropy", &"<dyn Entropy>")
            .field("open_dir_cursors", &self.dir_cursors.len())
            .finish_non_exhaustive()
    }
}

impl Default for LinuxLike {
    fn default() -> Self {
        Self::new()
    }
}

impl LinuxLike {
    /// Create a handler with a zero brk and mmap layout, empty capture
    /// buffers, `passthrough_io = true`, the [`vfs::Empty`] backend, and the
    /// [`entropy::Zeros`] random source.
    ///
    /// Call [`configure`](Self::configure) before running a guest; the
    /// runtime does this through [`SyscallHandler::configure_layout`].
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
            entropy: Box::new(entropy::Zeros),
            mmap_ceiling: 0,
            dir_cursors: std::collections::HashMap::new(),
        }
    }

    /// Replace the VFS backend. The previous backend, any files open in it,
    /// and pending `getdents64` entries are dropped.
    #[must_use]
    pub fn with_vfs(mut self, vfs: impl VirtualFs + Send + 'static) -> Self {
        self.vfs = Box::new(vfs);
        self.dir_cursors.clear();
        self
    }

    /// Replace the random source used by `getrandom` and `AT_RANDOM`.
    #[must_use]
    pub fn with_entropy(mut self, entropy: impl entropy::Entropy + 'static) -> Self {
        self.entropy = Box::new(entropy);
        self
    }

    /// Copy every public field except [`vfs`](Self::vfs) and
    /// [`entropy`](Self::entropy).
    ///
    /// Open files, file offsets, pending `getdents64` entries, and other
    /// backend state are not captured.
    /// Embedders that need them must snapshot the backend separately.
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

    /// Overwrite every public field except [`vfs`](Self::vfs) and
    /// [`entropy`](Self::entropy) with the values in `s`. Files opened after the snapshot stay open in the backend, and
    /// pending `getdents64` entries are kept.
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

/// Copy of a [`LinuxLike`]'s fields other than `vfs`, made by
/// [`LinuxLike::snapshot`]. Each field holds the value of the [`LinuxLike`]
/// field with the same name.
#[derive(Clone, Debug)]
pub struct LinuxLikeSnapshot {
    /// See [`LinuxLike::brk_base`].
    pub brk_base: u64,
    /// See [`LinuxLike::brk_current`].
    pub brk_current: u64,
    /// See [`LinuxLike::brk_max`].
    pub brk_max: u64,
    /// See [`LinuxLike::mmap_top`].
    pub mmap_top: u64,
    /// See [`LinuxLike::mmap_floor`].
    pub mmap_floor: u64,
    /// See [`LinuxLike::captured_stdout`].
    pub captured_stdout: Vec<u8>,
    /// See [`LinuxLike::captured_stderr`].
    pub captured_stderr: Vec<u8>,
    /// See [`LinuxLike::passthrough_io`].
    pub passthrough_io: bool,
    /// See [`LinuxLike::unknown_counts`].
    pub unknown_counts: std::collections::BTreeMap<u64, u64>,
}

impl LinuxLike {
    /// Set the `brk` range and the mmap region, and reset the break to
    /// `brk_base`.
    ///
    /// `brk` will accept addresses in `[brk_base, brk_max]`, and `mmap` will
    /// allocate downwards from `mmap_top` to `mmap_floor`. The values are not
    /// validated and no memory is mapped: the embedder must map both regions
    /// read-write in guest memory. `brk` only returns addresses; `mmap`,
    /// `munmap`, and `mprotect` change permissions within the mapping, and
    /// `mmap` zeroes what it returns, as described above. The runtime calls this through
    /// [`SyscallHandler::configure_layout`] after loading the ELF image.
    pub fn configure(&mut self, brk_base: u64, brk_max: u64, mmap_floor: u64, mmap_top: u64) {
        self.brk_base = brk_base;
        self.brk_current = brk_base;
        self.brk_max = brk_max;
        self.mmap_floor = mmap_floor;
        self.mmap_top = mmap_top;
        self.mmap_ceiling = mmap_top;
    }
}

// ---- errno values (Linux RISC-V uses generic Linux errno numbers)
/// Linux `EPERM`: operation not permitted. Syscalls return the negated value.
pub const EPERM: i64 = 1;
/// Linux `ENOENT`: no such file or directory.
pub const ENOENT: i64 = 2;
/// Linux `EBADF`: bad file descriptor.
pub const EBADF: i64 = 9;
/// Linux `EAGAIN`: resource temporarily unavailable.
pub const EAGAIN: i64 = 11;
/// Linux `ENOMEM`: out of memory.
pub const ENOMEM: i64 = 12;
/// Linux `EFAULT`: bad guest address.
pub const EFAULT: i64 = 14;
/// Linux `EINVAL`: invalid argument.
pub const EINVAL: i64 = 22;
/// Linux `ENOTTY`: inappropriate ioctl for device.
pub const ENOTTY: i64 = 25;
/// Linux `ENOSYS`: function not implemented.
pub const ENOSYS: i64 = 38;
/// Linux `EBUSY`: device or resource busy.
pub const EBUSY: i64 = 16;
/// Linux `EEXIST`: file exists.
pub const EEXIST: i64 = 17;
/// Linux `ENOTDIR`: not a directory.
pub const ENOTDIR: i64 = 20;
/// Linux `EISDIR`: is a directory.
pub const EISDIR: i64 = 21;
/// Linux `EMFILE`: too many open files.
pub const EMFILE: i64 = 24;
/// Linux `ENOTEMPTY`: directory not empty.
pub const ENOTEMPTY: i64 = 39;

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
            nr::UNLINKAT => self.sys_unlinkat(mem, args[0] as i32, args[1], args[2] as i32),
            nr::GETCWD => self.sys_getcwd(mem, args[0], args[1]),
            nr::FCNTL => self.sys_fcntl(args[0] as i32, args[1], args[2]),

            nr::BRK => self.sys_brk(args[0]),

            nr::MMAP => self.sys_mmap(
                mem,
                args[0],
                args[1],
                args[2] as i64,
                args[3] as i64,
                args[4] as i64,
                args[5] as i64,
            ),
            nr::MUNMAP => self.sys_munmap(mem, args[0], args[1]),
            nr::MPROTECT => sys_mprotect(mem, args[0], args[1], args[2]),
            nr::MADVISE => sys_madvise(mem, args[0], args[1], args[2]),

            nr::CLOCK_GETTIME => self.sys_clock_gettime(mem, args[0], args[1]),
            nr::GETTIMEOFDAY => self.sys_gettimeofday(mem, args[0]),
            nr::GETRANDOM => self.sys_getrandom(mem, args[0], args[1], args[2]),

            nr::UNAME => self.sys_uname(mem, args[0]),
            nr::IOCTL => self.sys_ioctl(args[0], args[1]),
            nr::FSTAT => self.sys_fstat(mem, args[0], args[1]),
            nr::NEWFSTATAT => {
                self.sys_newfstatat(mem, args[0] as i32, args[1], args[2], args[3] as i32)
            }
            nr::READLINKAT => -EINVAL,
            nr::OPENAT => {
                self.sys_openat(mem, args[0] as i32, args[1], args[2] as i32, args[3] as u32)
            }
            nr::CLOSE => self.sys_close(args[0] as i32),
            nr::LSEEK => self.sys_lseek(args[0] as i32, args[1] as i64, args[2] as i32),
            nr::READ => self.sys_read(mem, args[0] as i32, args[1], args[2]),
            nr::READV => self.sys_readv(mem, args[0] as i32, args[1], args[2]),

            // Process-identity
            nr::GETPID | nr::GETTID => 1,
            nr::GETUID | nr::GETEUID => 1000,
            nr::GETGID | nr::GETEGID => 1000,

            // libc startup compatibility stubs (accept and ignore)
            nr::SET_TID_ADDRESS => 1,
            // The list is never walked: there is one thread and no exit hooks.
            nr::SET_ROBUST_LIST => if args[1] == 24 { 0 } else { -EINVAL },
            nr::RSEQ => -ENOSYS,
            nr::PRLIMIT64 => self.sys_prlimit64(mem, args[0], args[1], args[2], args[3]),
            // Signals are never delivered; only the sigset size is checked.
            nr::RT_SIGACTION => if args[3] == 8 { 0 } else { -EINVAL },
            nr::RT_SIGPROCMASK => if args[3] == 8 { 0 } else { -EINVAL },
            nr::SIGALTSTACK => 0,
            nr::FUTEX => sys_futex(mem, args[0], args[1], args[2]),

            other => {
                *self.unknown_counts.entry(other).or_insert(0) += 1;
                -ENOSYS
            }
        };
        cpu.set_x(10, ret as u64);
        SyscallOutcome::Continue
    }

    /// Reserve `len` bytes, rounded up to 4 KiB, from the mmap region, as a
    /// guest `mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_PRIVATE |
    /// MAP_ANONYMOUS, -1, 0)` would, and return the start address.
    ///
    /// The range reads as zero and is readable and writable, as for the
    /// guest call. Returns [`AllocError::OutOfMemory`] if the region is
    /// exhausted, `len` is 0, or the memory cannot be prepared.
    fn host_alloc(&mut self, mem: &mut dyn GuestMemory, len: u64) -> Result<u64, AllocError> {
        // PROT_READ | PROT_WRITE = 3; MAP_PRIVATE | MAP_ANONYMOUS = 0x22.
        let r = self.sys_mmap(mem, 0, len, 3, 0x22, -1, 0);
        if r < 0 {
            Err(AllocError::OutOfMemory)
        } else {
            Ok(r as u64)
        }
    }

    /// Release a [`host_alloc`](Self::host_alloc) range, as a guest
    /// `munmap(addr, len)` would. The address range is reclaimed only if
    /// `addr` is the most recent unreleased allocation; otherwise it stays
    /// unusable until [`configure`](Self::configure) is called again. The
    /// range becomes inaccessible either way.
    fn host_free(&mut self, mem: &mut dyn GuestMemory, addr: u64, len: u64) {
        self.sys_munmap(mem, addr, len);
    }

    fn configure_layout(&mut self, brk_base: u64, brk_max: u64, mmap_floor: u64, mmap_top: u64) {
        self.configure(brk_base, brk_max, mmap_floor, mmap_top);
    }

    /// 16 bytes from [`entropy`](Self::entropy).
    fn at_random(&mut self) -> [u8; 16] {
        let mut b = [0u8; 16];
        self.entropy.fill(&mut b);
        b
    }
}

const ESPIPE: i64 = 29;
const ERANGE: i64 = 34;
// Linux asm-generic RV64 `struct stat` is 128 bytes. Writing the host
// x86_64 size (144) corrupts adjacent guest stack slots.
const RV64_STAT_SIZE: u64 = 128;
/// Linux `MAX_RW_COUNT`: the most bytes one `write`/`writev` transfers.
const MAX_RW_COUNT: u64 = 0x7fff_f000;
/// Linux `UIO_MAXIOV`: the most iovecs `writev` accepts.
const UIO_MAXIOV: u64 = 1024;
/// Most bytes one `getrandom` call returns (Linux: 32 MiB - 1).
const GETRANDOM_MAX: u64 = (1 << 25) - 1;
/// Most bytes passed to the VFS by one `read` or `write`.
const VFS_IO_MAX: u64 = 1 << 20;
/// Size of the host buffer used to copy stdio writes from the guest.
const STDIO_CHUNK: u64 = 64 * 1024;
const PAGE: u64 = 0x1000;

impl LinuxLike {
    fn sys_write(&mut self, mem: &mut dyn GuestMemory, fd: u64, buf: u64, len: u64) -> i64 {
        match fd {
            0 => -EBADF,
            1 | 2 => {
                let (n, faulted) = self.stdio_write(mem, fd, buf, len.min(MAX_RW_COUNT));
                if faulted && n == 0 { -EFAULT } else { n as i64 }
            }
            // route real fds through the VFS (write to a HostDirFs
            // file, etc). The fd's rights were frozen at open.
            _ => {
                let bytes = match read_bytes(mem, buf, len.min(VFS_IO_MAX) as usize) {
                    Ok(b) => b,
                    Err(()) => return -EFAULT,
                };
                match self.vfs.write(fd as i32, &bytes) {
                    Ok(n) => n as i64,
                    Err(e) => vfs_errno(e),
                }
            }
        }
    }

    /// Copy `len` guest bytes at `buf` to stdout (fd 1) or stderr (fd 2) in
    /// chunks of at most [`STDIO_CHUNK`] bytes, so the host never allocates
    /// based on the guest's length. Stops at the first unreadable byte,
    /// after writing the readable bytes before it. Returns the number of
    /// bytes written and whether a fault stopped the copy.
    fn stdio_write(&mut self, mem: &mut dyn GuestMemory, fd: u64, buf: u64, len: u64) -> (u64, bool) {
        let mut chunk = Vec::with_capacity(len.min(STDIO_CHUNK) as usize);
        let mut done = 0u64;
        while done < len {
            let n = (len - done).min(STDIO_CHUNK);
            chunk.clear();
            let mut faulted = false;
            for i in 0..n {
                let byte = buf
                    .checked_add(done + i)
                    .and_then(|addr| mem.read_u8(addr).ok());
                let Some(b) = byte else {
                    faulted = true;
                    break;
                };
                chunk.push(b);
            }
            if !chunk.is_empty() {
                let bytes = std::mem::take(&mut chunk);
                self.write_to_fd(fd, &bytes);
                chunk = bytes;
            }
            done += chunk.len() as u64;
            if faulted {
                return (done, true);
            }
        }
        (done, false)
    }

    /// Path-based stat through [`VirtualFs::statat`], or of `dirfd` itself
    /// for an empty path with `AT_EMPTY_PATH`.
    fn sys_newfstatat(
        &mut self,
        mem: &mut dyn GuestMemory,
        dirfd: i32,
        path_ptr: u64,
        statbuf: u64,
        flags: i32,
    ) -> i64 {
        let path = match read_cstr(mem, path_ptr) {
            Ok(p) => p,
            Err(e) => return e,
        };
        if path.is_empty() {
            if (flags & vfs::AT_EMPTY_PATH) == 0 {
                return -ENOENT;
            }
            if dirfd != vfs::AT_FDCWD {
                // Sign-extend so a negative dirfd stays an invalid fd.
                return self.sys_fstat(mem, i64::from(dirfd) as u64, statbuf);
            }
        }
        if zero_stat(mem, statbuf).is_err() {
            return -EFAULT;
        }
        let path: &[u8] = if path.is_empty() { b"/" } else { &path };
        let st = match self.vfs.statat(dirfd, path) {
            Ok(s) => s,
            Err(e) => return vfs_errno(e),
        };
        if fill_stat(mem, statbuf, &st).is_err() {
            return -EFAULT;
        }
        0
    }

    /// `getdents64` — serialize directory entries into the Linux
    /// `struct linux_dirent64` layout. Entries that do not fit stay in the
    /// fd's cursor for the next call.
    fn sys_getdents64(
        &mut self,
        mem: &mut dyn GuestMemory,
        fd: i32,
        buf_ptr: u64,
        count: u64,
    ) -> i64 {
        if self.dir_cursors.get(&fd).is_none_or(|c| c.pending.is_empty()) {
            let entries = match self.vfs.readdir(fd) {
                Ok(e) => e,
                Err(e) => return vfs_errno(e),
            };
            let cursor = self.dir_cursors.entry(fd).or_default();
            // A listing from the start begins with `.` and `..`, as on Linux.
            if cursor.pos == 0 {
                for name in [".", ".."] {
                    cursor.pending.push_back(vfs_v2::DirEntry { name: name.into(), d_type: vfs_v2::DT_DIR });
                }
            }
            cursor.pending.extend(entries);
            if cursor.pending.is_empty() {
                // End of directory. Keep the cursor (now past `.` and `..`)
                // until a rewind or close, so later calls also return 0
                // instead of starting over.
                return 0;
            }
        }
        let cursor = self.dir_cursors.get_mut(&fd).expect("cursor filled above");
        let mut out = Vec::<u8>::new();
        let mut taken = 0usize;
        let mut pos = cursor.pos;
        for e in &cursor.pending {
            let name = e.name.as_bytes();
            // header: d_ino(8) d_off(8) d_reclen(2) d_type(1) + name + NUL,
            // padded to 8 bytes.
            let reclen = (19 + name.len() + 1 + 7) & !7;
            if reclen > usize::from(u16::MAX) || out.len() + reclen > count as usize {
                break;
            }
            pos += 1;
            let start = out.len();
            out.extend_from_slice(&1u64.to_le_bytes()); // d_ino
            out.extend_from_slice(&pos.to_le_bytes()); // d_off: position of the next entry
            out.extend_from_slice(&(reclen as u16).to_le_bytes()); // d_reclen
            out.push(e.d_type); // d_type
            out.extend_from_slice(name);
            out.push(0);
            out.resize(start + reclen, 0); // pad
            taken += 1;
        }
        if taken == 0 {
            // Linux: the buffer cannot hold the next entry.
            return -EINVAL;
        }
        if write_guest(mem, buf_ptr, &out).is_err() {
            // Nothing is consumed; the guest can retry with a valid buffer.
            return -EFAULT;
        }
        cursor.pending.drain(..taken);
        cursor.pos = pos;
        out.len() as i64
    }

    /// `fcntl` stub: every command returns 0 without effect, for any fd.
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
            return -ERANGE;
        }
        if write_guest(mem, buf, cwd).is_err() {
            return -EFAULT;
        }
        cwd.len() as i64
    }

    /// `unlinkat` via the VFS mount.
    fn sys_unlinkat(&mut self, mem: &mut dyn GuestMemory, dirfd: i32, path_ptr: u64, flags: i32) -> i64 {
        let path = match read_cstr(mem, path_ptr) {
            Ok(p) => p,
            Err(e) => return e,
        };
        match self.vfs.unlinkat(dirfd, &path, flags) {
            Ok(()) => 0,
            Err(e) => vfs_errno(e),
        }
    }

    fn sys_writev(&mut self, mem: &mut dyn GuestMemory, fd: u64, iov: u64, iovcnt: u64) -> i64 {
        // Read and check the whole iovec array before writing anything.
        let iovs = match read_iovecs(mem, iov, iovcnt) {
            Ok(v) => v,
            Err(e) => return e,
        };
        if fd == 0 {
            return -EBADF;
        }
        if fd > 2 {
            // Files: one VirtualFs write per buffer. A write covers at most
            // VFS_IO_MAX bytes, so stop at the first buffer not written in
            // full: going on would skip the rest of it, and the count would
            // describe bytes other than the ones written.
            let mut total = 0i64;
            for (base, len) in iovs {
                let r = self.sys_write(mem, fd, base, len.min(VFS_IO_MAX));
                if r < 0 {
                    return if total == 0 { r } else { total };
                }
                total += r;
                if (r as u64) < len {
                    break;
                }
            }
            return total;
        }
        let mut total = 0u64;
        for (base, len) in iovs {
            let want = len.min(MAX_RW_COUNT - total);
            if want == 0 {
                if total == MAX_RW_COUNT {
                    break;
                }
                continue;
            }
            let (n, faulted) = self.stdio_write(mem, fd, base, want);
            total += n;
            if faulted {
                return if total == 0 { -EFAULT } else { total as i64 };
            }
        }
        total as i64
    }

    fn write_to_fd(&mut self, fd: u64, bytes: &[u8]) {
        // Always capture; optionally also forward to host.
        let buf = if fd == 1 {
            &mut self.captured_stdout
        } else {
            &mut self.captured_stderr
        };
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

    #[allow(clippy::too_many_arguments)]
    fn sys_mmap(
        &mut self,
        mem: &mut dyn GuestMemory,
        addr: u64,
        length: u64,
        prot: i64,
        flags: i64,
        fd: i64,
        _offset: i64,
    ) -> i64 {
        const MAP_FIXED: i64 = 0x10;
        const MAP_ANONYMOUS: i64 = 0x20;
        if fd != -1 && (flags & MAP_ANONYMOUS) == 0 {
            // File-backed mmap is unsupported.
            return -ENOSYS;
        }
        if (flags & MAP_FIXED) != 0 && addr != 0 {
            // MAP_FIXED is unsupported (would require carving at a
            // specific address; the arena doesn't track that).
            return -EINVAL;
        }
        // Linux's mmap ignores `prot` bits it does not know.
        let perm = prot_perm(prot as u64 & 7).expect("three bits");
        // `length` comes from the guest: a length that cannot be rounded up
        // to a page, or that does not fit below `mmap_top`, is ENOMEM.
        let Some(aligned_len) = length.checked_next_multiple_of(PAGE) else {
            return -ENOMEM;
        };
        if aligned_len == 0 {
            return -EINVAL;
        }
        let Some(new_top) = self.mmap_top.checked_sub(aligned_len) else {
            return -ENOMEM;
        };
        if new_top < self.mmap_floor {
            return -ENOMEM;
        }
        // A fresh mapping reads as zero. Every page is zeroed: memory handed
        // out before may hold old contents, and the guest can also write
        // memory not yet handed out, which the embedder mapped read-write.
        // Permissions are always applied, since an earlier `mprotect` can
        // have changed them too.
        if mem.zero_range(new_top, aligned_len).is_err() || mem.protect_range(new_top, aligned_len, perm).is_err() {
            return -ENOMEM;
        }
        self.mmap_top = new_top;
        self.mmap_top as i64
    }

    fn sys_munmap(&mut self, mem: &mut dyn GuestMemory, addr: u64, len: u64) -> i64 {
        if !addr.is_multiple_of(PAGE) || len == 0 {
            return -EINVAL;
        }
        let Some(aligned_len) = len.checked_next_multiple_of(PAGE) else {
            return -EINVAL;
        };
        // Revoke access to the handed-out part, `[mmap_top, mmap_ceiling)`.
        let lo = addr.max(self.mmap_top);
        let hi = addr.saturating_add(aligned_len).min(self.mmap_ceiling);
        // A memory that rejects the change (the arena's region limit) fails
        // the call before any allocator state changes, as Linux fails
        // `munmap` with ENOMEM when the mapping count would be exceeded.
        if lo < hi && mem.protect_range(lo, hi - lo, Perm::NONE).is_err() {
            return -ENOMEM;
        }
        // LIFO reclaim: if the freed region is the most recent allocation
        // (`addr == mmap_top`), bump mmap_top back up. Out-of-order frees
        // leak address space — the typed_call wrapper releases args in
        // reverse order to make this work for nested staging.
        if aligned_len > 0 && addr == self.mmap_top {
            let raised = self.mmap_top.saturating_add(aligned_len);
            // Never raise the top above the configured ceiling, so a guest
            // cannot make later `mmap` calls return addresses outside the
            // region (for example, inside its stack).
            self.mmap_top = if self.mmap_ceiling >= self.mmap_top {
                raised.min(self.mmap_ceiling)
            } else {
                raised
            };
        }
        0
    }

    fn sys_clock_gettime(&mut self, mem: &mut dyn GuestMemory, clock_id: u64, tp: u64) -> i64 {
        // Linux's clocks are 0 to 11 except 10 (CLOCK_SGI_CYCLE, removed).
        // Negative ids name per-process and per-thread CPU clocks.
        let id = clock_id as i32;
        if id >= 0 && (id > 11 || id == 10) {
            return -EINVAL;
        }
        // Deterministic: always return zero. Embedders override via custom handler.
        let _ = write_guest(mem, tp, &[0u8; 16]);
        0
    }

    fn sys_gettimeofday(&mut self, mem: &mut dyn GuestMemory, tv: u64) -> i64 {
        if tv != 0 {
            let _ = write_guest(mem, tv, &[0u8; 16]);
        }
        0
    }

    fn sys_getrandom(&mut self, mem: &mut dyn GuestMemory, buf: u64, len: u64, _flags: u64) -> i64 {
        let total = len.min(GETRANDOM_MAX);
        let mut chunk = [0u8; 4096];
        let mut done = 0u64;
        while done < total {
            let n = (total - done).min(chunk.len() as u64) as usize;
            self.entropy.fill(&mut chunk[..n]);
            for (i, &byte) in chunk[..n].iter().enumerate() {
                let at = done + i as u64;
                let ok = buf.checked_add(at).is_some_and(|a| mem.write_u8(a, byte).is_ok());
                if !ok {
                    return if at == 0 { -EFAULT } else { at as i64 };
                }
            }
            done += n as u64;
        }
        total as i64
    }

    fn sys_uname(&mut self, mem: &mut dyn GuestMemory, buf: u64) -> i64 {
        // struct utsname { char sysname[65]; nodename[65]; release[65];
        //                  version[65]; machine[65]; domainname[65]; }
        let fields = ["Linux", "risky", "6.6.0-risky", "#1", "riscv64", "(none)"];
        let mut uts = [0u8; 6 * 65];
        for (i, s) in fields.iter().enumerate() {
            uts[i * 65..i * 65 + s.len()].copy_from_slice(s.as_bytes());
        }
        if write_guest(mem, buf, &uts).is_err() {
            return -EFAULT;
        }
        0
    }

    fn sys_ioctl(&mut self, _fd: u64, _request: u64) -> i64 {
        // pretend nothing is a TTY. musl's isatty() reads as false; OK.
        -ENOTTY
    }

    fn sys_fstat(&mut self, mem: &mut dyn GuestMemory, fd: u64, statbuf: u64) -> i64 {
        if zero_stat(mem, statbuf).is_err() {
            return -EFAULT;
        }
        if fd <= 2 {
            // stdio is a character device.
            let st = vfs::VfsStat { mode: vfs::mode::S_IFCHR | 0o666, size: 0, ino: 0 };
            return if fill_stat(mem, statbuf, &st).is_ok() { 0 } else { -EFAULT };
        }
        // Route through the VFS for any other fd.
        let st = match self.vfs.fstat(fd as i32) {
            Ok(s) => s,
            Err(e) => return vfs_errno(e),
        };
        if fill_stat(mem, statbuf, &st).is_err() {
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
        let path = match read_cstr(mem, path_ptr) {
            Ok(p) => p,
            Err(e) => return e,
        };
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
        self.dir_cursors.remove(&fd);
        match self.vfs.close(fd) {
            Ok(()) => 0,
            Err(e) => vfs_errno(e),
        }
    }

    fn sys_readv(&mut self, mem: &mut dyn GuestMemory, fd: i32, iov: u64, iovcnt: u64) -> i64 {
        let iovs = match read_iovecs(mem, iov, iovcnt) {
            Ok(v) => v,
            Err(e) => return e,
        };
        // One read per buffer, stopping at a short read, as for a file.
        let mut total = 0i64;
        for (base, len) in iovs {
            if len == 0 {
                continue;
            }
            let r = self.sys_read(mem, fd, base, len);
            if r < 0 {
                return if total == 0 { r } else { total };
            }
            total += r;
            // Stop at the first buffer not filled: a read covers at most
            // VFS_IO_MAX bytes (see `sys_writev`).
            if (r as u64) < len {
                break;
            }
        }
        total
    }

    fn sys_read(&mut self, mem: &mut dyn GuestMemory, fd: i32, buf_ptr: u64, count: u64) -> i64 {
        if fd == 0 {
            // Stdin is not connected to the host.
            return -EAGAIN;
        }
        let mut tmp = vec![0u8; count.min(VFS_IO_MAX) as usize];
        let n = match self.vfs.read(fd, &mut tmp) {
            Ok(n) => n.min(tmp.len()),
            Err(e) => return vfs_errno(e),
        };
        if write_guest(mem, buf_ptr, &tmp[..n]).is_err() {
            return -EFAULT;
        }
        n as i64
    }

    fn sys_lseek(&mut self, fd: i32, offset: i64, whence: i32) -> i64 {
        if (0..=2).contains(&fd) {
            return -ESPIPE;
        }
        match self.vfs.lseek(fd, offset, whence) {
            Ok(off) => {
                // Buffered directory entries belong to the old position.
                self.dir_cursors.remove(&fd);
                off
            }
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
            let _ = write_guest(mem, old_limit, &[0xff; 16]);
        }
        0
    }
}

/// Directory entries returned by [`VirtualFs::readdir`] that the guest has
/// not consumed yet, and the number it has.
#[derive(Debug, Default)]
struct DirCursor {
    pending: std::collections::VecDeque<vfs_v2::DirEntry>,
    pos: u64,
}

/// Guest permissions for an `mprotect` `prot`, or `None` if it has bits
/// other than `PROT_READ` (1), `PROT_WRITE` (2), `PROT_EXEC` (4), and
/// `PROT_SEM` (8, no effect), as Linux checks. RISC-V has no write-only
/// pages, so `PROT_WRITE` implies `PROT_READ`.
fn prot_perm(prot: u64) -> Option<Perm> {
    if prot & !0xf != 0 {
        return None;
    }
    let mut bits = (prot & 7) as u8;
    if bits & 2 != 0 {
        bits |= 1;
    }
    Some(Perm(bits))
}

/// The `(base, len)` pairs of a guest iovec array, checked as Linux does:
/// more than [`UIO_MAXIOV`] entries or a length above `i64::MAX` is
/// `-EINVAL`, an unreadable array `-EFAULT`.
fn read_iovecs(mem: &mut dyn GuestMemory, iov: u64, iovcnt: u64) -> Result<Vec<(u64, u64)>, i64> {
    if iovcnt > UIO_MAXIOV {
        return Err(-EINVAL);
    }
    let mut iovs = Vec::with_capacity(iovcnt as usize);
    for i in 0..iovcnt {
        let entry = iov.checked_add(i * 16).ok_or(-EFAULT)?;
        let base = mem.read_u64(entry);
        let len = entry.checked_add(8).map(|a| mem.read_u64(a));
        let (Ok(base), Some(Ok(len))) = (base, len) else {
            return Err(-EFAULT);
        };
        if len > i64::MAX as u64 {
            return Err(-EINVAL);
        }
        iovs.push((base, len));
    }
    Ok(iovs)
}

/// `futex` for a single-threaded guest: `FUTEX_WAKE` wakes nobody and
/// returns 0; `FUTEX_WAIT` returns `-EAGAIN` when the word differs from the
/// expected value (as Linux) and also when it matches, since no other thread
/// could ever wake the caller. Other operations return `-ENOSYS`.
fn sys_futex(mem: &mut dyn GuestMemory, uaddr: u64, op: u64, val: u64) -> i64 {
    const FUTEX_WAIT: u64 = 0;
    const FUTEX_WAKE: u64 = 1;
    const FUTEX_CMD_MASK: u64 = !(128 | 256); // PRIVATE_FLAG, CLOCK_REALTIME
    match op & FUTEX_CMD_MASK {
        FUTEX_WAKE => 0,
        FUTEX_WAIT => match mem.read_u32(uaddr) {
            Ok(_) => -EAGAIN,
            Err(_) => -EFAULT,
        },
        _ => {
            let _ = val;
            -ENOSYS
        }
    }
}

fn sys_mprotect(mem: &mut dyn GuestMemory, addr: u64, len: u64, prot: u64) -> i64 {
    if !addr.is_multiple_of(PAGE) {
        return -EINVAL;
    }
    let Some(perm) = prot_perm(prot) else {
        return -EINVAL;
    };
    let Some(aligned_len) = len.checked_next_multiple_of(PAGE) else {
        return -ENOMEM;
    };
    match mem.protect_range(addr, aligned_len, perm) {
        Ok(()) => 0,
        Err(_) => -ENOMEM,
    }
}

fn sys_madvise(mem: &mut dyn GuestMemory, addr: u64, len: u64, advice: u64) -> i64 {
    const MADV_DONTNEED: u64 = 4;
    // Advice values Linux 6.12 accepts; others are EINVAL.
    let known = matches!(advice, 0..=4 | 8..=25 | 100 | 101);
    if !known {
        return -EINVAL;
    }
    if advice != MADV_DONTNEED {
        return 0;
    }
    if !addr.is_multiple_of(PAGE) {
        return -EINVAL;
    }
    let Some(aligned_len) = len.checked_next_multiple_of(PAGE) else {
        return -EINVAL;
    };
    match mem.zero_range(addr, aligned_len) {
        Ok(()) => 0,
        Err(_) => -ENOMEM,
    }
}

/// Read `len` guest bytes at `addr`. The caller bounds `len`.
fn read_bytes(mem: &mut dyn GuestMemory, addr: u64, len: usize) -> Result<Vec<u8>, ()> {
    let mut out = Vec::with_capacity(len);
    for i in 0..len as u64 {
        let a = addr.checked_add(i).ok_or(())?;
        out.push(mem.read_u8(a).map_err(|_| ())?);
    }
    Ok(out)
}

/// Write `bytes` to guest memory at `addr`, one byte at a time. Fails on
/// the first unwritable byte (earlier bytes stay written) or if the range
/// wraps past the end of the address space.
fn write_guest(mem: &mut dyn GuestMemory, addr: u64, bytes: &[u8]) -> Result<(), ()> {
    for (i, &b) in bytes.iter().enumerate() {
        let a = addr.checked_add(i as u64).ok_or(())?;
        mem.write_u8(a, b).map_err(|_| ())?;
    }
    Ok(())
}

/// Zero the 128-byte RV64 `struct stat` at `statbuf`.
fn zero_stat(mem: &mut dyn GuestMemory, statbuf: u64) -> Result<(), ()> {
    write_guest(mem, statbuf, &[0u8; RV64_STAT_SIZE as usize])
}

/// Store `st_ino` (offset 0), `st_mode` (16), and `st_size` (48).
fn fill_stat(mem: &mut dyn GuestMemory, statbuf: u64, st: &vfs::VfsStat) -> Result<(), ()> {
    write_guest(mem, statbuf, &st.ino.to_le_bytes())?;
    write_guest(mem, statbuf.checked_add(16).ok_or(())?, &st.mode.to_le_bytes())?;
    write_guest(mem, statbuf.checked_add(48).ok_or(())?, &st.size.to_le_bytes())
}

/// Read a NUL-terminated path (cap 4096) from guest memory. Returns a
/// negative errno on fault / overlong path.
fn read_cstr(mem: &mut dyn GuestMemory, addr: u64) -> Result<Vec<u8>, i64> {
    let mut out = Vec::with_capacity(64);
    for i in 0..4096u64 {
        let Some(a) = addr.checked_add(i) else {
            return Err(-EFAULT);
        };
        let Ok(b) = mem.read_u8(a) else {
            return Err(-EFAULT);
        };
        if b == 0 {
            return Ok(out);
        }
        out.push(b);
    }
    Err(-EINVAL)
}
