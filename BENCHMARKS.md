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

## Other benchmark harnesses

External emulator comparisons live in the separate
[comparison workspace](lab/runtime-comparisons/README.md). They were not run
for the measurements on this page.
