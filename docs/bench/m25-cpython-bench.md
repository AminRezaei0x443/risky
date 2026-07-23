# CPython under risky — benchmark (2026-07-22)

Proper measurement of **real CPython 3.12** running under risky's three
engines, plus the Cranelift tier and (attempted) libriscv. All numbers
Linux x86_64, one core; `elfs/cpython/bench.sh` reproduces them.
Harness: `crates/risky-runtime/examples/cpython_bench.rs`.

Each workload is a `python3 -S -c "<code>"` run; wall time is the whole
process (startup + compute), `instr` is retired guest instructions,
MIPS = instr/wall. CPython startup is a fixed ~74 M instructions of
import + path config (I/O-bound), so short workloads are startup-heavy.

## The matrix

| Workload | retired instr | ref MIPS | fast MIPS | **jit MIPS** | jit vs ref | jit vs fast |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `startup` (`pass`) | 74 M | 43.8 | 91.8 | **98.2** | 2.2× | 1.1× |
| `fib(28)` (recursion) | 852 M | 41.8 | 82.5 | **323.9** | **7.7×** | 3.9× |
| `sum(range(2M))` | 726 M | 42.5 | 86.7 | **324.5** | **7.6×** | 3.7× |
| `sorted(100k)` | 350 M | 42.9 | 86.9 | **180.4** | 4.2× | 2.1× |
| `str hash` (190k chars) | 749 M | 42.3 | 79.8 | **237.5** | 5.6× | 3.0× |

Wall-clock, for feel: `fib(28)` is **20.4 s (ref) → 10.3 s (fast) →
2.6 s (jit)**; `sum(range(2M))` is **17.1 s → 8.4 s → 2.2 s**.

## Reading it

- **The JIT carries real Python at 320+ MIPS** on compute-dense Python
  loops (`fib`, `sum`) — **7.6–7.7× the reference interpreter** and
  ~3.8× the fast interpreter. This is a full CPython bytecode
  interpreter's hot loop, JIT-compiled through risky.
- **The reference interpreter is remarkably flat at ~42 MIPS** across
  everything — it does the same per-instruction work regardless of
  workload. The fast interpreter roughly doubles it (~85 MIPS).
- **Startup barely benefits from the JIT** (98 vs 44 MIPS): it is
  import/path-config/syscall-bound, not compute-bound, so there's little
  hot code to compile. This is why short scripts see a smaller speedup
  than long-running ones — the fixed 74 M-instruction startup dilutes
  the compute win.
- **`sort` and `str` land lower (180/238 MIPS)** than `fib`/`sum` (324):
  their hot work is more memory- and C-level-bound (the actual sort runs
  in CPython's C `list.sort`, string ops touch objects), so fewer cycles
  are in the pure-bytecode loop the JIT accelerates most.

Compared to our other real runtimes (JIT MIPS): QuickJS ~640, MicroPython
~412, **CPython ~324 on compute**. CPython's interpreter loop is heavier
and more memory-bound per emulated instruction than QuickJS's, so the
same JIT extracts fewer MIPS — expected, and consistent across engines.

## Cranelift tier (measured, `--features cranelift`)

M24's Cranelift tier was wired into the JIT's IR path (behind the
feature) and run on CPython end-to-end. Correct output, and a **real
coverage number**: Cranelift compiled **~45 % of the JIT's IR blocks**
(14.6k / 32.6k on `fib`) — nearly half of CPython's blocks are
ALU/M-ext-only. But:

| Workload | plain jit | **jit + cranelift** | clif coverage |
| --- | ---: | ---: | ---: |
| `fib(28)` | 323.9 MIPS | **205.8 MIPS** (0.64×) | 45.0 % |
| `sum(range(2M))` | 324.5 | **207.0** (0.64×) | 45.0 % |
| `sorted(100k)` | 180.4 | **122.6** (0.68×) | 45.0 % |

**Cranelift as a blanket per-block replacement is ~35 % *slower* on
CPython** — an important, honest result that empirically confirms M24's
"tier-2, not replacement" thesis. Two causes:

1. **Loss of block-linking.** The shipped stack-slot backend emits
   *linked* exits (a hot block tail-calls the next inline). The current
   Cranelift blocks are *terminating* — they return to the runtime
   dispatch loop every block. On CPython's tight bytecode loop that
   round-trip dominates, outweighing Cranelift's better per-instruction
   codegen.
2. **Compile cost.** Cranelift is ~140× slower to compile a block than
   the single-pass emitter (M24 lab); even amortized over a long run,
   compiling 45 % of 33k blocks is a real up-front tax.

The takeaway matches the design: Cranelift must be a **selective,
link-preserving tier-2** (promote only hot blocks; emit linked exits),
not a blanket replacement. The 45 % coverage shows the *opportunity* is
real for compute-dense code; realising it needs the linking + tier-up
work M24 scoped as follow-up. On memory-heavy interpreter loops like
CPython's, the ceiling is lower regardless (Cranelift's own backend
bails on the load/store blocks that dominate there).

## libriscv

Attempted, and it is the honest negative of this benchmark. libriscv's
binary-translation mode **did** translate the 24 MB static CPython binary
— but the AOT cost is brutal and the result doesn't run:

| Phase | Result |
| --- | ---: |
| Binary translation (emit C → host GCC → `dlopen`) | **654 s** (~10.9 min), GCC peaking ~4.8 GB RSS |
| Run | **faulted** after 166 k instructions — `Machine exception` |

So the translated CPython faults almost immediately: 166 k retired
instructions is *before* the interpreter even finishes early startup
(risky reaches a clean exit at ~74 M — ~450× further in). The
translation itself is the wall: ~11 minutes and ~5 GB of host RAM to
compile one program, versus risky's JIT which compiles hot blocks
lazily in-process and runs the whole thing start-to-finish. This
matches the `real-runtimes-showdown.md` finding that libriscv's AOT cost
explodes with binary size — at 24 MB it is simply impractical, and here
it doesn't even reach a working interpreter. We did not chase the
machine-exception root cause (missing syscall / layout assumption in the
libriscv C wrapper): the translation cost alone rules it out for this
workload, and risky runs the same binary to completion on all three
engines.

Interp-only libriscv (no `binary-translation`) would avoid the compile
wall but run far slower per instruction; on the smaller MicroPython/
QuickJS binaries it trailed risky's JIT (see the showdown), and it is not
a meaningful CPython data point given the fault above.

## Reproduce

```
cargo build --release -p risky-runtime --example cpython_bench
elfs/cpython/bench.sh                 # ref fast jit
elfs/cpython/bench.sh jit             # one engine
# cranelift tier:
cargo build --release -p risky-runtime --example cpython_bench --features cranelift
./target/release/examples/cpython_bench jit "<code>"   # prints clif_blocks=hit/seen
```
