//! Linux RISC-V (asm-generic) syscall numbers used by [`crate::LinuxLike`].
//!
//! See the [`LinuxLike`](crate::LinuxLike) documentation for how each one is
//! handled.

/// `getcwd`.
pub const GETCWD: u64 = 17;
/// `fcntl`.
pub const FCNTL: u64 = 25;
/// `ioctl`.
pub const IOCTL: u64 = 29;
/// `mkdirat`. Not handled by [`crate::LinuxLike`], which returns `-ENOSYS`.
pub const MKDIRAT: u64 = 34;
/// `unlinkat`.
pub const UNLINKAT: u64 = 35;
/// `getdents64`.
pub const GETDENTS64: u64 = 61;
/// `readlinkat`.
pub const READLINKAT: u64 = 78;
/// `newfstatat`.
pub const NEWFSTATAT: u64 = 79;
/// `fstat`.
pub const FSTAT: u64 = 80;
/// `openat`.
pub const OPENAT: u64 = 56;
/// `close`.
pub const CLOSE: u64 = 57;
/// `lseek`.
pub const LSEEK: u64 = 62;
/// `read`.
pub const READ: u64 = 63;
/// `write`.
pub const WRITE: u64 = 64;
/// `readv`.
pub const READV: u64 = 65;
/// `writev`.
pub const WRITEV: u64 = 66;
/// `exit`.
pub const EXIT: u64 = 93;
/// `exit_group`.
pub const EXIT_GROUP: u64 = 94;
/// `set_tid_address`.
pub const SET_TID_ADDRESS: u64 = 96;
/// `set_robust_list`.
pub const SET_ROBUST_LIST: u64 = 99;
/// `futex`.
pub const FUTEX: u64 = 98;
/// `nanosleep`.
pub const NANOSLEEP: u64 = 101;
/// `setitimer`.
pub const SETITIMER: u64 = 103;
/// `clock_gettime`.
pub const CLOCK_GETTIME: u64 = 113;
/// `rt_sigaction`.
pub const RT_SIGACTION: u64 = 134;
/// `rt_sigprocmask`.
pub const RT_SIGPROCMASK: u64 = 135;
/// `sigaltstack`.
pub const SIGALTSTACK: u64 = 132;
/// `uname`.
pub const UNAME: u64 = 160;
/// `gettimeofday`.
pub const GETTIMEOFDAY: u64 = 169;
/// `getpid`.
pub const GETPID: u64 = 172;
/// `gettid`.
pub const GETTID: u64 = 178;
/// `getuid`.
pub const GETUID: u64 = 174;
/// `geteuid`.
pub const GETEUID: u64 = 175;
/// `getgid`.
pub const GETGID: u64 = 176;
/// `getegid`.
pub const GETEGID: u64 = 177;
/// `brk`.
pub const BRK: u64 = 214;
/// `munmap`.
pub const MUNMAP: u64 = 215;
/// `mmap`.
pub const MMAP: u64 = 222;
/// `mprotect`.
pub const MPROTECT: u64 = 226;
/// `madvise`.
pub const MADVISE: u64 = 233;
/// `prlimit64`.
pub const PRLIMIT64: u64 = 261;
/// `getrandom`.
pub const GETRANDOM: u64 = 278;
/// `rseq`.
pub const RSEQ: u64 = 293;
