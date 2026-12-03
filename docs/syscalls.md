# System call contracts

`LinuxLike` (in [`risky-syscall`](../crates/risky-syscall/src/lib.rs)) is the
default system call handler. This document states, for each call it
handles, what the guest observes and what the host may do, and how each
statement is checked. The full argument-by-argument behavior is in the
`LinuxLike` API documentation.

Every call passes through the capability mediator first
(`RuntimeConfig::caps`, see [SECURITY.md](../SECURITY.md#permissions)). A
denied call returns `-EPERM` without reaching `LinuxLike`.

## What the host may do

The host effects of any guest system call are limited to:

- **Standard output and error.** Writes to fds 1 and 2 are appended to
  `captured_stdout` and `captured_stderr` and, with `passthrough_io` (the
  default), written to the host's stdout and stderr.
- **The file backend.** File calls go to the installed `VirtualFs`. The
  default, `vfs::Empty`, has no files. `HostDirFs` reads one host directory,
  and if it is writable it creates, writes, truncates, and unlinks entries
  under it, holding at most `max_open_files` host descriptors per mount.
- **Randomness.** `getrandom` and `AT_RANDOM` read the configured
  `Entropy` source; `OsEntropy` reads the host's random number generator.

Memory calls change only the guest memory object. No call creates host
processes, threads, sockets, or signals, or reads host time or identity.

## Contracts

"Linux" says how the call is compared with a real RV64 Linux 6.12 kernel by
[`linux_diff.rs`](../crates/risky-runtime/tests/linux_diff.rs): the probe
cases (in [`probe.c`](../tools/linux-diff/probe.c)) that agree, and the
listed deviations in
[`deviations.tsv`](../tools/linux-diff/deviations.tsv).

### Process and identity

| Call | Guest observes | Linux |
| --- | --- | --- |
| `exit` (93), `exit_group` (94) | The run ends with `RunOutcome::Exited(a0)`. | Not compared (the probe ends with them). |
| `getpid` (172), `gettid` (178) | 1. | Matches (`getpid`, `gettid`). |
| `getuid`, `geteuid`, `getgid`, `getegid` (174 to 177) | 1000. | Deviation: Linux reports root for PID 1. |
| `set_tid_address` (96) | 1; the address is not recorded. | Matches. |
| `uname` (160) | `Linux`, `risky`, `6.6.0-risky`, `#1`, `riscv64`, `(none)`; `-EFAULT` for an unwritable buffer. | `sysname`, `machine`, and the bad pointer match; other fields differ by design. |
| `prlimit64` (261) | 0; `RLIM_INFINITY` in both fields of `old_limit`; `new_limit` ignored. | Result matches; values are a deviation. |
| Other numbers | `-ENOSYS`, counted in `unknown_counts`. | Matches (`unknown_syscall`). |

### Memory

| Call | Guest observes | Linux |
| --- | --- | --- |
| `brk` (214) | `brk(0)` returns the break; a new break within `[brk_base, brk_max]` is set and returned; otherwise the old break is returned. Grown memory reads as zero. | Matches (`brk.*`). |
| `mmap` (222) | Anonymous mappings only: a page-aligned range below the previous `mmap_top`, zeroed, with the permissions `prot` asks for (`PROT_WRITE` implies `PROT_READ`; unknown bits ignored). `-EINVAL` for a zero length or `MAP_FIXED` with an address; `-ENOMEM` when the region is exhausted; `-ENOSYS` for file mappings. | Matches (`mmap.*`), except file mappings (deviation). `MAP_FIXED` is not compared. |
| `munmap` (215) | The handed-out part of the range becomes inaccessible. Address space is reclaimed only in LIFO order. `-EINVAL` for an unaligned address or zero length. | Matches (`munmap.*`, `mmap.after_munmap.contents`). |
| `mprotect` (226) | Every page of the range gets the requested permissions. `-EINVAL` for an unaligned address or unknown `prot` bits (`PROT_SEM` is accepted); `-ENOMEM` if part of the range is unmapped. | Matches (`mprotect.*`). |
| `madvise` (233) | `MADV_DONTNEED` zeroes the range; other known advice does nothing; unknown advice is `-EINVAL`. | Matches (`madvise.*`). |

### Files and standard I/O

| Call | Guest observes | Linux |
| --- | --- | --- |
| `openat` (56) | The backend's result. Descriptors are the lowest free number of 3 or more. `-EFAULT` or `-EINVAL` for an unreadable or overlong path. | Matches (`openat.*`), except an unreadable path, which the mediator denies with `-EPERM` (deviation). |
| `close` (57) | 0 for fds 0 to 2, which stay open; otherwise the backend's result (`-EBADF` for a closed fd). | Matches (`close`, `close.again`). |
| `read` (63), `readv` (65) | Up to 1 MiB per call (per buffer for `readv`, which stops at the first buffer it does not fill) from the backend; `-EAGAIN` for fd 0; `-EISDIR` for a directory; `-EBADF` for a write-only or closed fd; `-EFAULT` for an unwritable buffer. | Matches (`read.*`, `readv.file`). fd 0 is not compared (it blocks on a console). |
| `write` (64), `writev` (66) | fds 1 and 2 are captured as described above; other fds go to the backend, up to 1 MiB per buffer, and `writev` stops at the first buffer it does not write in full (`-EBADF` for a read-only fd). `-EFAULT` for unreadable buffers; `-EINVAL` for more than 1024 iovecs. | Matches (`write.*`, `writev.*`). |
| `lseek` (62) | `-ESPIPE` for fds 0 to 2; otherwise the new offset; `-EINVAL` for a negative offset or unknown `whence`. | Matches (`lseek.*`). |
| `fstat` (80), `newfstatat` (79) | Type and permission bits (`S_IFDIR | 0755` or `S_IFREG | 0644`), size, and inode; other fields zero. `AT_EMPTY_PATH` stats the descriptor. | Type, mode, and file size match (`fstat.*`, `newfstatat.*`); directory sizes and other fields are not compared. |
| `getdents64` (61) | `linux_dirent64` records, starting with `.` and `..`, across as many calls as needed, then 0 until `lseek` rewinds the descriptor; `-EINVAL` if the buffer cannot hold the next entry. | Matches (`getdents64.*`). |
| `unlinkat` (35) | The backend's result: `-EISDIR`, `-ENOTDIR`, `-ENOTEMPTY`, `-ENOENT` as on Linux; `-EINVAL` for flags other than `AT_REMOVEDIR`. | Matches (`unlinkat.*`). |
| `readlinkat` (78) | `-EINVAL`. | Matches for a non-link (`readlinkat.not_a_link`); symbolic links are not readable. |
| `getcwd` (17) | `"/"` and 2, or `-ERANGE` for a buffer under 2 bytes. | Matches (`getcwd.*`). |
| `fcntl` (25) | 0 for every command. | Matches for `F_GETFD` (`fcntl.getfd`); other commands are not compared. |
| `ioctl` (29) | `-ENOTTY`. | Matches for files (`ioctl.file`); the guest has no terminal. |

### Time, randomness, signals, and threads

| Call | Guest observes | Linux |
| --- | --- | --- |
| `clock_gettime` (113), `gettimeofday` (169) | Zero time; `-EINVAL` for an unknown clock. | Results match (`clock_gettime.*`, `gettimeofday`); times differ by design. |
| `getrandom` (278) | Bytes from the `Entropy` source (zeros by default); `-EFAULT` for an unwritable buffer. | Results match (`getrandom.*`). |
| `rt_sigaction` (134), `rt_sigprocmask` (135) | 0, or `-EINVAL` for a sigset size other than 8. No signal is ever delivered. | Matches (`rt_sig*`). |
| `sigaltstack` (132) | 0. | Matches (`sigaltstack.query`). |
| `set_robust_list` (99) | 0, or `-EINVAL` for a length other than 24. | Matches (`set_robust_list.*`). |
| `futex` (98) | `FUTEX_WAKE` returns 0; `FUTEX_WAIT` returns `-EAGAIN` (a single thread could never be woken). | Matches for a mismatched wait and a wake (`futex.*`). |
| `rseq` (293) | `-ENOSYS`, so C libraries skip registration. | Deviation. |

## How the contracts are checked

- **Against Linux.** `scripts/linux-diff.sh` boots the probe as PID 1 of a
  pinned Debian kernel (6.12.117, by SHA-256) under `qemu-system-riscv64`
  and compares its 118 cases with Risky's. 110 match; the 8 deviations above
  are listed with reasons, and a listed case that starts matching fails the
  run. CI runs this on every change.
- **Descriptor authorization.** `tla_traces.rs` replays 600 random behaviors
  of the `DescriptorLifecycle` TLA+ model, refused attempts included, as
  real calls through the mediator, `LinuxLike`, and `HostDirFs`: every step
  the model allows succeeds with the descriptor the model assigns, every
  refused step fails, and only allowed writes change files.
- **Guest-chosen arguments.** The `syscall_args` and `hostdir_paths` fuzz
  targets check result ranges, memory permissions and zeroing, and
  confinement of host paths (see [fuzz/README.md](../fuzz/README.md)).
- **Per-call tests** in `crates/risky-syscall/tests`.
