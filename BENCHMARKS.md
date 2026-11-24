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
0.3.0 with binary translation, [ckb-vm](https://github.com/nervosnetwork/ckb-vm)
0.24.15, and QEMU 8.2.2 user mode. Every engine's exit code is checked against
Risky's reference interpreter before a result counts; all engines agreed on
every fixture. Measured on 2026-11-24 on the host above, with a load average of
about 1 to 2.

**In process**, each iteration builds a fresh machine from the ELF and runs it
to exit. Risky's JIT cache is shared across iterations, and libriscv reads its
cached translations from `/tmp`, so both run warm. Median milliseconds per run
at `7572952` ([data](benchmarks/comparison-inprocess.json)):

| Fixture | Risky predecoded | Risky JIT | ckb-vm interpreter | ckb-vm asm | libriscv |
| --- | ---: | ---: | ---: | ---: | ---: |
| `loop_int` | 14.4 | 2.30 | 21.2 | 5.31 | 0.56 |
| `loop_branch` | 4.43 | 0.66 | 6.39 | 1.63 | 0.17 |
| `memcpy` | 5.74 | 0.54 | 14.3 | 1.24 | 0.34 |
| `fib` | 129 | 20.0 | 306 | 28.9 | 4.88 |
| `sha256_1mib` | 752 | 30.9 | 1,396 | 110 | 12.8 |
| `base64_decode` | 121 | 14.8 | 242 | 36.5 | 2.93 |
| `string_scan` | 329 | 23.5 | 603 | 70.0 | 7.56 |

**As fresh processes**, each sample starts a process, loads the ELF, and runs
it. Risky's CLI keeps no code cache between processes, so its JIT starts cold
every time. libriscv runs once with its translation cache warm and once with it
deleted. Median milliseconds over 10 processes at `64dc870`
([data](benchmarks/comparison-processes.json)):

| Fixture | Risky predecoded | Risky JIT | QEMU user | libriscv, warm cache | libriscv, cold | ckb-vm asm |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `loop_int` | 24.6 | 5.02 | 3.94 | 2.09 | 39.1 | 9.19 |
| `loop_branch` | 5.87 | 2.56 | 2.81 | 2.24 | 38.6 | 4.75 |
| `memcpy` | 7.15 | 1.70 | 1.99 | 2.25 | 46.2 | 4.38 |
| `fib` | 155 | 29.6 | 21.9 | 9.31 | 73.6 | 41.6 |
| `sha256_1mib` | 797 | 38.8 | 23.0 | 21.3 | 530 | 120 |
| `base64_decode` | 136 | 25.3 | 9.15 | 6.82 | 185 | 46.6 |
| `string_scan` | 355 | 32.8 | 17.6 | 13.3 | 64.4 | 82.9 |

**Execution only**, as reported by the harness for an already constructed
machine in a fresh process (median milliseconds):

| Fixture | Risky JIT | libriscv, warm cache | ckb-vm asm |
| --- | ---: | ---: | ---: |
| `loop_int` | 3.50 | 0.70 | 10.5 |
| `loop_branch` | 1.00 | 0.10 | 3.30 |
| `memcpy` | 0.70 | 0.20 | 3.95 |
| `fib` | 29.1 | 6.95 | 38.9 |
| `sha256_1mib` | 39.0 | 15.6 | 117 |
| `base64_decode` | 24.8 | 4.20 | 45.8 |
| `string_scan` | 30.7 | 10.9 | 79.8 |

What the numbers show:

- With warm translations, libriscv is the fastest engine in the in-process
  and execution-only measurements: 1.6 to 5 times faster than Risky's JIT in
  process and 2.5 to 10 times faster in execution-only timing. Its translations are
  compiled ahead of time by the host C compiler. With an empty cache, a
  libriscv process takes 39 to 530 ms, while a Risky JIT process takes 1.7
  to 39 ms.
- As fresh processes, QEMU's JIT is 1.35 to 2.8 times faster than Risky's JIT
  on the four longer fixtures. On the three shortest, Risky is faster on
  `loop_branch` and `memcpy` and 27% slower on `loop_int`. Risky's JIT also
  beats warm libriscv on `memcpy`.
- Risky's JIT is 1.4 to 3.6 times faster than ckb-vm's assembly engine, and
  Risky's predecoded interpreter is 1.4 to 2.5 times faster than ckb-vm's
  interpreter.

These are single-threaded integer workloads on one x86-64 host. They do not
measure floating point, system-call-heavy code, or per-instance memory use.
The engines also enforce different things: QEMU user mode passes guest system
calls to the host kernel, and neither QEMU nor libriscv checks them against a
capability policy. Reproduce with:

```sh
bash elfs/build.sh bench
cargo bench --manifest-path lab/runtime-comparisons/Cargo.toml --bench compare
QEMU_RISCV64=/path/to/qemu-riscv64 python3 lab/runtime-comparisons/compare-processes.py --samples 10 > benchmarks/comparison-processes.json
```

## Other benchmark harnesses

The same workspace also runs language runtimes under each engine with
`runtime_showdown`; those results are not recorded here.
