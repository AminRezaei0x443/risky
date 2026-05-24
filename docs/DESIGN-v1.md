# risky Design v1

This document supersedes `DESIGN.md`. It folds in the critique from
`critique.md` and adds a foundational **Building Blocks** section that defines
risky as a composition of swappable components rather than a monolith.

## What Changed From v0

- **RV128 is dropped from v0.** The `Xlen` abstraction is kept as a clean
  extension point so a future RV128 (or other width) profile can be added
  without refactor, but no RV128 code, opcodes, fixtures, or syscall paths
  ship in v0.
- **F/D floating point joins required v0 ISA.** Without it, stock-toolchain
  Linux binaries don't run, which violates the "useful userspace runtime"
  product goal.
- **v0 syscall set expanded** to actually run static musl binaries through
  startup and a hello-world.
- **TLS / `tp` setup, vDSO, signals, auxv** all explicitly designed.
- **Building Blocks architecture** defines pluggable traits for memory,
  engines, syscalls, limits, code cache, clocks, RNG, and observability.
- **Snapshot/reset** is a designed feature, not a milestone bullet.
- **Cancellation + cooperative yield** added to the embedding API.
- **Milestones reordered**: x86\_64 baseline → AArch64 baseline → tracing.
- **Threat model** stated explicitly.
- **License posture** stated: MIT/Apache only, no GPL contamination from
  QEMU, libriscv, or other copyleft sources.

## Product Shape

risky is a userspace RISC-V runtime:

- Loads static RISC-V ELF programs.
- Builds a compact guest address space with text, data, heap, stack, argv,
  envp, auxv, TLS, and virtual file descriptors.
- Executes `RV64IMAFDC` plus userspace `Zicsr`/counter behavior.
- Routes `ecall` through a deny-by-default syscall table.
- Enforces instruction, memory, syscall, fd, output, and deadline limits.
- Exposes both a CLI and an embedding API.

The runtime must be useful as a library even if no full-system emulator is
ever built. Long-term full-system execution is a separate product surface
and is out of scope.

## Hard Requirements

- Implementation language: Rust.
- v0 ISA target: `RV64IMAFDC`.
- Required extensions: `M`, `A`, `F`, `D`, `C`. None are optional.
  - `C` — modern toolchains emit compressed; improves I-cache behavior.
  - `A` — libc and Rust atomics require LR/SC/AMO even for single-threaded
    programs.
  - `F`/`D` — stock GCC/Clang RV64 targets emit hard-float by default;
    omitting them breaks the "run real binaries" promise.
- Required architecture hooks: an `Xlen` width abstraction must exist so
  width-specialized engines can be added later without refactor. v0 ships
  only the 64-bit specialization.
- First execution mode: predecoded Rust interpreter.
- First performance milestone: hot-loop performance measured before adding
  JIT.
- First syscall model: Linux-like userspace syscalls, allowlisted.
- First safety model: in-process sandbox with Rust bounds checks and small
  audited `unsafe` boundaries; optional out-of-process isolation later.
- License posture: MIT OR Apache-2.0. No GPL-derived code, decode tables,
  test vectors, or binary-translation snippets. Dependencies must be
  compatible.

## Threat Model

risky's primary threat model is **untrusted guest, trusted host integrator**.

In scope:

- A malicious guest binary attempting to:
  - Read or write host memory outside its guest address space.
  - Execute host code outside the JIT helper ABI.
  - Escape via crafted ELF, syscall arguments, or memory primitives.
  - Exhaust host CPU, memory, fds, or output beyond configured limits.
  - Hang indefinitely or block the host on syscalls.
  - Exploit JIT-generated code (out-of-bounds writes, type confusion,
    deopt corruption).
- A malicious ELF input attempting to crash or corrupt the loader.

Out of scope (v0):

- A malicious host embedder attacking the guest. The embedder is trusted
  to set sensible limits and not pass adversarial config.
- Side-channel attacks (timing, cache, Spectre-class) between guest and
  host. Mitigations are best-effort, not a guarantee.
- Multi-tenant isolation within a single process. Multi-tenancy uses
  multiple processes.

Defenses:

- All guest memory access goes through bounds-and-permission-checked
  helpers. Host pointers never escape to guest code.
- Syscalls are allowlisted; default policy denies. Pointer/length args are
  validated before dereference; strings have hard caps.
- JIT output is W^X. Native blocks have a fixed helper ABI; they cannot
  call arbitrary host functions. Native code is regenerated, not
  user-supplied.
- Resource limits (instructions, memory, fds, syscalls, output, wall
  deadline) are checked on a fast path and enforced.
- `unsafe` is confined to small audited modules (memory views, executable
  memory, host syscalls, JIT emission). Each has a stated invariant set.
- Fuzzing harnesses cover the ELF parser, decoder, predecoder, memory
  syscalls, and the interpreter-vs-reference and JIT-vs-interpreter
  differential.

A separate out-of-process sandbox profile is a v2+ option; it does not
replace in-process defenses, it stacks on top of them.

## Building Blocks

risky is a **composition of swappable components**, not a monolith. Each
component is a Rust trait with one or more shipped implementations. The
runtime is generic over the components so the hot path stays statically
dispatched, but cold boundaries (syscalls, observability) use dynamic
dispatch where convenient.

### Component Inventory

| Component       | Trait                | v0 implementations                         |
| --------------- | -------------------- | ------------------------------------------ |
| Width           | `Xlen`               | `Xlen64`                                   |
| CPU state       | `Cpu<X: Xlen>`       | `Cpu64`                                    |
| Memory backend  | `GuestMemory<X>`     | `ContigArena`, `SparsePages` (M3)          |
| Loader          | `ProgramLoader`      | `Elf64Static`, `RawImage`                  |
| Engine          | `Engine<X, M>`       | `RefInterp`, `FastInterp`, `BaselineJit`  |
| Syscall handler | `SyscallHandler`     | `LinuxLike`, `Deny`                        |
| Limiter         | `Limiter`            | `BlockBudget`, `PerInstr`, `Composite`     |
| Code cache      | `CodeCache`          | `InMemory`, `OnDisk`, `None`               |
| Virtual FS      | `VirtualFs`          | `Empty`, `InMemory`, `RoMount`             |
| Clock           | `Clock`              | `Deterministic`, `Host`                    |
| RNG             | `Random`             | `Seeded`, `Host`                           |
| Observability   | `Tracer`             | `Null`, `Counters`, `Spans`, `Differential`|

### Composition Rules

- **Hot path is monomorphic.** The interpreter and JIT are generic over the
  memory backend and `Xlen`. Dispatch on `GuestMemory` happens once at
  engine instantiation, not per instruction.
- **Cold path may be dynamic.** `SyscallHandler`, `VirtualFs`, `Clock`,
  `Random`, and `Tracer` are accessed via trait objects. They sit behind an
  `ecall` or a once-per-call boundary — virtual dispatch is in the noise.
- **No trait objects in the instruction loop.** `Engine` itself is not a
  trait object during execution; engine selection happens at
  `Runtime::run()` entry and the loop is a concrete function for the chosen
  engine.
- **Default profiles** package common combinations:
  - `Runtime::sandboxed()` — `ContigArena` + `FastInterp` + `Deny` +
    `Deterministic` clock and RNG. Suitable for evaluating untrusted code
    with no I/O.
  - `Runtime::cli()` — `ContigArena` + best available engine + `LinuxLike`
    + host clock/RNG. Suitable for running tools.
  - `Runtime::replay(snapshot)` — sparse pages + deterministic clock/RNG +
    in-memory FS seeded from snapshot.
- **Builder pattern** for ad-hoc composition:
  ```text
  Runtime::builder()
      .memory(ContigArena::new(64 << 20))
      .engine(EnginePolicy::Auto)
      .syscalls(LinuxLike::default().with_writev(true))
      .limits(Limits::default().instructions(1_000_000_000))
      .clock(Clock::deterministic(0))
      .rng(Random::seeded(0))
      .tracer(Tracer::Null)
      .build()?
  ```
- **Crate-per-component** mirrors the trait split. A user who only needs
  `risky-core` and `risky-memory` should not be forced to compile
  `risky-jit` or `risky-syscall`.

### Trait Surface (sketch)

The actual traits live in `risky-core` and re-export as needed. Method
signatures here are illustrative.

```text
trait Xlen {
    type Word: Copy + ...;
    type Addr: Copy + ...;
    const BITS: u32;
}

trait GuestMemory<X: Xlen> {
    fn read<T: Pod>(&self, addr: X::Addr) -> Result<T, MemFault>;
    fn write<T: Pod>(&mut self, addr: X::Addr, val: T) -> Result<(), MemFault>;
    fn read_bytes(&self, addr: X::Addr, len: usize) -> Result<&[u8], MemFault>;
    fn write_bytes(&mut self, addr: X::Addr, src: &[u8]) -> Result<(), MemFault>;
    fn map(&mut self, hint: Option<X::Addr>, len: usize, perm: Perm)
        -> Result<X::Addr, MemFault>;
    fn unmap(&mut self, addr: X::Addr, len: usize) -> Result<(), MemFault>;
    fn protect(&mut self, addr: X::Addr, len: usize, perm: Perm)
        -> Result<(), MemFault>;
    fn snapshot(&self) -> MemSnapshot;
    fn restore(&mut self, snap: &MemSnapshot) -> Result<(), MemFault>;
}

trait Engine<X: Xlen, M: GuestMemory<X>> {
    fn run(
        &mut self,
        cpu: &mut Cpu<X>,
        mem: &mut M,
        sys: &mut dyn SyscallHandler,
        budget: &mut dyn Limiter,
        tracer: &mut dyn Tracer,
    ) -> RunOutcome;
}

trait SyscallHandler {
    fn dispatch(&mut self, ctx: &mut SyscallContext<'_>) -> SyscallResult;
    fn allows(&self, nr: u64) -> bool;
}

trait Limiter {
    fn charge_block(&mut self, ops: u32, cycles: u32) -> ChargeOutcome;
    fn charge_instr(&mut self, cycles: u32) -> ChargeOutcome;
    fn deadline_check(&self) -> DeadlineOutcome;
}

trait CodeCache {
    fn lookup(&self, key: &CacheKey) -> Option<CachedBlock>;
    fn insert(&mut self, key: CacheKey, block: CachedBlock);
    fn invalidate_range(&mut self, lo: u64, hi: u64);
}

trait VirtualFs { /* openat, read, write, stat, close, ... */ }
trait Clock     { /* now() -> nanos, gettime(clock_id) -> Timespec */ }
trait Random    { /* fill(buf) */ }
trait Tracer    { /* events: trap, syscall, block-enter, hot-block, ... */ }
```

### Replacement Examples

- Swap memory backend for a fuzz harness:
  `Runtime::builder().memory(InstrumentedArena::wrap(ContigArena::new(...)))`
- Swap syscalls for a WASI-flavored embedder:
  `.syscalls(WasiLike::new(...))`
- Disable the JIT entirely for portability:
  `.engine(EnginePolicy::FastInterpOnly)`
- Replay a recorded session deterministically:
  `Runtime::replay(snapshot).engine(EnginePolicy::RefInterpOnly)`

### Workspace Layout

```text
crates/
  risky-core/       Xlen, Cpu, decode, internal Op, reference interpreter, traps
  risky-memory/     GuestMemory trait + ContigArena, SparsePages (M3)
  risky-elf/        Elf64Static loader, stack/TLS/auxv setup
  risky-syscall/    SyscallHandler trait + LinuxLike, Deny
  risky-vfs/        VirtualFs trait + Empty, InMemory, RoMount
  risky-runtime/    Runtime, Module, builder, snapshot, limits, cancellation
  risky-jit/        BaselineJit (x86_64 first, AArch64 next)
  risky-trace/      Tracing engine (later)
  risky-obs/        Tracer trait + counters, spans, differential
  risky-cli/        Thin CLI over the embedding API
```

## Rust Architecture Principles

- `unsafe` is allowed only in small audited modules: memory views,
  executable memory, host syscalls, and JIT emission. Each module documents
  its invariants.
- **No trait-object dispatch in the instruction hot path.** Engines are
  generic, not `dyn Engine`.
- Use monomorphized engines per `Xlen`. No runtime `match` on XLEN inside
  instructions.
- `#[inline(always)]` only on small, measured helpers.
- Prefer fixed arrays, compact structs, and `u32` indices over maps in hot
  paths.
- **Library panic policy: `panic = "unwind"`.** Library APIs must return
  structured errors for guest faults; panics indicate host bugs and must
  be unwindable so embedders can recover. The CLI is a separate binary
  crate and may compile with `panic = "abort"` for binary size, but the
  library never depends on abort semantics for correctness.
- Default dependencies small. Optional heavy backends (JIT, Cranelift) are
  feature-gated.

## CPU State

```text
Cpu<X: Xlen> {
    xregs: [X::Word; 32],
    fregs: [F64Bits; 32],   // F/D share the same register file (NaN-boxing for F)
    pc:    X::Addr,
    fcsr:  u32,
    csrs:  CsrFile,         // userspace-visible CSRs only
}
```

v0 ships `Cpu<Xlen64>` only. `Cpu<Xlen128>` is not implemented.

Register rules:

- `x0` is hardwired to zero; writes are dropped at the write helper, not
  zeroed every instruction.
- `pc` advances by 2 for compressed instructions and 4 for normal
  instructions before branch/jump overrides.
- RV64 `*W` operations sign-extend bit 31 into bits 63:32.
- F single-precision results in F registers use NaN-boxing per the F
  extension spec.
- Unsupported or profile-disabled instructions trap precisely.

## ISA Scope

### Required v0

- `RV64I`
- `M` (mul/div)
- `A` (LR/SC, AMO)
- `F` (single-precision FP)
- `D` (double-precision FP)
- `C` (compressed)
- `Zicsr` for userspace counters and compatibility traps
- `Zifencei` (`fence.i`): no-op when writable text is denied; code-cache
  invalidation hook when policy allows self-modifying code

### Later

- `B` bitmanip — likely early in v1; compilers emit it for `-march`
  baselines and it lowers cleanly to host.
- `V` vector — only after scalar engine performance is proven.
- `Ztso` — for workloads expecting stronger ordering.
- Width extension: `Xlen128` profile with `RV128I`/`M`/`A`/`C`. The trait
  hooks exist; no implementation in v0. Revisit when there is real demand.

## Program Loading

v0 loader (`Elf64Static`):

- ELF64 little-endian RISC-V.
- Static executables (including static-PIE).
- Reject dynamic linking initially.
- Validate `e_machine`, class, endianness, load segment bounds, alignment,
  permissions, and overflow.
- Map `PT_LOAD` segments into guest memory with correct permissions.
- Build Linux-style initial stack: argc, argv, envp, auxv, padding, then
  guest stack growth area below.

### TLS / `tp` Setup

- Locate `PT_TLS` if present; allocate the static TLS block in guest
  memory immediately below or adjacent to the stack region (configurable).
- Initialize TLS image: copy the `p_filesz` bytes, zero the remainder up to
  `p_memsz`.
- Set `tp` to the TLS base per the RISC-V ELF psABI (TLS variant I:
  `tp` points to the start of the TLS block; thread pointer offset to TCB
  is negative).
- The runtime does not need a `set_thread_pointer` syscall in single-hart
  mode; binaries set `tp` directly via `mv`/`addi`.

### auxv

Provide at minimum:

| key            | value                                              |
| -------------- | -------------------------------------------------- |
| `AT_PHDR`      | guest address of program headers                    |
| `AT_PHENT`     | program header entry size                           |
| `AT_PHNUM`     | program header count                                |
| `AT_PAGESZ`    | 4096 (or configured page size)                      |
| `AT_BASE`      | 0 (no interpreter)                                  |
| `AT_FLAGS`     | 0                                                   |
| `AT_ENTRY`     | guest entry point                                   |
| `AT_UID/EUID/GID/EGID` | configured ids (default 1000)               |
| `AT_SECURE`    | 0                                                   |
| `AT_RANDOM`    | guest address of 16 RNG-provided bytes              |
| `AT_EXECFN`    | guest address of argv[0] string                     |
| `AT_HWCAP`     | bitset of advertised extensions (IMAFDC)            |
| `AT_HWCAP2`    | 0 unless extensions added                           |
| `AT_PLATFORM`  | "riscv64"                                           |
| `AT_NULL`      | terminator                                          |

`AT_SYSINFO_EHDR` is omitted in v0; see [vDSO](#vdso).

## Internal Code Format

Decode once; execute compact ops. Predecoded ops live in arrays per basic
block, not as a flat stream with a `next` field.

```text
struct Op {
    opcode: u16,     //  2  — internal op, not RISC-V encoding
    rd:     u8,      //  1
    rs1:    u8,      //  1
    rs2:    u8,      //  1
    rs3:    u8,      //  1  — F extension fused-multiply
    flags:  u16,     //  2  — orig_len, aq/rl, branch hint, etc.
    imm:    i32,     //  4  — common case; full i64 via side table
}                    // = 12 bytes; aligned to 16
```

- Target: **16 bytes per op**, honestly. Counts: 12 packed bytes, 4 bytes
  alignment slack. The `next: u32` field from v0 is gone — straight-line
  execution uses array indexing; branch targets are resolved through the
  basic-block table.
- Immediates wider than `i32` (notably 64-bit `LD`-form addresses
  materialized across `AUIPC+ADDI` fusion) use a side table indexed by
  `imm`. Side tables are pooled per module.
- Branch targets are stored as **(block\_index, op\_offset)** pairs in a
  separate block table, not per op.
- A basic block carries: start op index, end op index, original guest PC
  range, charged cycle cost, fall-through target, and flags.
- `C` instructions decode into canonical ops with `orig_len = 2` preserved
  in `flags` for trap/debug PC reconstruction.

**Op stream footprint.** 12-byte packed ops × N RV64 instructions ≈ 1.5×
the raw `.text` for non-RVC code, ~3× for RVC-dense code. For a 100 KB
program this is roughly 200–300 KB of op stream — fits comfortably in L2,
exceeds typical L1. We pay decode cost once and L1 pressure perpetually;
the trade-off is that block-level dispatch and predecoded immediates win
back much more than the extra fetch bandwidth. This is measured, not
assumed: the benchmark suite must include `instructions-per-byte` and
i-cache miss rate for representative blocks.

## C Extension Strategy

Required. Decode strategy:

- Fetch 16 bits.
- If low two bits are not `0b11`, decode as compressed.
- Else fetch the full 32-bit instruction.
- Decompress to canonical internal ops with `orig_len = 2` recorded.
- `IALIGN = 16`.

Run-time dispatch never branches through a decompressor; that work
happened at predecode.

## A Extension Strategy

Required. v0 is single-hart, so the semantics are simpler than the spec's
multi-hart RVWMO general case but we encode them precisely so multi-hart
is a clean extension.

### Single-hart semantics

- AMOs are atomic with respect to the runtime; one guest hart executes at
  a time.
- LR records a reservation `{ addr, size, valid: bool }`.
- SC to the same address with a still-valid reservation succeeds; SC
  succeeds because no other hart exists, and within a single hart the
  reservation can only be invalidated by an intervening store to the
  reservation range (which the predecoder marks).
- Reservation invalidates on: any guest write to the reservation range
  from this hart, any AMO, any syscall, any trap, or any unrelated SC.
- `aq`/`rl` bits are encoded in op `flags`. In single-hart mode they act
  as compiler barriers around host-visible memory and syscalls.
- Misaligned atomics trap.

### Progress guarantee

risky guarantees the RISC-V spec's **constrained LR/SC sequence** property:
any LR/SC sequence that fits the spec's constrained form (no more than 16
instructions, no loads/stores other than the LR/SC pair, no taken
backward branches, etc.) will eventually succeed. In single-hart mode this
is trivially true because we do not artificially invalidate reservations
inside a constrained sequence.

Unconstrained sequences may live-lock; that is the spec's behavior, not a
risky-specific defect, but it is documented under the risky VM version.

### Multi-hart later

- Reservation table keyed by hart with generation counters.
- Host atomics for aligned word/doubleword AMOs when the backend exposes
  aligned host storage.
- Striped per-page locks for portable correctness.
- RVWMO first; optional `Ztso` later.

## Memory Architecture

The memory backend is a swappable component. v0 ships **`ContigArena`**.
v0 syscalls that require sparse address-space behavior (`mmap` at an
arbitrary high address) are implemented by the **carved-from-arena**
strategy described below. **`SparsePages`** lands in M3 for embedders that
need true Linux-like sparse `mmap`.

### `ContigArena`

Best for speed, small programs, and most v0 use cases.

- Single `Vec<u8>` or `mmap` allocation sized to the configured memory
  limit.
- Segment permission metadata in a separate sorted vector keyed by start
  address.
- Null guard region at low addresses.
- Optional host guard pages before and after the arena.
- Hot read/write helpers inline the common bounds-and-permission check.
- `mmap` requests are satisfied by carving from a high-address region of
  the arena (a bump allocator with free-list). The guest sees realistic
  addresses; the host backs them with offsets into the same `Vec`.
- `munmap`/`mprotect` update the permission table; `munmap` returns the
  range to the free-list.

This means v0 supports `mmap` without sparse paging by giving up the
ability to honor arbitrary guest-chosen target addresses. `MAP_FIXED` at
an address outside the arena returns `-ENOMEM`. For static-linked programs
calling `mmap(NULL, ...)`, this is sufficient.

### `SparsePages` (M3)

Best for Linux-like `mmap` at large guest addresses, snapshots, and
copy-on-write.

- 4 KiB guest pages.
- Page table indexed by guest page number, sparse hash or radix tree.
- Per-page permissions, dirty bit, generation, and optional shared
  backing.
- Last-read, last-write, last-exec page caches in the interpreter.
- Shared immutable text/data pages across instances.

### Memory safety rules

- Guest address is never equal to host pointer.
- All guest memory access goes through typed helpers.
- Syscall buffer views are bounded and lifetime-tied to the runtime
  borrow.
- Host slices never outlive the syscall or call frame that created them.
- Text is non-writable by default.
- Writable pages are non-executable by default.
- `fence.i` is a no-op when writable text is denied (the default). When
  the policy `allow_writable_text` is enabled, `fence.i` invalidates
  decoded/JIT code for the modified range.

### Fast memory in the interpreter

Local caches across the run loop:

```text
FetchPage { guest_page, host_ptr, end_pc }
ReadPage  { guest_page, host_ptr, perm_gen }
WritePage { guest_page, host_ptr, perm_gen }
```

Fast path: same page, naturally aligned, permission generation unchanged,
access does not cross page boundary. Slow path: bounds, permission, page
allocation, traps, dirty tracking, cross-page access.

## Syscall Architecture

The syscall handler is a swappable component (`SyscallHandler`). v0 ships
`LinuxLike` and `Deny`.

### v0 syscall set (`LinuxLike`)

Process / exit:

- `exit`, `exit_group`
- `set_tid_address` — returns a stub tid
- `set_robust_list` — accepts, no-op
- `rseq` — returns `-ENOSYS` so libc falls back cleanly
- `prlimit64` — read-only against configured limits

I/O:

- `read`, `write`, `writev`, `readv`
- `openat`, `close`, `lseek`
- `fstat`, `newfstatat`, `statx`
- `ioctl` — minimum: `TCGETS` to support glibc/musl isatty(); all others
  `-ENOTTY` or `-EINVAL` depending on guest expectations
- `getdents64` — for `RoMount`

Memory:

- `brk`
- `mmap`, `munmap`, `mprotect`
- `madvise` — accept-and-ignore for `MADV_DONTNEED`, `MADV_FREE`,
  `MADV_NORMAL`; reject others

Signals (stubbed for libc startup; see [Signals](#signals)):

- `rt_sigaction` — accept and store, never deliver
- `rt_sigprocmask` — accept and store
- `sigaltstack` — accept and store

Time / random / identity:

- `clock_gettime`, `clock_getres`
- `gettimeofday`
- `getrandom`
- `getpid`, `gettid`
- `getuid`, `geteuid`, `getgid`, `getegid`
- `uname`

Threading primitives used by libc startup even single-threaded:

- `futex` — `FUTEX_WAIT`/`FUTEX_WAKE` against a guest-memory hash table.
  In single-hart mode, a `FUTEX_WAIT` with a non-matching value returns
  immediately; a matching value with no other hart to wake is treated as
  a guest livelock and returns `-EAGAIN` after a configurable spin
  threshold.

Unknown syscall behavior is configurable:

- `default`: log and return `-ENOSYS`.
- `strict`: trap to host with `UnknownSyscall(nr)`.
- `permissive`: return `0` (use only for compatibility experiments).

### Rules

- Guest fds map to runtime-owned virtual handles managed by `VirtualFs`.
- No ambient host fd inheritance.
- No host filesystem passthrough by default.
- No network by default.
- All pointers and lengths validated before use; strings have hard caps.
- `write`/`writev` gather guest slices without copying when contiguous.
- Blocking host operations integrate with deadline/cancellation.

### Implementation

- Static syscall table indexed by number for the hot Linux numbers; cold
  numbers fall through to a `match`.
- No boxed trait objects in the syscall dispatch fast path — the
  `LinuxLike` handler is concrete; extensibility is achieved via embedder
  hooks called from the unknown-syscall path or via composition (wrap
  `LinuxLike` in a custom `SyscallHandler` that intercepts specific
  numbers).

## Signals

v0 does not deliver signals to the guest.

- `rt_sigaction` / `rt_sigprocmask` / `sigaltstack` accept and store
  guest signal state so libc startup succeeds, but the runtime never
  raises a signal handler.
- Guest faults (illegal instruction, memory permission violation, divide
  semantics, etc.) become **host-visible traps** that terminate the run
  with a structured `TrapReason`.
- If an embedder needs signal-like behavior (timer ticks, async
  interrupts), it uses the cooperative yield API (see
  [Embedding API](#embedding-api)).

This is documented; no synthetic SIGSEGV. It is simpler, safer, and
matches what most sandbox embedders want.

## vDSO

v0 does not map a vDSO into the guest.

- `AT_SYSINFO_EHDR` is omitted from auxv.
- musl falls back to syscalls for `clock_gettime` and friends; glibc does
  the same when no vDSO is advertised.
- The syscall fallback path is fast enough for v0 because we control the
  syscall implementation.

A future synthetic vDSO is an extension point: provide a small ELF blob
mapped at a high guest address, with handcrafted `clock_gettime` and
`getcpu` implementations that read host-shared pages. This is M5+
optional work.

## Execution Engines

### Engine 0: Reference Interpreter (`RefInterp`)

- Correctness, fuzzing, debugging, cross-platform fallback.
- Executes predecoded ops.
- `x0` is enforced via the write helper, not zeroed every instruction.
- Maintains precise trap state.
- Instruction counter increments per retired guest instruction.
- No heap allocation in the run loop.

### Engine 1: Fast Predecoded Interpreter (`FastInterp`)

- High speed without JIT; baseline for all hosts.
- Basic-block loop with block-level budget checks.
- Branch targets resolved through the block table.
- `C` already decompressed; fused ops first-class.
- Hot memory helpers inline `ContigArena` and page-cache paths.
- Cold traps and rare instructions marked `#[cold]`.

**Dispatch default**: large `match` on `opcode`, with the hot 30-or-so
opcodes lifted to a separate inner `match` and the cold tail behind
`#[cold]`. This is the v0 choice. We will benchmark a function-pointer
table and codegen-generated handlers; the benchmark gate to switch is
**≥5% steady-state speedup on the tight-loop and branch-heavy
benchmarks** with no regression on one-shot startup. If no alternative
clears that gate, the `match` stays.

### Engine 2: Single-Pass Baseline Compiler (`BaselineJit`)

- The "blazingly fast" engine.
- Direct native emission from the `Op` stream; no general IR.
- Minimal register allocation.
- Hot guest registers mapped to host registers where possible.
- Guest memory base pinned in a host register.
- Calls out to Rust helpers for syscalls, traps, slow memory, division
  edge cases, and rare ops.
- Emits metadata mapping native offsets to guest PCs for precise traps.
- W^X executable memory.
- Macro-op fusion applied during predecode, never across basic-block
  boundaries (see [Fusion safety](#fusion-safety)).

Host order:

1. **x86\_64** first.
2. **AArch64** second — before any tracing/optimizing work. macOS-on-ARM
   and Linux-on-ARM are first-class hosts.
3. **RISC-V host** later.

Rust implementation:

- Start with a small owned emitter for the x86\_64 subset we need.
- Evaluate `iced-x86` or `dynasmrt` only if they reduce risk without
  startup-time cost.
- **Cranelift positioning**: Cranelift remains optional. It is the right
  answer if and only if the cost of writing a second baseline emitter
  (AArch64) exceeds the IR-construction cost of Cranelift. If AArch64
  ships on schedule with the owned emitter, Cranelift is not needed; if
  the AArch64 backend slips, Cranelift becomes the fallback for non-x86
  hosts.

### Engine 3: Tracing Compiler (`TracingJit`, M7)

- Peak speed for hot loops and function-heavy code.
- Interpreter records hot blocks and branch directions.
- Trace follows likely branches, calls, returns.
- Indirect branches use inline caches.
- Branch-tail exits relink once targets compile.
- Deoptimization metadata restores precise guest state on trap.

### Fusion safety

Macro-op fusion happens **only within a basic block**. A basic block ends
at any control-transfer instruction (branch, jump, jalr, ecall, ebreak,
trap-capable). Any guest PC reachable via an inbound branch target
**starts a basic block**, so a fused pair cannot be entered in the middle
by a branch — the second instruction of the pair would be a block entry,
splitting the block before fusion is even considered.

Predecode constructs the basic-block table first (CFG analysis from the
known entry point + branch targets, conservatively closed under
discovered jumps), then runs the fusion pass within each block.

Fusion candidates:

- `AUIPC + JALR` (call/jump target materialization)
- `AUIPC + ADDI` (PC-relative address)
- `LUI + ADDI` (constant materialization)
- `SLLI + SRLI` (zero-extension idioms)
- `SLLI + SRAI` (sign-extension idioms)
- rotate idioms
- compare-and-branch
- load/store with address materialization
- LR/SC loops matching known compiler atomics

## Native Code Safety

- W^X by default. Separate writable and executable mappings where the OS
  requires it (macOS).
- Instruction-cache flush on non-x86 hosts.
- Code cache invalidation on any write to executable guest memory when
  policy allows self-modifying code.
- Native code can only enter runtime helpers through a fixed ABI.
- Helpers validate the instance pointer, memory generation, and trap
  state on entry.
- Every native block has unwind/trap metadata mapping native PC to guest
  PC.
- JIT is feature-gated until fuzzing and differential tests are strong.

## Determinism

Default mode is deterministic:

- Synthetic coarse time from the `Deterministic` `Clock`.
- Seeded deterministic randomness from the `Seeded` `Random`.
- Stable initial stack layout.
- Stable virtual fd numbering.
- No ambient filesystem.
- No network.
- Stable errno behavior.

Host time, host random, filesystem mounts, and networking are explicit
opt-ins via the builder.

**Versioning scope.** risky is **not** a consensus-grade VM. The version
discipline exists so embedders can pin behavior across upgrades and so
the test corpus can target a specific semantic version. We do not promise
bit-identical output across hosts with the same version (that requires
strict FP determinism, which we do not pay for in v0 — F/D follow IEEE
754 with default rounding, but transcendentals are not specified).
Embedders needing consensus determinism should pin a profile that
disables FP transcendentals and uses only the reference interpreter.

## Resource Limits

Per-run budgets:

- Instruction count.
- Memory bytes.
- Stack bytes.
- Syscall count.
- Guest fd count.
- Output bytes.
- Optional wall-clock deadline.
- Optional gas model.

### Block-level charging — honest version

The v0 doc claimed a fast path "when no trapping instruction is inside
the block." This excludes nearly every block (most blocks contain a load
or store). The real v0 design:

- **Charge the full block cost up-front** at block entry. The block table
  stores a pre-computed cycle cost per block.
- If a trap occurs mid-block, the runtime **does not refund** — the
  budget is slightly over-counted in the trap case. This is acceptable
  for limit enforcement; budgets are upper bounds, not exact accounting.
- Wall-clock deadline is checked at block entry, not per instruction.
- Per-instruction accounting remains available under `EnginePolicy::Trace`
  for debugging and for embedders that require exact counts.

This makes the fast path actually fast and the limit semantics
predictable.

## Snapshot / Reset

Snapshot/reset is a first-class feature, not a bullet in a milestone.

### Model

A `Module` is immutable: parsed ELF, predecoded ops, basic-block table,
code cache. A `Runtime` (instance) holds the mutable state: CPU,
`GuestMemory`, syscall handler state, fd table, limiter state.

### Snapshot

`Runtime::snapshot() -> Snapshot` captures:

- CPU registers and PC.
- Memory contents (delegated to `GuestMemory::snapshot`).
- Open fd table from `VirtualFs`.
- Limiter state.
- RNG/clock state.

Memory snapshot strategy by backend:

- **`ContigArena`**: copy the arena bytes plus the permission table.
  Cheap for small instances; O(arena size) for large.
- **`SparsePages`**: dirty-page COW. The snapshot retains a reference to
  the original page set; reset restores by reverting dirty pages to the
  parent. This is the cheap path that makes serverless-style "reset to
  module-initial-state" sub-millisecond for typical programs.

### Reset

`Runtime::reset(&Snapshot)` restores state. JIT code cache lives at the
**`Module`** level and survives reset — code is a pure function of the
module bytes and ISA profile, not of instance state. Native trap metadata
and deopt tables are likewise module-scoped.

### Fork-style instantiation

`Module::instantiate_from(&Snapshot)` produces a fresh `Runtime` already
positioned at the snapshot state. This is the path embedders use for
"call this function many times with fresh memory" workloads:

1. Snapshot once after libc startup completes.
2. For each call: `instantiate_from(&snap)`, set argv/argv-equivalent,
   run.

With `SparsePages`, instantiation cost is dominated by allocating the
page table head plus a handful of writable pages; the read-only text and
data stay shared.

## Embedding API

```text
Module::from_elf(bytes, ModuleConfig) -> Result<Module>
Module::instantiate(&RuntimeConfig) -> Result<Runtime>
Module::instantiate_from(&Snapshot, &RuntimeConfig) -> Result<Runtime>

Runtime::set_argv(&[&[u8]])
Runtime::set_env(&[(&[u8], &[u8])])
Runtime::set_stdin(impl Read)
Runtime::mount_virtual_fs(impl VirtualFs)

Runtime::run() -> RunOutcome
Runtime::run_with_cancel(&CancelToken) -> RunOutcome
Runtime::run_yielding(YieldPolicy) -> YieldedRuntime
Runtime::call(symbol_or_addr, &[Value]) -> Result<CallResult>

Runtime::snapshot() -> Snapshot
Runtime::reset(&Snapshot) -> Result<()>
```

### Cancellation and cooperative yield

- `CancelToken` is a cheap shared atomic flag. The engine checks it at
  block boundaries (same place the wall-clock deadline is checked). On
  cancellation, the engine returns a `RunOutcome::Cancelled` with full
  CPU state intact so the runtime can be resumed or inspected.
- `YieldPolicy` lets the engine return periodically:
  - `YieldPolicy::EveryNBlocks(n)`
  - `YieldPolicy::EveryNInstructions(n)` (slower; debug/trace path)
  - `YieldPolicy::EveryWallNs(ns)`
- `run_yielding` returns a `YieldedRuntime` that holds borrowed mutable
  state and exposes `resume()`. This supports cooperative scheduling
  without taking on a full async runtime dependency.

Async integration is left to the embedder: wrap `run_with_cancel` in
`tokio::task::spawn_blocking` or equivalent. risky does not impose a
runtime.

### Configs

```text
ModuleConfig {
    isa_profile: Rv64imafdc,
    engine_policy: Interp | FastInterp | BaselineJit | Auto,
    allow_writable_text: bool,
    fusion: FusionPolicy,
}

RuntimeConfig {
    memory_limit: usize,
    stack_size: usize,
    instruction_limit: u64,
    syscall_policy: Box<dyn SyscallHandler>,
    clock: Box<dyn Clock>,
    rng: Box<dyn Random>,
    vfs: Box<dyn VirtualFs>,
    deadline: Option<Duration>,
    cancellation: Option<CancelToken>,
    tracer: Box<dyn Tracer>,
}
```

Safe defaults must be short to express:
`RuntimeConfig::sandboxed()`, `::cli()`, `::replay()`.

## Code Cache

`CodeCache` is a swappable component. The default `InMemory` cache is per
process; `OnDisk` is M5+.

Cache key — full version:

```text
struct CacheKey {
    module_hash:     [u8; 32],   // blake3 of ELF bytes
    vm_version:      u32,         // risky semantic version
    isa_profile:     IsaProfile,
    risky_build_id:  [u8; 16],    // risky crate version + build hash
    host_arch:       HostArch,    // x86_64, aarch64, ...
    host_cpu_caps:   CpuCapBits,  // AVX2/BMI2/NEON/etc. relevant to codegen
    host_os:         HostOs,      // page-size, executable-mapping rules
    rustc_version:   [u8; 16],    // for ABI-affecting changes
    compiler_flags:  CompilerFlagsHash,
}
```

`OnDisk` cache stores entries under a content-addressed path so two
different host configs cannot collide.

## CLI

```sh
risky run program.riscv64 [-- arg ...]
```

Flags:

- `--engine interp|fast|jit|auto`
- `--isa rv64imafdc`
- `--mem <bytes>`
- `--stack <bytes>`
- `--instructions <n>`
- `--deadline <duration>`
- `--stdin <path>`
- `--mount-ro <guest=host>`
- `--trace`
- `--dump-regs-on-trap`
- `--syscall-trace`
- `--deterministic-seed <u64>`
- `--snapshot <path>` / `--restore <path>`

CLI is a thin wrapper over the embedding API. CLI binary may be built
with `panic = "abort"`; the library is not.

## Observability

Always cheap:

- Exit/trap reason.
- Instruction count.
- Syscall count.
- Peak heap/stack where cheap.
- Engine used.

Opt-in (`Tracer` configured):

- Per-op histogram.
- Per-basic-block heat map.
- Syscall trace.
- Disassembly around trap PC.
- Native code dump for JIT debugging.
- Differential trace against the reference interpreter.

## Performance Targets

These are **gating numbers** for shipping each milestone. Measured on a
single CI host class (x86\_64 modern desktop class, to be pinned). Targets
are upper bounds; faster is fine.

| Metric                                  | M1     | M2 (FastInterp) | M5 (BaselineJit) |
| --------------------------------------- | ------ | --------------- | ----------------- |
| Hello-world one-shot wall time          | ≤ 5 ms | ≤ 2 ms          | ≤ 1 ms            |
| Tight integer loop (1e8 iters)          |  ≤ 5 s | ≤ 1.5 s         | ≤ 200 ms          |
| Branch-heavy loop (1e8 iters)           | ≤ 8 s  | ≤ 3 s           | ≤ 400 ms          |
| `memcpy` 1 MiB                          | ≤ 20 ms| ≤ 5 ms          | ≤ 500 µs          |
| Syscall `write` 1-byte (1e6 calls)      | ≤ 2 s  | ≤ 800 ms        | ≤ 200 ms          |
| Module load + predecode (1 MiB program) | ≤ 50 ms| ≤ 30 ms         | ≤ 30 ms           |
| Instance creation from snapshot         | n/a    | ≤ 500 µs        | ≤ 200 µs          |
| Baseline compile, per KiB of `.text`    | n/a    | n/a             | ≤ 200 µs          |

Compilation time, execution time, and end-to-end time are reported
separately in the benchmark suite.

## Testing

### Correctness

- Decode tests for all `I`, `M`, `A`, `F`, `D`, and `C` instructions.
- RVC decompression / canonical-op tests.
- RV64 `*W` sign-extension tests.
- F/D round-trip tests (IEEE 754 default rounding; exceptions in `fcsr`).
- Atomic LR/SC and AMO tests, including reservation invalidation cases.
- Memory permission, bounds, overflow, and cross-page tests.
- Syscall ABI tests, including TLS/auxv setup against musl-static
  hello-world.
- ELF loader tests including malformed inputs.

### Differential

- Compare scalar instruction behavior against Spike and QEMU
  user-mode. **No code is taken from QEMU; only outputs are compared.**
- Compare against libriscv/ckb-vm for `C` and `A` fixtures, with the
  same no-code-import rule (license posture).
- FastInterp and JIT differentially against RefInterp on every test.

### Fuzzing

- ELF parser.
- Decoder.
- Op predecoder and fuser.
- Memory pointer/length syscalls.
- Interpreter vs reference.
- JIT vs interpreter, once JIT exists.

### Performance

The benchmark suite drives the [Performance Targets](#performance-targets)
table. CI reports compile time, execution time, and end-to-end time
separately.

### Go/no-go Criteria Per Milestone

| Milestone | Go criteria                                                                                                                       |
| --------- | --------------------------------------------------------------------------------------------------------------------------------- |
| M0        | 100% pass on `riscv-tests/isa/rv64ui-p-*`; ELF load + `exit` work end-to-end.                                                     |
| M1        | 100% pass on `riscv-tests/isa/rv64u{i,m,a,f,d,c}-p-*`; static musl `hello-world` and a small malloc-heavy program run to exit.    |
| M2        | M1 corpus passes on `FastInterp` with bit-identical results to `RefInterp`; performance table M2 column met on CI host.           |
| M3        | Fuzzing harnesses run continuously; sparse-pages backend passes the M1 corpus; security policy doc reviewed.                      |
| M4        | Snapshot/reset round-trips identity for the M1 corpus; instance-from-snapshot benchmark meets target.                             |
| M5        | x86\_64 baseline JIT passes M1 corpus differentially vs `FastInterp`; performance table M5 column met on x86\_64 CI host.          |
| M6        | AArch64 baseline JIT reaches parity with x86\_64 backend on the same corpus and benchmark set.                                    |
| M7        | Tracing engine improves on baseline JIT by ≥30% on the branch-heavy and function-heavy benchmarks; no regressions on others.      |

## Milestones

### M0 — Skeleton with correct core

- Workspace scaffold per [Building Blocks](#building-blocks).
- `Xlen64`, `Cpu64`, `RefInterp` for RV64I.
- `ContigArena`.
- `Elf64Static` loader with stack and minimal auxv.
- `exit` syscall.
- `riscv-tests/isa/rv64ui-p-*` passes.

### M1 — Required ISA baseline

- RV64IMAFDC coverage in `RefInterp`.
- `A` with documented progress guarantee.
- RVC decode to canonical ops.
- TLS / `tp` setup; full auxv.
- v0 syscall set (`LinuxLike`) including `futex`, signal stubs,
  `openat`/`close`/`lseek`, `ioctl`/`TCGETS`.
- Structured traps and limits.
- Static musl hello-world and a malloc-heavy program run.

### M2 — Fast predecoded interpreter

- Compact `Op` stream (12 packed / 16 aligned bytes).
- Basic-block table with charged cycle cost.
- Branch targets via block table.
- `C` already decompressed; first macro-op fusions inside blocks.
- Page-local fetch/read/write caches.
- Block-level charging; cancellation token + yield policy.
- Benchmark suite hits M2 column of the performance table.

### M3 — Strong userspace sandbox

- `SparsePages` backend.
- `VirtualFs::RoMount` and in-memory FS.
- Fuzzing harnesses for ELF, decoder, predecoder, memory syscalls.
- Differential test runner.
- Threat-model-driven security policy doc.

### M4 — Multi-instance runtime

- `Module` reuse across runtimes.
- Shared immutable text/data on `SparsePages`.
- `Snapshot` / `reset` / `instantiate_from`.
- Embedding `call` API.
- `InMemory` code cache.

### M5 — Baseline JIT (x86\_64)

- Single-pass compiler.
- W^X code memory; native trap metadata; runtime helper ABI.
- `OnDisk` code cache option.
- Interpreter/JIT differential tests.
- Performance table M5 column met.

### M6 — Baseline JIT (AArch64)

- AArch64 backend reaches parity with x86\_64.
- macOS executable-mapping path validated.

### M7 — Tracing engine

- Hot block counters.
- Trace recorder.
- Block linking.
- Inline caches for indirect branches.
- More macro-op fusion; lazy sign-extension experiments.

### Long-term — Full system

Out of scope for this doc. Reuses decoder, instruction semantics, memory
primitives, and observability, but does not force devices or privileged
behavior into the userspace sandbox.

## License & Ecosystem

risky is licensed MIT OR Apache-2.0.

**No GPL contamination.** This is non-negotiable:

- No code, decode tables, instruction tables, test vectors, or
  binary-translation snippets may be copied from GPL projects (QEMU,
  certain libriscv variants, GPL forks of Spike). Differential testing
  against these projects compares **outputs only**; no source is
  borrowed.
- New contributions must be developer-certified-origin-style attestable
  to be original or to come from a compatibly-licensed source.
- All Rust dependencies must be MIT, Apache-2.0, BSD, ISC, MPL-2.0, or
  Unlicense. CI enforces this via `cargo deny`.
- Test fixtures generated by GPL toolchains (e.g., GCC-built binaries
  used as inputs) are inputs, not derived works; this is the standard
  understanding but documented explicitly to avoid ambiguity.

## Design Decisions

- Rust implementation.
- v0 ISA = `RV64IMAFDC`. `A`, `C`, `F`, `D` are not optional.
- RV128 is dropped from v0; the `Xlen` abstraction is preserved as the
  extension hook.
- Decode once; execute compact internal ops; 16-byte aligned, 12-byte
  packed; no `next` field; targets in block table.
- Keep a reference interpreter forever.
- Build a fast interpreter before JIT.
- Build a direct baseline compiler before a general optimizing compiler.
- AArch64 baseline ships before tracing.
- Use Cranelift only if AArch64 backend slips.
- Default syscall policy is deny; `LinuxLike` is the v0 implementation.
- Default runtime is deterministic; not consensus-grade.
- v0 does not deliver signals; faults are host-visible traps.
- v0 does not map a vDSO.
- Memory is a swappable backend; `ContigArena` is the v0 default and
  supports `mmap` via carved arena regions.
- Snapshot/reset is a designed feature, not a bullet.
- Library is `panic = "unwind"`; CLI binary may be `panic = "abort"`.
- License is MIT OR Apache-2.0; no GPL borrowing.
- Full-system execution stays long-term and separate.

## Sources

- [RISC-V Unprivileged ISA 20260120](https://docs.riscv.org/reference/isa/unpriv/unpriv-index.html)
- [RISC-V Unprivileged ISA PDF](https://docs.riscv.org/reference/isa/_attachments/riscv-unprivileged.pdf)
- [RISC-V C Extension](https://docs.riscv.org/reference/isa/unpriv/c-st-ext.html)
- [RISC-V A Extension](https://docs.riscv.org/reference/isa/v20240411/unpriv/a-st-ext.html)
- [RISC-V RVWMO Memory Model](https://docs.riscv.org/reference/isa/unpriv/rvwmo.html)
- [RISC-V ELF psABI](https://github.com/riscv-non-isa/riscv-elf-psabi-doc)
- [libriscv](https://github.com/libriscv/libriscv)
- [PolkaVM](https://github.com/paritytech/polkavm)
- [ckb-vm](https://github.com/nervosnetwork/ckb-vm)
- [RVVM](https://github.com/LekKit/RVVM)
- [rv8 CARRV 2017 paper](https://carrv.github.io/2017/papers/clark-rv8-carrv2017.pdf)
- [Cranelift](https://cranelift.dev/)
- [Wasmtime fast compilation and Winch](https://docs.wasmtime.dev/examples-fast-compilation.html)
