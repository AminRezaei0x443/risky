# Benchmarks

These measurements describe the current Python and JavaScript examples. Each runs
three request records through a small JSON report and verifies the resulting
request count, total duration, and slowest route before accepting a sample.

## Latest measurements

Measured on 2026-11-23 with an AMD Ryzen 5 3600, Linux x86_64, and Rust 1.98.1.
Guests are CPython 3.12.3 and QuickJS-NG v0.11.0. Builds use Cargo's release profile.

| Guest | Engine | Median wall time | Observed range |
| --- | --- | ---: | ---: |
| Python | Fast interpreter | 7,416.700 ms | 7,387.478–7,453.510 ms |
| Python | Baseline JIT | 3,854.468 ms | 3,825.503–3,927.610 ms |
| JavaScript | Fast interpreter | 56.030 ms | 55.894–60.283 ms |
| JavaScript | Baseline JIT | 185.421 ms | 183.366–205.388 ms |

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
isolated from other workloads; its load average was about 3.5 during this run.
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

## Other benchmark harnesses

The runtime also includes Criterion benchmarks for ELF workloads, module loading,
code caches, typed calls, and copy-on-write instances. Build their guest fixtures
before running:

```sh
bash elfs/build.sh
cargo bench --locked -p risky-runtime --features linux,jit,sparse,typed,image-cache,snapshot --bench elfs
cargo bench --locked -p risky-runtime --features linux,jit,sparse,snapshot --bench cow
```

External emulator comparisons live in the separate
[comparison workspace](lab/runtime-comparisons/README.md). These harnesses are
available for further measurement; their results are not part of the table above.
