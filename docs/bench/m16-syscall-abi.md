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
