# M27 — practical hybrid Cranelift AOT for real CPython

Captured 2026-07-25 on Linux x86_64 (Intel Xeon E-2176G, rustc 1.97.1).
This milestone answers the concrete question: can risky compile the real
static RV64GC CPython binary ahead of time, load that native image once, and
then call it without giving up sandbox checks or baseline compatibility?

The answer is **yes, as a hybrid**. The final image speeds every measured
CPython workload by **1.17–1.44x** after module load. It does not replace the
baseline JIT: unsupported functions, syscalls, unknown indirect targets,
memory-window misses, and deliberately unprofitable small functions return
to the existing dispatcher.

## Architecture

### Offline

```mermaid
flowchart LR
    ELF["CPython RV64GC ELF<br/>31 MiB"] --> Parse["ELF symbols + risky<br/>predecoded instructions"]
    Parse --> CFG["Function CFG discovery<br/>direct edges + code pointers"]
    CFG --> Policy{"supported and<br/>profitable?"}
    Policy -->|yes| CLIF["one Cranelift function<br/>per guest function"]
    Policy -->|no| Fallback["baseline-JIT fallback"]
    CLIF --> Artifact[".risky-aot v2<br/>ELF hash + ABI + metadata + native code"]
```

Each native unit is multi-entry: every discovered guest basic-block PC can
enter it. Guest integer registers are SSA values across the whole function,
so Cranelift performs real whole-CFG register allocation rather than the
per-block experiment's reload/spill cycle.

### Runtime

```mermaid
flowchart TD
    PC["cpu.pc"] --> Table{"dense halfword-PC table"}
    Table -->|covered| AOT["native AOT function<br/>shared W^X mapping"]
    Table -->|missing| Base["linked baseline JIT"]
    AOT --> Internal["native branches / jalr<br/>inside the function"]
    Internal --> AOT
    AOT -->|syscall, unknown target,<br/>memory miss, unsupported PC| Runtime["runtime dispatcher"]
    Runtime --> Base
    Base --> PC
```

The table lookup is O(1): `(pc - base_pc) / 2` yields a compact function
index. The first prototype used a `HashMap`; CPython performed up to 29
million AOT entries per run, making that lookup visibly expensive. The
dense table recovered most of that cost.

### Sandbox and fuel

```mermaid
flowchart LR
    Enter["enter AOT block"] --> Fuel{"remaining fuel >=<br/>whole block cost?"}
    Fuel -->|no| Stop["STOP_FUEL<br/>no instruction retired"]
    Fuel -->|yes| Memory{"checked ContigArena<br/>R/W fast window"}
    Memory -->|hit| Execute["execute native block"]
    Memory -->|miss| Side["flush exact registers,<br/>pc, partial instret"]
    Side --> Interp["one checked interpreter step"]
    Execute --> Next["next native block / side exit"]
```

The AOT tier pre-charges complete blocks. A 10,000,000-instruction CPython
run stopped at 9,999,992: no overshoot and no partially executed block. An
early implementation reused `STOP_NEXT_BLOCK` for insufficient fuel and
livelocked by retrying the same PC; ABI v2 adds an explicit `STOP_FUEL`
terminal outcome, covered by both unit and end-to-end tests.

## Static coverage and compilation

The M27.1 audit found 7,469 unique CPython/glibc function ranges and 99.34%
static instruction support. The first all-eligible prototype proved scale:

| all-eligible prototype | result |
|---|---:|
| functions compiled | 7,012 / 7,469 |
| entry PCs | 223,130 |
| static guest instructions | 792,005 |
| Cranelift failures after discovery | **0** |
| native bytes | 318,825,738 |
| artifact bytes | 319,736,014 |
| offline compile wall | 2m21s |
| peak compiler RSS | 1.04 GiB |

This answered “can we AOT nearly all of CPython?” technically, but it was
not the best deployment policy. Tiny functions crossed native/runtime
boundaries too often, and the 305 MiB image took about 1.95s to validate and
install.

The practical image leaves functions below 256 static guest instructions on
the linked baseline JIT:

| final ABI-v2 min-256 image | result |
|---|---:|
| functions compiled | 566 |
| entry PCs | 106,916 |
| static guest instructions | 358,272 |
| Cranelift failures | **0** |
| native bytes | 153,854,849 |
| artifact bytes | 154,208,636 (147 MiB) |
| offline compiler time | 55.665s |
| end-to-end compile wall | 56.63s |
| peak compiler RSS | 611,784 KiB |
| median validate/install/load | ~1.01s |

This is a static profitability heuristic, not a claim that 256 is universal.
It was selected by sweeping 0–512 instructions against real CPython startup
and `sum(range(2M))`.

## CPython results

Five fresh-process samples per mode, pinned to CPU 2. The same static CPython
3.12.3 binary, `/usr/local` stdlib layout, argv/envp, and Python code were
used. Cranelift per-block/trace tiers were disabled so the comparison is
linked baseline JIT versus the hybrid AOT image. Tables report medians.

Lower wall time and higher MIPS are better.

| workload | baseline JIT wall | hybrid AOT wall | speedup | baseline MIPS | AOT MIPS |
|---|---:|---:|---:|---:|---:|
| startup (`pass`) | 795.3 ms | **551.4 ms** | **1.44x** | 108.5 | **156.5** |
| recursive `fib(28)` | 1,752.8 | **1,493.3** | **1.17x** | 368.7 | **432.8** |
| `sum(range(2M))` | 1,428.7 | **1,225.3** | **1.17x** | 388.0 | **452.4** |
| `sorted(100k)` generator | 1,321.7 | **1,067.2** | **1.24x** | 225.1 | **278.8** |
| string/hash loop | 2,380.1 | **2,035.0** | **1.17x** | 265.7 | **310.7** |

Every baseline/AOT pair retired exactly the same guest instruction count,
printed identical output, and exited zero. Wall-time CV was 1.1–9.8%; raw
rows are in `docs/bench/data/m27-cpython-aot-matrix-2026-07-25.txt`.

Optional telemetry on `sum(range(2M))` reported 724,505 AOT entries and
22,584,444 instructions retired natively—about **4.1%** of the guest's
554,335,083 instructions. Yet overall execution improved materially. The
selected large C helpers are therefore disproportionately expensive in the
baseline tier; static instruction share alone understates their value.
Telemetry is off by default because incrementing shared atomics on every
entry measurably distorted the benchmark.

## Cold versus shared-module economics

The artifact is intentionally installed on `Module`, not `Runtime`. One
validated W^X image is shared by every runtime instance. A fresh process
still pays about 1.01s to read, hash, deserialize, copy, and protect the
147 MiB image, so first-invocation total time is slower:

| workload | baseline total | AOT cold total | module-reuse break-even |
|---|---:|---:|---:|
| startup | 884.3 ms | 1,576.0 ms | ~4 runs |
| `fib(28)` | 1,841.2 | 2,506.1 | ~4 runs |
| `sum(range(2M))` | 1,518.6 | 2,230.3 | ~5 runs |
| `sorted(100k)` | 1,412.2 | 2,090.9 | ~4 runs |
| string/hash | 2,469.7 | 3,041.9 | ~3 runs |

This makes the current image suitable for a warmed plugin/service host, not
one-shot CLI execution. A mmap-friendly or compressed artifact layout is the
next cold-start optimization; it is deliberately not hidden in the
execution-speed headline.

## What failed and what changed

| issue found | consequence | resolution |
|---|---|---|
| Cranelift `br_table` plus frontend SSA live-ins | invalid block references during verification | balanced direct-branch tree; O(log blocks) |
| runtime `HashMap<pc, function>` | millions of expensive hash lookups | dense halfword PC table |
| one executable mapping per function | mapping/protection overhead and fragmented ownership | one module-shared W^X mapping |
| AOT every two-instruction helper | worse on branchy Python loops; 305 MiB artifact | min-256 hybrid policy |
| unconditional atomic telemetry | benchmark distortion at millions of entries | opt-in `RISKY_AOT_STATS` |
| insufficient fuel returned “next block” | zero-progress retry livelock | explicit `STOP_FUEL`, AOT ABI v2 |

## Does Cranelift reduce risky's JIT complexity?

It reduces the **machine-code-generation** complexity, not the whole runtime
problem. Cranelift owns x86 instruction selection, register allocation,
CFG lowering, and code emission. Risky still must own:

- RISC-V decode and precise architectural semantics;
- safe guest-memory checks and side exits;
- function/entry discovery;
- fuel accounting;
- artifact identity, trust, W^X installation, and fallback policy.

M27 added roughly 1.6k source lines across the lowering, artifact/runtime
path, and tests. That is not a short-term LOC reduction because the baseline
JIT remains the cold/fallback tier. It does avoid adding another large
hand-written optimizing x86 backend. If the AOT path matures, the disposable
per-block and single-trace Cranelift experiments can be removed; the small
baseline emitter should remain because it wins startup and unsupported code.

So the practical design is analogous to a two-tier VM:

```text
cheap risky baseline JIT             Cranelift whole-function AOT
-------------------------            -----------------------------
first sight / small functions        large, known, reusable functions
unsupported FP/atomic paths          whole-CFG register allocation
fast compile, small cache            slower offline compile, faster run
             \                       /
              \-- same CPU/memory/fuel ABI --/
```

## Security boundary

- Artifact payload, ABI, exact ELF SHA-256, ranges, aligned/unique entry PCs,
  and size ceilings are validated before installation.
- All selected native functions are copied into one mapping under W, then
  flipped to RX. No writable+executable period is exposed.
- Guest loads/stores retain the checked `ContigArena` windows and precise
  interpreter fallback on misses.
- Unsupported and unknown control flow returns to the normal sandbox.
- The artifact checksum is integrity, **not authenticity**. An attacker who
  can rewrite an artifact and its checksum can inject native code. AOT files
  are trusted host inputs and must never be guest/tenant writable.

`docs/SECURITY.md` carries the operational version of this boundary.

## Reproduce

```sh
# Build the experimental compiler and CPython fixture.
cargo build --release -p risky-runtime --features cranelift \
  --example aot_compile --example cpython_bench
elfs/cpython/build.sh

# Offline practical image.
target/release/examples/aot_compile \
  elfs/cpython/python-rv64 /tmp/cpython.risky-aot --min-instrs 256

# Run real CPython through it. ModuleConfig::with_aot_image is the embedding
# API; the benchmark uses this env var for convenient matrix automation.
RISKY_AOT_IMAGE=/tmp/cpython.risky-aot \
RISKY_CPYTHON_SYSTEM_PREFIX=1 \
RISKY_CLIF_MIN_INSTRS=999999 \
target/release/examples/cpython_bench jit \
  'print(sum(range(2000000)))'
```

Embedding uses:

```rust,ignore
let module = Module::from_elf(
    elf_bytes,
    &ModuleConfig::new().with_aot_image("cpython.risky-aot"),
)?;
let mut runtime = Runtime::instantiate(&module, runtime_config)?;
let outcome = runtime.run_jit(); // AOT first, baseline fallback
```

## Remaining honest limits

- x86_64 host only; AArch64 needs a separately tagged native artifact/backend.
- 407 FP/atomic/CSR-heavy functions stay on the baseline JIT.
- Symbol-guided discovery depends on non-empty `STT_FUNC` metadata plus
  static code-pointer recovery. Fully stripped binaries need a different
  discovery input.
- The 147 MiB artifact and ~1.01s cold load are too large for one-shot use.
- The static size threshold is robust across this matrix but profile-guided
  function selection should beat it.
- This work was verified locally. Cross-host CI remains pending per the
  standing release workflow.

