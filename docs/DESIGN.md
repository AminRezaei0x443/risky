# risky Design

`risky` is a Rust RISC-V userspace sandbox and extremely fast executor. The
near-term target is simple userspace programs with syscall support. The long-term
target can include full-system execution, but that must not leak complexity into
the userspace runtime.

The design goal is aggressive: very low startup latency, very low per-instance
memory, and a fast path that can evolve from a predecoded interpreter into a
single-pass native compiler and then a tracing/optimizing engine.

## Product Shape

`risky` starts as a userspace runtime:

- Load static RISC-V ELF programs.
- Build a compact guest address space with text, data, heap, stack, argv, envp,
  auxv, and virtual file descriptors.
- Execute `RV64IMAC` plus userspace `Zicsr`/counter behavior as needed.
- Include the `C` compressed extension and `A` atomic extension from the start.
- Build the CPU core so `RV128` support is present early, but versioned as an
  experimental `risky-rv128` profile because current ratified RISC-V manuals no
  longer include RV128I normative text.
- Route `ecall` through a deny-by-default syscall table.
- Enforce instruction, memory, syscall, fd, output, and deadline limits.
- Expose both a CLI and an embedding API.

The runtime should be useful as a library even if no full-system emulator is ever
built.

## Hard Requirements

- Implementation language: Rust.
- v0 ISA target: `RV64IMAC`.
- Required extension: `C`, because modern toolchains commonly emit compressed
  instructions and RVC improves I-cache behavior.
- Required extension: `A`, because libc and Rust atomic code paths can require
  LR/SC or AMO behavior even for simple programs.
- Required architecture hook: `RV128` register/ALU/memory-address machinery must
  be designed in from the beginning, not added as a later refactor.
- First execution mode: predecoded Rust interpreter.
- First performance milestone: hot-loop performance measured before adding JIT.
- First syscall model: Linux-like userspace syscalls, allowlisted.
- First safety model: in-process sandbox with Rust bounds checks and explicit
  unsafe boundaries; optional stronger out-of-process isolation later.

## Important Spec Reality

The latest RISC-V official unprivileged ISA release is `20260120`. It lists
RV32I, RV32E/RV64E, and RV64I base chapters, but no RV128I chapter. The latest
PDF also notes that unratified material, including the RV128I sketch, was
removed. Older official material, such as the 20191213 unprivileged manual,
listed `RV128I 1.7` as Draft.

Decision:

- `RV64IMAC` is the standards-facing target.
- `RV128` is an experimental risky profile, useful for research, future-proofing,
  and workloads that want 128-bit integer/address semantics.
- `RV128` behavior must be versioned under `risky-rv128-v0` and tested against
  our own fixtures plus prior-art behavior, not represented as a ratified Linux
  ABI.
- A standard Linux RV128 userspace ABI should not be promised until the upstream
  ISA/toolchain ecosystem stabilizes around one.

## Prior-Art Evaluation

This pass looked past README-level claims and into the core execution and memory
designs in `.local/`.

### libriscv

Useful decisions:

- Separates decoded execute segments from guest memory.
- Uses compact decoder entries and can run switch, threaded dispatch, bytecode,
  and binary-translated paths.
- Has a very hot flat-memory fast path before falling back to paged memory.
- Provides syscall helpers that expose bounded guest buffers and avoid accidental
  host pointer trust.
- Already carries RV128 instruction files and 128-bit AMO-style code paths.
- Treats low-latency embedding as a first-class performance target.

Takeaways for risky:

- Build a predecoded code segment, not a decode-every-instruction loop.
- Keep the interpreter as the conformance oracle even after JIT exists.
- Keep guest memory helpers ergonomic so syscall handlers do not become the
  sandbox escape surface.
- Use shared immutable code/data templates for fast instance creation.

Things not to copy directly:

- Invoking a C compiler for first-run binary translation has high startup cost.
- Production sandboxing should not rely on dynamically loaded translated code
  until the generated-code verifier and W^X story are solid.

### PolkaVM

Useful decisions:

- User-level VM, no full-system scope.
- Single-pass native recompiler with strong focus on compile latency.
- Separate sandbox abstraction: generic in-process style versus Linux process
  isolation.
- Program format designed for fast visitation and compact metadata.
- Benchmarks split compilation time, execution time, and one-shot time.

Takeaways for risky:

- The fastest mature shape is a direct baseline compiler, not an optimizing
  compiler first.
- Compilation time must be benchmarked as a first-class metric.
- Avoid large virtual-address reservations by default, but allow a guarded fast
  memory mode where it wins.
- Keep module instantiation cheaper than recompilation when serving many calls.

Things not to copy directly:

- PolkaVM intentionally does not support full 32-register RISC-V. risky does.
- Its custom reduced VM format is not the same product as "run RISC-V Linux
  userspace ELF".

### ckb-vm

Useful decisions:

- Rust implementation with a production assembly execution mode.
- Versioned VM semantics for consensus stability.
- Instruction cache for decoded instructions.
- Explicit cycle accounting.
- RVC factory maps compressed instructions into canonical operations.
- W^X memory model and dirty-page tracking.

Takeaways for risky:

- Version semantics from day one.
- C should be decoded once into canonical internal ops.
- A pure Rust interpreter is valuable for portability and tests, but not enough
  for the final speed goal.
- Keep cycle/gas accounting cheap and block-based where possible.

Things not to copy directly:

- The Rust interpreter step loop is too conservative for risky's peak
  performance target.
- Assembly interpreter maintenance is harder than a Rust-owned baseline compiler
  once we target multiple hosts.

### RVVM

Useful decisions:

- Keeps a TLB-like direct instruction-fetch pointer in local variables across the
  interpreter loop.
- Uses fast inline memory translation with slow MMU fallback.
- Integrates tracing JIT into the interpreter: the interpreter both executes and
  records hot traces.
- Tracks dirty JIT pages and handles instruction-cache flushing/W^X concerns.
- Has x86_64, AArch64, and RISC-V JIT backends.

Takeaways for risky:

- The interpreter should maintain page-local fetch and memory caches.
- JIT invalidation and dirty-code tracking must be designed before JIT lands.
- A trace compiler can come after a baseline compiler and reuse interpreter
  observations.

Things not to copy directly:

- Full-system machinery, devices, interrupts, and privileged state are outside
  risky v0.

### rv8

Useful decisions:

- Interprets first, profiles hot paths, traces, emits native code, then executes.
- Uses a translation cache for indirect calls/returns.
- Follows call/return structure during tracing for runtime inlining.
- Uses branch-tail dynamic linking.
- Documents macro-op fusion for common RISC-V instruction sequences.
- Calls out lazy sign extension as an important host/guest mismatch issue.

Takeaways for risky:

- Add peephole/macro-op fusion before or during native compilation:
  `AUIPC+JALR`, `AUIPC+ADDI`, rotate idioms, zero/sign-extension idioms,
  compare-and-branch, and load-address sequences.
- Native code must preserve precise trap state or carry deoptimization metadata.
- Return-address prediction/inline caches are valuable for function-heavy code.

Things not to copy directly:

- Shared-address-space tricks and signal-heavy fault recovery are fragile for a
  small Rust sandbox.

## State-Of-The-Art Direction

The fastest credible path for risky is not one engine. It is a tiered engine
stack:

1. Reference interpreter:
   simple, precise, readable, fuzzable.
2. Fast predecoded interpreter:
   compact internal ops, block metadata, C decompression, branch target indices,
   fused ops.
3. Direct baseline compiler:
   single pass, canned native sequences, minimal register allocation, fast
   compile, W^X code cache.
4. Tracing/optimizing compiler:
   hot traces, block linking, macro-op fusion, call/return inlining, lazy sign
   extension, profile-guided layout.
5. Optional Cranelift backend:
   useful for portable optimized codegen, not the first fast path because IR
   construction and general-purpose optimization cost startup latency.

For v0, build 1 and lay out the data structures for 2. For v1, ship 2. For v2,
ship 3 on x86_64 first. AArch64 comes next.

## Rust Architecture

Workspace layout:

```text
crates/
  risky-core/       CPU state, decode, internal ops, interpreter, traps
  risky-elf/        ELF parsing/loading and stack setup
  risky-memory/     guest memory, permissions, maps, zero-copy views
  risky-syscall/    Linux-like syscall ABI and host policy
  risky-runtime/    module/runtime API, limits, instances, snapshots
  risky-jit/        optional baseline/tracing compilers
  risky-cli/        command-line runner
```

Main Rust principles:

- `unsafe` is allowed only in small audited modules: memory views, executable
  memory, host syscalls, and JIT code emission.
- No trait-object dispatch in the instruction hot path.
- Use monomorphized engines for `Xlen64` and `Xlen128`, not a runtime `match`
  on XLEN inside every instruction.
- Keep `#[inline(always)]` helpers small and measurable.
- Prefer fixed arrays, compact structs, and `u32` indices over maps in hot paths.
- Build with `panic = "abort"` for release CLI if appropriate, but library APIs
  must return structured errors for guest faults.
- Keep default dependencies small. Optional heavy backends live behind features.

## CPU State

Two CPU core types:

```text
Cpu64
  regs: [u64; 32]
  pc: u64

Cpu128
  regs: [u128; 32]
  pc: u128
```

Do not store `u128` for all modes in the fast RV64 engine. That would penalize
the common case. Use a trait only at compile time:

```text
trait Xlen {
  type Word;
  const BITS: u32;
}
```

The fast interpreter and JIT should be specialized per XLEN. Shared decode can
produce width-neutral metadata, but execution must be width-specialized.

Register rules:

- `x0` is hardwired to zero.
- `pc` advances by 2 for compressed instructions and 4 for normal instructions
  before branch/jump overrides.
- RV64 `*W` operations sign-extend bit 31 into bits 63:32.
- RV128 draft-style `*D` operations sign-extend bit 63 into bits 127:64.
- Unsupported or profile-disabled instructions trap precisely.

## ISA Scope

### Required v0

- `RV64I`
- `M`
- `A`
- `C`
- `Zicsr` only for userspace counters and compatibility traps
- `Zifencei` as a semantic no-op plus code-cache invalidation hook

### Required Internal Design

- `RV128I`/`RV128M`/`RV128A`/`RV128C` experimental execution structures.
- 128-bit loads/stores and AMO-Q-style operations where defined by the risky
  experimental profile.
- Guest addresses represented as XLEN words, but actual mapped memory is capped
  by host-configured limits.

### Later

- `B` bitmanip. This is likely worth adding early because compilers emit it for
  optimized builds and it gives direct host mappings.
- `F`/`D` floating point.
- `V` vector only after scalar engine performance is proven.
- `Ztso` mode for workloads expecting stronger ordering.

## RV128 Design

RV128 support means:

- 128-bit integer registers and PC.
- 128-bit arithmetic, shifts, compares, loads, stores, and selected atomics.
- Correct sign extension for narrow operations.
- Guest addresses may be 128-bit values.
- The memory backend accepts only addresses whose numeric value fits the mapped
  guest memory policy; higher addresses trap.
- Syscall argument extraction supports `u128`, but Linux-like syscall handlers
  reject pointer/length values that exceed configured runtime limits.

RV128 does not mean:

- A ratified Linux RV128 ABI.
- A mainstream RV128 ELF/toolchain promise.
- Full 128-bit host virtual addressing.

Implementation detail:

- `GuestAddr<X>` is distinct from host offsets.
- Memory translation is `GuestAddr<X> -> Option<u64 offset>`.
- Native JIT for RV128 initially lowers 128-bit ops to pairs of host 64-bit
  registers or helper calls. Hot helpers can later be inlined for common ops.
- The RV64 fast path must not carry pair-register overhead.

## Program Loading

v0 loader:

- ELF64 little-endian RISC-V.
- Static executable first.
- Reject dynamic linking initially.
- Validate `e_machine`, class, endianness, load segment bounds, alignment,
  permissions, and overflow.
- Map `PT_LOAD` segments into guest memory.
- Build Linux-like stack with `argc`, `argv`, `envp`, and minimal `auxv`.

Experimental RV128 loader:

- Do not invent a public ABI too early.
- First support raw image/function-entry tests and custom fixtures.
- Add ELF support only when there is a clear object format/toolchain target.

## Internal Code Format

Do not execute raw instruction bits in the fast path forever. Decode once into a
compact operation stream:

```text
Op {
  opcode: u16,
  rd: u8,
  rs1: u8,
  rs2: u8,
  imm: i64 or side-table index,
  next: u32,
  flags: u16,
}
```

Targets:

- 16 bytes per common op if possible.
- Side tables for rare 128-bit immediates, symbol/debug metadata, and trap info.
- Branch targets stored as op indices, not guest byte addresses.
- Basic block table stores start/end op indices, original guest PC range, gas
  cost, and flags.
- C instructions decode into canonical ops with original length preserved for
  trap/debug `pc`.

Why:

- Avoid repeated immediate extraction.
- Avoid repeated C decompression.
- Make branch targets direct indices.
- Enable block-level gas and deadline checks.
- Give the baseline compiler a ready input.
- Make macro-op fusion a loader/predecode pass.

## C Extension Strategy

`C` is required.

Decode strategy:

- Fetch 16 bits first.
- If low two bits are not `0b11`, decode as compressed.
- Else fetch the full 32-bit instruction.
- Decode compressed instructions into canonical internal ops.
- Preserve original instruction length for PC advancement and debug.
- Set `IALIGN=16`.

Performance strategy:

- The run loop should not branch through a separate decompressor once code is
  predecoded.
- C improves instruction density and I-cache behavior, but it must not add
  execution dispatch overhead after decode.

## A Extension Strategy

`A` is required.

v0 single-hart semantics:

- AMOs are atomic with respect to the runtime because one guest hart executes at
  a time.
- LR/SC uses a reservation record `{ addr, size, generation }`.
- Any guest write/AMO to the reservation range invalidates matching
  reservations.
- `aq`/`rl` bits are represented in the op metadata. In single-hart mode they
  are mostly barriers around host-visible memory/syscalls, but the semantics are
  preserved for multi-hart later.
- Misaligned atomics trap unless a future profile explicitly supports a
  misaligned atomicity granule.

Multi-hart later:

- Use a page or reservation-table generation counter for LR/SC.
- Use host atomics for mapped aligned word/doubleword atomics when the memory
  backend can expose aligned host storage.
- Fallback to per-page locks or striped locks for portable correctness.
- Implement RVWMO first, optional `Ztso` later.

Important:

- Do not silently emulate unconstrained LR/SC loops as always-successful in a way
  that hides bugs. Provide progress behavior documented by risky's VM version.

## Memory Architecture

v0 memory should support two backends:

### Contiguous Arena

Best for speed and small programs.

- Single `Vec<u8>` or `mmap` allocation.
- Segment permission metadata.
- Null guard region.
- Fast `addr -> offset` check.
- Optional host guard pages before/after the arena.
- Hot read/write helpers inline the common bounds+permission check.

### Sparse Pages

Best for Linux-like `mmap`, large address gaps, and snapshots.

- 4 KiB guest pages.
- Page table indexed by guest page number.
- Per-page permissions, dirty bit, generation, and optional shared backing.
- Last-read, last-write, and last-exec page caches in the interpreter.
- Shared immutable text pages across instances.

Default:

- Use contiguous arena for v0 CLI and benchmarks.
- Add sparse pages before broad syscall compatibility.
- Allow the runtime to choose by module and config.

Memory safety rules:

- Guest address never equals host pointer.
- All guest memory access goes through typed helpers.
- Syscall buffer views are bounded and lifetime-tied to the runtime borrow.
- Host slices never outlive the syscall or call frame that created them.
- Text is non-writable by default.
- Writable pages are non-executable by default.
- `fence.i` invalidates decoded/JIT code for modified executable ranges if
  self-modifying code is allowed by policy. Default policy rejects writable text.

## Fast Memory In The Interpreter

The interpreter should keep local caches:

```text
FetchPage { guest_page, host_ptr, end_pc }
ReadPage  { guest_page, host_ptr, perm_generation }
WritePage { guest_page, host_ptr, perm_generation }
```

Fast path:

- Same page.
- Access naturally aligned.
- Permission generation unchanged.
- Access does not cross page boundary.

Slow path:

- Bounds, permission, page allocation, traps, dirty tracking, MMIO-like virtual
  regions, and cross-page access.

RV128 address fast path:

- Check high 64 bits are zero for contiguous/sparse memory policies.
- Then use the RV64 offset path.
- Non-zero high bits trap unless a future memory backend explicitly supports
  them.

## Syscall Architecture

Syscalls are part of the sandbox boundary. Default policy is deny.

v0 syscall set:

- `exit`
- `exit_group`
- `read`
- `write`
- `writev`
- `brk`
- `fstat`
- `newfstatat` for libc compatibility if needed
- `mmap`
- `munmap`
- `mprotect`
- `getrandom`
- `clock_gettime`
- `uname`
- `getuid`, `geteuid`, `getgid`, `getegid`
- `set_tid_address` as a harmless compatibility stub if libc requires it

Rules:

- Guest fds map to runtime-owned virtual handles.
- No ambient host fd inheritance.
- No host filesystem passthrough by default.
- No network by default.
- All pointers and lengths validated before use.
- Strings have hard caps.
- `write`/`writev` should gather guest slices and avoid copying when possible.
- Blocking host operations require deadline/cancellation integration.
- Unknown syscalls return `-ENOSYS` or policy-configured `-EPERM`.

Implementation:

- Use a static syscall table indexed by number where practical.
- Avoid boxed trait objects in the syscall hot path.
- Provide extension hooks outside the hot Linux table for embedders.

## Execution Engines

### Engine 0: Reference Interpreter

Purpose:

- Correctness.
- Fuzzing.
- Debugging.
- Cross-platform fallback.

Design:

- Execute predecoded ops.
- Clear `x0` through write helpers, not necessarily every instruction.
- Maintain precise trap state.
- Instruction counter increments per retired guest instruction.
- No heap allocation in the run loop.

### Engine 1: Fast Predecoded Interpreter

Purpose:

- High speed without JIT.
- Baseline for all hosts.

Design:

- Basic block loop.
- Block-level budget checks.
- Branch targets are op indices.
- C already decompressed.
- Macro-op fused ops are first-class opcodes.
- Hot memory helpers inline contiguous arena and page-cache paths.
- Cold traps and rare instructions marked `#[cold]`.

Rust dispatch options to benchmark:

- Large `match` on `opcode`.
- Split hot and cold opcode enums.
- Function pointer table only for cold or very large opcode classes.
- Generated Rust source for opcode handlers if it improves code layout.

### Engine 2: Single-Pass Baseline Compiler

Purpose:

- Main "blazingly fast" engine.
- Compile quickly enough that one-shot programs still win.

Design:

- Direct native emission from `Op` stream.
- No general IR initially.
- Minimal register allocation.
- Guest hot registers mapped to host registers where possible.
- Guest memory base kept in a pinned host register.
- Calls out to Rust helpers for syscalls, traps, slow memory, division edge
  cases, and RV128 rare operations.
- Emits metadata mapping native offsets back to guest PCs for precise traps.
- W^X executable memory.
- Code cache keyed by module hash, VM version, ISA profile, host ISA, and
  compiler flags.

Host order:

- x86_64 first.
- AArch64 second.
- RISC-V host later.

Rust implementation options:

- Start with a tiny owned x86_64 emitter for the subset we need.
- Evaluate `iced-x86` or `dynasmrt` only if they reduce implementation risk
  without adding unacceptable overhead.
- Keep Cranelift as an optional later backend.

### Engine 3: Tracing Compiler

Purpose:

- Peak speed for hot loops and function-heavy code.

Design:

- Interpreter records hot blocks and branch directions.
- Trace follows likely branches, calls, and returns.
- Indirect branches use inline caches.
- Branch tail exits relink once targets compile.
- Macro-op fusion occurs across instruction boundaries.
- Deoptimization metadata restores precise guest state on trap.

Fusion candidates:

- `AUIPC + JALR`
- `AUIPC + ADDI`
- `LUI + ADDI`
- `SLLI + SRLI` zero-extension idioms
- `SLLI + SRAI` sign-extension idioms
- rotate idioms
- compare/set + branch
- load/store with address materialization
- LR/SC loops that match known compiler atomics

## Native Code Safety

JIT safety requirements:

- W^X by default.
- Separate writable and executable mappings where the OS requires it.
- Instruction-cache flush on non-x86 hosts.
- Code cache invalidation on any write to executable guest memory if policy
  allows self-modifying code.
- Native code can only enter runtime helpers through a fixed ABI.
- Helpers validate instance pointer, memory generation, and trap state.
- Every native block has unwind/trap metadata.
- JIT is feature-gated until fuzzing and differential tests are strong.

## Determinism

Default mode is deterministic:

- Synthetic coarse time.
- Seeded deterministic randomness.
- Stable initial stack.
- Stable virtual fds.
- No ambient filesystem.
- No network.
- Stable errno behavior.

Host time, host random, filesystem mounts, and networking are explicit opt-ins.

## Resource Limits

Every run has:

- Instruction budget.
- Memory byte limit.
- Stack byte limit.
- Syscall count limit.
- Guest fd limit.
- Output byte limit.
- Optional wall-clock deadline.
- Optional gas model.

Fast path:

- Charge per basic block when no trapping instruction is inside the block.
- Fall back to per-instruction accounting for debug, trace, and precise-limit
  modes.

## Embedding API

```text
Module::from_elf(bytes, ModuleConfig) -> Module

Runtime::new(&Module, RuntimeConfig) -> Runtime
Runtime::set_argv(...)
Runtime::set_env(...)
Runtime::set_stdin(...)
Runtime::mount_virtual_fs(...)
Runtime::run() -> RunResult
Runtime::call(addr_or_symbol, args) -> CallResult
```

Configs:

```text
ModuleConfig
  isa_profile: rv64imac | rv64imacb | risky-rv128-v0
  engine_policy: interpreter | fast-interpreter | baseline-jit | auto
  allow_writable_text: false

RuntimeConfig
  memory_limit
  stack_size
  instruction_limit
  syscall_policy
  deterministic_seed
  deadline
```

Safe defaults must be short to express. Dangerous host passthrough requires
explicit configuration.

## CLI

```sh
risky run program.riscv64 [-- arg ...]
```

Useful flags:

- `--engine interp|fast|jit|auto`
- `--isa rv64imac|rv64imacb|risky-rv128-v0`
- `--mem <bytes>`
- `--stack <bytes>`
- `--instructions <n>`
- `--stdin <path>`
- `--mount-ro <guest=host>`
- `--trace`
- `--dump-regs-on-trap`
- `--syscall-trace`
- `--deterministic-seed <u64>`

The CLI is a thin wrapper over the embedding API.

## Observability

Always cheap:

- Exit/trap reason.
- Instruction count.
- Syscall count.
- Peak heap/stack where cheap.
- Engine used.

Optional:

- Per-op histogram.
- Per-basic-block heat map.
- Syscall trace.
- Disassembly around trap PC.
- Native code dump for JIT debugging.
- Differential trace against reference interpreter.

## Testing

Correctness:

- Decode tests for all `I`, `M`, `A`, and `C` instructions.
- RVC decompression/canonical-op tests.
- RV64 `*W` sign-extension tests.
- RV128 arithmetic/sign-extension/load-store tests for risky profile.
- Atomic LR/SC and AMO tests, including failure and invalidation cases.
- Memory permission, bounds, overflow, and cross-page tests.
- Syscall ABI tests.
- ELF loader tests.

Differential:

- Compare scalar instruction behavior against Spike/QEMU/libriscv where
  supported.
- Compare ckb-vm/libriscv behavior for `C` and `A` fixtures.
- Compare fast interpreter and JIT against reference interpreter on every test.

Fuzzing:

- ELF parser.
- Decoder.
- Op predecoder/fuser.
- Memory pointer/length syscalls.
- Interpreter versus reference model.
- JIT versus interpreter, once JIT exists.

Performance:

- Minimal program one-shot.
- Minimal function call latency.
- Hello world one-shot.
- Tight integer loop IPS.
- Branch-heavy loop.
- Load/store streaming.
- `memcpy`/`memset`.
- Atomic increment loop.
- Syscall write throughput.
- Instance creation/reset.
- Module load/predecode time.
- Baseline compile time.
- Native code cache hit time.

Report compilation time, execution time, and end-to-end time separately.

## Milestones

### M0: Rust Skeleton With Correct Core

- Workspace scaffold.
- ELF64 static loader.
- Contiguous memory arena.
- CPU64 and CPU128 types.
- RV64I decode and reference interpreter.
- Initial RV128 arithmetic fixtures.
- `exit` syscall.

### M1: Required ISA Baseline

- RV64IMAC interpreter coverage.
- `A` LR/SC and AMO semantics.
- RVC decode to canonical ops.
- Linux stack setup.
- Minimal syscalls for hello world, echo, malloc/free.
- Structured traps and limits.

### M2: Fast Predecoded Interpreter

- Compact `Op` stream.
- Basic block table.
- Branch target op indices.
- C already decompressed.
- Block gas/instruction charging.
- Page-local fetch/read/write caches.
- First macro-op fusions.
- Benchmark suite.

### M3: Strong Userspace Sandbox

- Virtual fd table.
- Read-only virtual filesystem.
- Sparse page backend.
- Deterministic time/random policy.
- Fuzzing harnesses.
- Differential test runner.
- Security policy.

### M4: Multi-Instance Runtime

- Reusable `Module`.
- Shared immutable text/data.
- Fast reset/snapshot.
- Embedding `call` API.
- Module cache.

### M5: Baseline JIT

- x86_64 single-pass compiler.
- W^X code memory.
- Native trap metadata.
- Runtime helper ABI.
- Code cache.
- Interpreter/JIT differential tests.

### M6: Tracing/Optimizing Engine

- Hot block counters.
- Trace recorder.
- Block linking.
- Inline caches for indirect branches.
- More macro-op fusion.
- Lazy sign-extension experiments.
- AArch64 backend planning.

### Long-Term: Full System

Full-system execution is a separate product surface:

- Privileged ISA.
- MMU/page tables.
- Interrupts.
- Timers.
- Devices.
- Firmware.
- Block/network/display.
- Multi-hart scheduling.

It should reuse decoder tests, instruction semantics, memory primitives, and
observability, but it should not force devices or privileged behavior into the
userspace sandbox.

## Design Decisions

- Rust implementation.
- `RV64IMAC` is required in v0.
- `A` and `C` are not optional.
- RV128 is designed in early but marked experimental.
- Decode once; execute compact internal ops.
- Keep a reference interpreter forever.
- Build a fast interpreter before JIT.
- Build a direct baseline compiler before a general optimizing compiler.
- Use Cranelift later only if benchmarks justify the startup cost.
- Default syscall policy is deny.
- Default runtime is deterministic.
- Full-system execution stays long-term and separate.

## Sources

- [RISC-V Unprivileged ISA 20260120](https://docs.riscv.org/reference/isa/unpriv/unpriv-index.html)
- [RISC-V Unprivileged ISA PDF](https://docs.riscv.org/reference/isa/_attachments/riscv-unprivileged.pdf)
- [RISC-V C Extension](https://docs.riscv.org/reference/isa/unpriv/c-st-ext.html)
- [RISC-V A Extension](https://docs.riscv.org/reference/isa/v20240411/unpriv/a-st-ext.html)
- [RISC-V RVWMO Memory Model](https://docs.riscv.org/reference/isa/unpriv/rvwmo.html)
- [libriscv](https://github.com/libriscv/libriscv)
- [PolkaVM](https://github.com/paritytech/polkavm)
- [ckb-vm](https://github.com/nervosnetwork/ckb-vm)
- [RVVM](https://github.com/LekKit/RVVM)
- [rv8 CARRV 2017 paper](https://carrv.github.io/2017/papers/clark-rv8-carrv2017.pdf)
- [Cranelift](https://cranelift.dev/)
- [Wasmtime fast compilation and Winch](https://docs.wasmtime.dev/examples-fast-compilation.html)
