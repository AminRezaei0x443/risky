# M16 — Linux syscall ABI completeness — report

**Goal:** every syscall M15 plugins reach is supported, or explicitly denied
via M13 caps with an audit log explaining why.

## What landed (M16.1)

- `SyscallAudit` tracer + `syscall_name(nr)` table: attach it and run a plugin
  to get the exact list of syscalls it touches (`distinct_names()`) and any
  capability denials. This is the roadmap's "audit-syscalls tracer," which is
  "itself useful — third-party embedders use it to discover what their plugins
  need." Tested against `hello` (write + exit).
- Builds on M12.10 (`on_syscall(nr, &args)`) and M13 (`on_cap_check`).

## Already present (pre-M16, via `LinuxLike`)

The handler already implements a usable core: `write`/`writev`, `read`,
`openat`/`close`/`lseek` (vfs-routed), `brk`, `mmap`/`munmap`/`mprotect`/
`madvise`, `clock_gettime`/`gettimeofday`, `exit`/`exit_group`, plus `-ENOSYS`
for the rest. M13.5 gates the boundary-crossing ones by capability.

## Honest status — what's left

The remaining M16 deliverables (threading `clone`/`futex`/`gettid`; signals
`SIGALRM`/`SIGSEGV`; async `epoll`/`io_uring`; `/proc/self/maps`,
`/proc/cpuinfo`, `/dev/urandom`) are each **implementable but not testable in
this environment without a guest that calls them** — and the RISC-V Rust target
(`riscv64imac-unknown-none-elf`) is not installed here, so new guest fixtures
can't be built. Adding unexercised syscall stubs would be untested code, which
this pass avoids on principle.

The audit tracer is the right first step regardless: it turns "which syscalls
does plugin X need?" from guesswork into a measured list, so the syscall
additions in M16.2+ are driven by real M15-plugin audit output (exactly the
roadmap's intended workflow) rather than speculative coverage.

---

## M16.3 update — driven by REAL guests (MicroPython + QuickJS)

With real RV64 Linux runtimes now running (M15.3), the audit tracer was used
as intended: run the guest, read the exact syscall surface, fix the gap.

### Measured syscall surface (`risky run --audit`)

| Runtime | syscalls observed |
| --- | --- |
| MicroPython | `set_tid_address`, `rt_sigaction`, `rt_sigprocmask`, `mmap`, `brk`, `readlinkat`, `getcwd`, `write`, `exit_group` |
| QuickJS | `set_tid_address`, `readlinkat`, `brk`, `mmap`, `munmap`, `clock_gettime`, `ioctl`, `writev`, `madvise`, `exit_group` |

**Result: zero capability denials, zero ENOSYS-induced failures.** risky's
existing `LinuxLike` surface (real `write/writev/read/brk/mmap/munmap/
clock_gettime/exit`, accept-and-ignore for `rt_sig*`/`madvise`/`ioctl`,
`-EINVAL` for `readlinkat`) is **sufficient to run real MicroPython and
QuickJS to correct results** — including `Math.random`, `Date`, `sys.version`.

### The real gap was the ISA, not a syscall (M16.3)

The audit workflow's first finding was a decode gap, not a missing syscall:
QuickJS trapped `IllegalInstruction` on `c.fsdsp` (compressed FP double store).
risky's RVC decompressor stubbed `C.FLD/FSD/FLDSP/FSDSP` as illegal; QuickJS
emits them on every FP spill. Implementing the four (expand to 32-bit
`FLD/FSD`) unblocked it. Conformance (18) + differential (8) stayed green.

### Status

- ✅ `SyscallAudit` tracer + `syscall_name` table (M16.1).
- ✅ Audit-driven: surface measured for two real runtimes; the one gap found
  (compressed FP) fixed (M16.3).
- ✅ Existing syscall surface validated sufficient for real Python + JS.
- ⏸ Threading/signals/epoll/`/proc` (roadmap M16): not needed by these
  single-threaded REPL workloads; add when a guest's audit shows it.
