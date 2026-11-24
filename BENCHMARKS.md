# Benchmarks

These measurements describe the current Python and JavaScript examples. Each runs
three request records through a small JSON report and verifies the resulting
request count, total duration, and slowest route before accepting a sample.

## Latest measurements

Measured on 2026-11-23 at `cf34db7` with an AMD Ryzen 5 3600, Linux x86_64, and
Rust 1.98.1. Guests are CPython 3.12.3 and QuickJS-NG v0.11.0. Builds use
Cargo's release profile.

| Guest | Engine | Median wall time | Observed range |
| --- | --- | ---: | ---: |
| Python | Fast interpreter | 7,625.269 ms | 7,596.618–7,730.021 ms |
| Python | Baseline JIT | 4,172.477 ms | 4,092.942–4,406.137 ms |
| JavaScript | Fast interpreter | 55.453 ms | 55.351–64.562 ms |
| JavaScript | Baseline JIT | 238.289 ms | 236.967–238.894 ms |

Compared with the earlier run at `d515c38` on the same host, the interpreters
are within 3% and the JIT is slower: 8% for Python and 28% for JavaScript.
The 0.9.0 safety fixes cause most of this. Inline memory accesses now check
alignment and LR reservations, and patching a block link no longer makes
running code non-executable, at the cost of extra system calls per patch. The
short JavaScript example spends most of its time compiling and linking.

[Raw samples and environment metadata](benchmarks/languages.json) include guest
binary hashes and a source digest. The run used a clean checkout of the recorded
commit; the source digest identifies the measured Rust sources, Cargo manifests,
lockfile, guest scripts, and benchmark runner.

Each configuration has one discarded warmup process followed by five measured
fresh processes. Timings include process startup, ELF loading and decoding, guest
memory setup, interpreter startup, report execution, and exit. Native compilation
is included for JIT runs; the Cargo build is excluded. No persistent native cache
is configured. Python reserves a 512 MiB guest arena; JavaScript reserves 256 MiB.

The host filesystem cache is warm. CPU affinity is not pinned, and the host is not
isolated from other workloads; its load average was about 2.5 during these runs.
Five samples describe this run rather than a statistical performance guarantee.
These are whole-example latency measurements, not steady-state instruction
throughput or comparisons with native Python, Node.js, containers, or other
emulators. The JIT is slower on this short JavaScript example when its
compilation cost is included.

## Reproduce

Build both guest fixtures using the [Python](examples/python/README.md) and
[JavaScript](examples/javascript/README.md) instructions, then run from the
repository root:

```sh
python3 scripts/bench-languages.py --samples 5 > benchmarks/languages.json
```

The [runner](scripts/bench-languages.py) builds the `linux` and `linux,jit` profiles
separately, validates every guest result, and records each elapsed time. Run on an
x86_64 or AArch64 host to measure both engines. Other hosts measure the interpreter
only. Refresh this table from the resulting JSON whenever publishing new numbers.

## Runtime microbenchmarks

The Criterion suites measure guest workloads, module loading, instance
creation, one-shot runs, and copy-on-write memory. They ran at the same
revision and on the same host, with default Criterion sampling. Each value is
the median time per iteration;
[`benchmarks/criterion.json`](benchmarks/criterion.json) has 95% confidence
intervals for all 64 benchmarks.

Workloads, by engine and memory backend:

| Workload | Reference | Predecoded | JIT | Reference, sparse | Predecoded, sparse | JIT, sparse |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Integer loop | 23.5 ms | 15.4 ms | 2.36 ms | 130 ms | 54.9 ms | 11.4 ms |
| Branch loop | 14.7 ms | 9.97 ms | 5.95 ms | 38.6 ms | 13.8 ms | 9.79 ms |
| Copy 1 MiB | 18.9 ms | 11.3 ms | 5.76 ms | 53.2 ms | 23.8 ms | 19.8 ms |
| Recursive fib(28) | 302 ms | 174 ms | 20.5 ms | 1.21 s | 645 ms | 563 ms |
| SHA-256 of 1 MiB | 1.63 s | 823 ms | 36 ms | 4.02 s | 1.29 s | 629 ms |
| Base64 decode, 1 KiB × 1,000 | 270 ms | 128 ms | 14.7 ms | 727 ms | 201 ms | 94 ms |
| String scan, 256 KiB × 100 | 651 ms | 379 ms | 23.8 ms | 2.1 s | 497 ms | 207 ms |
| 10,000 one-byte `write` calls | 1.53 ms | 985 µs | 886 µs | 12.7 ms | 10.1 ms | 10.2 ms |

On x86-64 the JIT sends every `SparsePages` access through a helper call, so
memory-heavy workloads gain much less from the JIT on sparse memory than on
contiguous memory.

Loading, startup, and copy-on-write:

| Operation | Median |
| --- | ---: |
| Parse and predecode the musl `hello` ELF | 456 µs |
| Load the same module from a `.risky` image | 1.14 ms |
| Instantiate a runtime from a parsed module | 18.7 µs |
| Instantiate from a snapshot | 39.7 ms |
| Run `hello` on an existing instance, reference | 19.2 µs |
| Run `hello` on an existing instance, predecoded | 19.1 µs |
| Parse, instantiate, and run musl `hello`, reference | 862 µs |
| Same, predecoded | 846 µs |
| Same, JIT with a cold in-memory cache | 3.4 ms |
| Same, JIT reusing a warm in-process cache | 831 µs |
| Same, JIT loading a warm on-disk cache | 1.98 ms |
| Cold start, JIT, no cache | 3.56 ms |
| Cold start, JIT, on-disk cache | 2.62 ms |
| Copy-on-write clone of 256 resident pages | 4.38 µs |
| First write to a shared 4 KiB page (copy fault) | 1.82 µs |
| Write to an unshared page | 18.1 ns |

Reproduce from the repository root after building the fixtures:

```sh
bash elfs/build.sh
cargo bench --locked -p risky-runtime --features linux,jit,sparse,typed,image-cache,snapshot --bench elfs
cargo bench --locked -p risky-runtime --features linux,jit,sparse,snapshot --bench cow
```

The `musl_hello` benchmarks also need `elfs/musl_hello/musl_hello`, which is
checked in. These are per-iteration times on one loaded host, not throughput
guarantees.

## Comparison with other RISC-V runtimes

The [comparison workspace](lab/runtime-comparisons/README.md) runs the same
seven bench fixtures under Risky, [libriscv](https://github.com/libriscv/libriscv)
0.3.0, [ckb-vm](https://github.com/nervosnetwork/ckb-vm) 0.24.15, and QEMU 8.2.2
user mode. Each engine's exit code is checked against Risky's reference
interpreter before it is timed. Every engine agreed on every fixture, except
that libriscv's interpreter build faults on `sha256_1mib`: it raises a machine
exception on the first read of that program's zero-file-size `.bss` segment,
which its binary-translation build and every other engine run correctly.

### Interpreters

These engines interpret guest code without generating host code. libriscv
is built without binary translation, so it uses its threaded-dispatch
interpreter. ckb-vm's `asm` engine is an interpreter whose dispatch loop is
written in assembly.

In process, each iteration builds a fresh machine from the ELF and runs it to
exit. Median milliseconds per run at `17c40d9`
([data](benchmarks/comparison-inprocess-interp.json)):

| Fixture | Risky reference | Risky predecoded | libriscv | ckb-vm Rust | ckb-vm asm |
| --- | ---: | ---: | ---: | ---: | ---: |
| `loop_int` | 24.1 | 14.8 | 3.39 | 21.5 | 5.45 |
| `loop_branch` | 9.41 | 4.47 | 1.01 | 6.43 | 1.64 |
| `memcpy` | 13.2 | 5.81 | 1.06 | 14.3 | 1.27 |
| `fib` | 282 | 133 | 25.5 | 304 | 30.7 |
| `sha256_1mib` | 1,677 | 779 | fails | 1,373 | 107 |
| `base64_decode` | 276 | 125 | 21.5 | 234 | 37.7 |
| `string_scan` | 703 | 334 | 57.9 | 567 | 72.8 |

Execution only, for an already constructed machine, median over 10 fresh
processes at `79b3518` ([data](benchmarks/comparison-processes-interp.json)):

| Fixture | Risky predecoded | libriscv | ckb-vm asm |
| --- | ---: | ---: | ---: |
| `loop_int` | 19.6 | 5.15 | 10.5 |
| `loop_branch` | 6.70 | 1.55 | 4.80 |
| `memcpy` | 9.10 | 1.60 | 4.25 |
| `fib` | 141 | 31.6 | 38.0 |
| `sha256_1mib` | 788 | fails | 115 |
| `base64_decode` | 132 | 28.0 | 45.7 |
| `string_scan` | 345 | 63.1 | 80.7 |

- libriscv's interpreter is 4.4 to 5.8 times faster than Risky's predecoded
  interpreter in process and 3.8 to 5.7 times faster in execution-only
  timing. ckb-vm's assembly interpreter is 2.7 to 7.3 and 1.4 to 6.9 times
  faster, respectively.
- Risky's predecoded interpreter is 1.4 to 2.5 times faster than ckb-vm's Rust
  interpreter, and 1.6 to 2.3 times faster than Risky's reference interpreter.
- The engines check memory differently. Risky checks each access against the
  region table and its permissions; libriscv was built with its default flat
  read-write arena (`RISCV_FLAT_RW_ARENA`). How much of the gap that explains
  has not been measured.

### Engines that generate host code

Fresh-process wall time, median over 10 processes. Risky's CLI keeps no code
cache between processes, so its JIT starts cold each time. libriscv's binary
translation compiles guest code with the host C compiler and caches it in
`/tmp`; it is shown with that cache warm and cold, from the run at `64dc870`
([data](benchmarks/comparison-processes-bintr.json)). The other columns are
from `79b3518`. The libriscv interpreter column is included for reference.

| Fixture | Risky JIT | QEMU user | libriscv translation, warm cache | libriscv translation, cold | libriscv interpreter |
| --- | ---: | ---: | ---: | ---: | ---: |
| `loop_int` | 5.41 | 4.01 | 2.09 | 39.1 | 7.60 |
| `loop_branch` | 2.10 | 3.03 | 2.24 | 38.6 | 3.89 |
| `memcpy` | 1.93 | 2.85 | 2.25 | 46.2 | 3.92 |
| `fib` | 26.1 | 18.8 | 9.31 | 73.6 | 31.4 |
| `sha256_1mib` | 36.1 | 15.0 | 21.3 | 530 | fails |
| `base64_decode` | 18.8 | 8.36 | 6.82 | 185 | 31.0 |
| `string_scan` | 26.0 | 18.2 | 13.3 | 64.4 | 67.1 |

- A cold libriscv translation run takes 39 to 530 ms, longer than a whole
  Risky JIT or QEMU run on every fixture, and it needs a C compiler on the
  host at run time.
- Without a warm cache, QEMU's JIT is the fastest engine on the four longer
  fixtures, 1.4 to 2.4 times faster than Risky's JIT.
- Risky's JIT is 1.2 to 2.6 times faster than libriscv's interpreter on
  every fixture both run, and faster than QEMU on `loop_branch` and
  `memcpy`.

### Conditions

Measured on 2026-11-24 on the host above. An unrelated job used about four
cores during the interpreter runs (load average 4 to 5). Rerunning `loop_int`
under the same load reproduced the interpreter results within 1 to 4%, while
Risky's JIT moved by 15%, so treat small JIT differences as noise. These are
single-threaded integer workloads; they do not measure floating point,
system-call-heavy code, or per-instance memory. QEMU user mode passes guest
system calls to the host kernel, and neither QEMU nor libriscv checks them
against a capability policy. Reproduce with:

```sh
bash elfs/build.sh bench
cargo bench --manifest-path lab/runtime-comparisons/Cargo.toml --bench compare
QEMU_RISCV64=/path/to/qemu-riscv64 python3 lab/runtime-comparisons/compare-processes.py --samples 10
# Binary translation instead of libriscv's interpreter:
cargo bench --manifest-path lab/runtime-comparisons/Cargo.toml --bench compare --features libriscv-binary-translation
QEMU_RISCV64=/path/to/qemu-riscv64 python3 lab/runtime-comparisons/compare-processes.py --samples 10 --libriscv-binary-translation
```

## Other benchmark harnesses

The same workspace also runs language runtimes under each engine with
`runtime_showdown`; those results are not recorded here.
