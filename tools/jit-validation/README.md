# JIT validation

Three checks cover the native-code path: translation validation of the IR
path with Z3, validation of the machine code the x86-64 IR backend emits,
and a TLA+ model of the life of compiled code.

## The IR path, block by block

For a guest basic block that ends in a branch or jump, the JIT lowers the
body and terminator to an SSA IR block (`risky_jit::lower::lower_to_ir`),
then runs common-subexpression elimination with store-to-load forwarding
(`cse::run`) and dead-code elimination (`dce::run`). The
[`risky-jit-validate`](../../crates/risky-jit-validate) crate asks Z3, for
each block, whether any input distinguishes the guest block from the IR
block after each of the three steps. The two must have:

- the same integer registers;
- the same memory;
- the same next PC;
- the same memory accesses, by instruction, width, and address.

A load that forwarding removed may be missing from the IR's accesses. It
must then read exactly what the store before it wrote: same width, same
address. Forwarding assumes such a load cannot fault once the store
succeeded.

Inputs are unconstrained: every register value and all memory contents.

The guest semantics ([`guest.rs`](../../crates/risky-jit-validate/src/guest.rs))
and the IR semantics ([`ir.rs`](../../crates/risky-jit-validate/src/ir.rs))
are written once, over a small bit-vector interface with two
implementations:

- **Concrete values**, for the tests.
- **SMT-LIB terms**, for Z3.

The guest semantics are tested against Risky's reference interpreter, which
step 5 proved against the Sail model, on 20,000 random blocks.

### Where blocks come from

- **Random blocks** in the IR path's subset. The generator draws registers
  from a small pool so values alias. Its memory offsets overlap, and it
  often follows a store with a load of the same address, the pattern
  forwarding looks for. A second set has no memory accesses, multiplication
  highs, or divisions, which is the subset the x86-64 backend compiles.
- **Every block start in a RISC-V ELF file:** every instruction address in
  its executable segments, taking the instructions up to the first
  terminator. The guest side uses the instructions decoded from the raw
  bytes. Lowering gets the predecoded instructions, as in the JIT. Predecode
  fuses `auipc`/`lui` + `addi` and `auipc` + `jalr` into single
  instructions, so that fusion is checked too.

## The x86-64 machine code

For each block that `risky_jit::x86_64::compile_ir_for` compiles, the
validator decodes the emitted bytes ([`x86.rs`](../../crates/risky-jit-validate/src/x86.rs)).
The decoder accepts exactly the subset of x86-64 that backend produces, and
anything else is an error. It then executes the code symbolically:

- **State:** the host registers, the stack frame, the `Cpu64` fields the
  code touches, and the flags of the last comparison. A 32-bit comparison
  keeps its width: conditions see the order of the 32-bit values.
- **Paths:** each conditional jump forks the execution. Every path ends in
  a `ret` or a `jmp rax` through a link-pool word.

For every path, Z3 checks that the code does what the IR block does:

- `cpu.xregs` hold the IR block's registers.
- `cpu.pc` is its next PC.
- `cpu.instret` grows by the instruction count.
- The stack pointer and the `cpu` and memory arguments are restored, and
  nothing else in `Cpu64` changes.
- Every stack access is an aligned 64-bit access inside the frame the code
  allocated: between the stack pointer and the return address, never in
  the caller's frame. The stack pointer changes only by 64-bit arithmetic.
- The code links to the block for the next PC only while the link budget
  allows; the budget then drops by one. Otherwise it returns
  `STOP_NEXT_BLOCK`.

A test runs the emitted code on the processor for random blocks and inputs.
It checks that the symbolic execution, run on concrete values, takes the
same path and computes the same state.

## The life of compiled code

[`tools/tla/CodeLifecycle.tla`](../tla/CodeLifecycle.tla) models these
steps for modules, runtimes, and their blocks:

- compilation outside the cache lock, and publication under it, including
  races;
- link-pool patching and pending links;
- dispatch with `jit_local` keepalives;
- indirect jumps through `cpu.ibc`;
- CPU state copied between runtimes by snapshots, `reset`, and `cpu_mut`;
- freeing when the last reference drops.

The model found that copied CPU state carried `cpu.ibc` entry points into
another module's code, which could already be freed. `run_jit` now clears
the cache when it starts. `crates/risky-runtime/tests/jit_lifecycle.rs`
reproduces the bug through each copying API.

## Results

Recorded on 2026-12-01 with Z3 4.12.6 (`scripts/jit-validate.sh`, 24
seconds on 12 cores):

| Blocks | Validated | Not lowered | x86-64 paths checked |
| --- | --- | --- | --- |
| 20,000 random | 20,000 | 0 | 11,211 (2,143 blocks) |
| 20,000 random arithmetic | 20,000 | 0 | 105,231 |
| `musl_hello` | 653 of 699 | 46 | 744 |
| `glibc_hello` (static) | 95,411 of 99,785 | 4,374 | 200,040 |
| `file_io`, `aot_loop` | 22 of 100 | 78 | 114 |

No block failed. "Not lowered" blocks contain an instruction the IR path
does not accept, so the JIT compiles them with the direct emitter.

## Bugs planted to test the checks

Each of these made the validation fail on 20,000 random blocks, where
the unmodified JIT passes:

- **CSE:**
  - a forwarded `lw` without sign extension;
  - a forwarded `lbu` with a 16-bit mask;
  - `lh` forwarded as zero-extended.
- **Lowering:** `sraw` lowered as a logical shift.
- **x86-64 backend:**
  - `bltu` compared signed;
  - a missing `cdqe` after 32-bit shifts;
  - a wrong reload peephole;
  - the second link-budget test removed;
  - `sub rsp` with a short immediate selected on `u8`, a bug the emitter
    once had. It moves the stack pointer up and corrupts the caller's
    frame, while guest state stays right.

## Assumptions and limits

- **Faults.** Only executions without memory faults are compared, together
  with the order of accesses. Forwarding assumes that a load reading the
  bytes the previous store wrote cannot fault.
- **Unvalidated code.** The AArch64 backend's machine code and the direct
  (non-IR) emitters are not validated here. The differential runner,
  riscv-tests, riscv-arch-test, and the `engine_diff` fuzz target compare
  them with the interpreter.
- **Trusted components.**
  - Z3.
  - The SMT-LIB builder's simplifications: hash-consing, constant folding,
    masks written as extensions, extensions collapsed, and loads of a value
    the preceding store wrote at the same address term. Each is exact.
  - The x86-64 semantics of the decoded subset, which the processor test
    checks.

## Running

```sh
scripts/jit-validate.sh                    # 20,000 random blocks of each kind and the committed guest ELFs
scripts/jit-validate.sh --random 1000 elfs/runtimes/qjs
cargo test -p risky-jit-validate --release # concrete checks; with RISKY_Z3 set, also the Z3 tests
```

The script downloads the pinned Z3 (4.12.6, by SHA-256) unless `RISKY_Z3`
names a binary. The Assurance workflow runs it.
