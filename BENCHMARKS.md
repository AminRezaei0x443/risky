# Benchmarks

All measurements were taken on one host: an AMD Ryzen 5 3600 (6 cores, 12
threads) running Linux 6.8 x86-64, with Rust 1.98.1 and Cargo's release
profile. Raw samples, versions, and source revisions are in
[`benchmarks/`](benchmarks/). These numbers describe this host; run the
commands in each section to measure your own.

## Terms

- **In process:** a new guest machine is created inside an already running
  process, as an application embedding Risky does for each tool call.
- **Fresh process:** one operating-system process per run, from process start
  to exit, as a command-line tool runs.
- **Cold:** no compiled code exists for the program yet, so the time includes
  compiling it. A Risky JIT run in a fresh process is always cold; QEMU
  translates every run.
- **Warm:** compiled code from an earlier run is reused. In process, Risky's
  JIT shares compiled blocks between instances through the `Module`. libriscv's
  binary translation caches compiled code on disk in `/tmp`.

Interpreters compile nothing, so they have no warm and cold cases.

## Summary

| Question | Result |
| --- | --- |
| Start, run, and exit a program that prints one line | Risky 1.46 ms and 2.4 MiB peak RSS; Firecracker 134 ms and 46.8 MiB |
| Create a guest instance in an existing process | Risky 17.7 µs; copy-on-write clone of a 256-page instance 4.3 µs |
| Interpreter speed | libriscv's interpreter is 4.3 to 5.9 times faster than Risky's predecoded interpreter; Risky's is 1.4 to 2.4 times faster than ckb-vm's Rust interpreter |
| JIT speed | In process, Risky's JIT is 1.2 to 2.5 times faster than libriscv's interpreter. As fresh processes, QEMU's JIT is 1.2 to 2.5 times faster than Risky's on the four longer fixtures |

## Risky and a microVM

[`lab/microvm-comparison`](lab/microvm-comparison/README.md) runs the same
workload, print one line and exit, as fresh processes in round-robin order.
Firecracker v1.18.0 boots its CI guest kernel (6.1) with one vCPU,
128 MiB of memory, Firecracker's recommended minimal boot
options, and an initramfs whose `/init` is a static x86-64 program; the guest's
reboot ends the process. Risky runs the `hello` RV64 fixture with the `risky`
CLI. Median of 20 runs at `183c70b`
([data](benchmarks/microvm.json)):

| Run | Wall time | Peak RSS |
| --- | ---: | ---: |
| Risky, predecoded interpreter | 1.46 ms | 2.4 MiB |
| Risky, JIT | 1.54 ms | 2.5 MiB |
| Firecracker, boot to exit | 134 ms | 46.8 MiB |
| Firecracker, restore a snapshot of a booted guest | 9.41 ms | 3.0 MiB |

The snapshot row measures process start until the restored VM is running. Its
guest is idle, and its memory is mapped from the snapshot file and paged in
only as the guest touches it, so the peak RSS of a guest that does work is
higher. Inside an application, Risky creates an instance in
17.7 µs, clones a 256-page instance
copy-on-write in 4.3 µs, and parses, creates, and
runs the musl `hello` program in 826.8 µs
([data](benchmarks/criterion.json)); Firecracker has no in-process equivalent.

This compares startup and memory, not execution speed: a microVM runs guest
code natively under hardware virtualization, while Risky emulates RISC-V, and
the two were not compared on compute-heavy work. Their isolation boundaries
also differ; see [security and assurance](SECURITY.md).

## Risky and other RISC-V runtimes

[`lab/runtime-comparisons`](lab/runtime-comparisons/README.md) runs seven
single-threaded integer fixtures under Risky, libriscv 0.3.0,
ckb-vm 0.24.15, and QEMU user mode
(8.2.2).
Engines run interleaved, round-robin, and every run's exit code must match
Risky's reference interpreter. libriscv's interpreter faults on `sha256_1mib`:
it raises a machine exception on the first read of that program's
zero-file-size `.bss` segment, so it has no result there.

### Interpreters

In process, median milliseconds per run at `f01c2eb`, with
the core clock at 4149 to 4200 MHz
([data](benchmarks/comparison-inprocess.json)):

| Fixture | Risky reference | Risky predecoded | libriscv | ckb-vm Rust | ckb-vm asm |
| --- | ---: | ---: | ---: | ---: | ---: |
| `loop_int` | 24.4 | 14.4 | 3.31 | 21.3 | 5.25 |
| `loop_branch` | 9.49 | 4.42 | 1.01 | 6.39 | 1.63 |
| `memcpy` | 13.4 | 5.74 | 1.03 | 13.6 | 1.21 |
| `fib` | 275 | 131 | 24.4 | 281 | 29.0 |
| `sha256_1mib` | 1,635 | 749 | fails | 1,369 | 115 |
| `base64_decode` | 270 | 121 | 20.5 | 228 | 37.9 |
| `string_scan` | 673 | 320 | 56.0 | 544 | 69.9 |

- libriscv's threaded interpreter is 4.3 to 5.9 times faster than
  Risky's predecoded interpreter, and ckb-vm's assembly interpreter is
  2.7 to 6.5 times faster.
- Risky's predecoded interpreter is 1.4 to 2.4 times faster than
  ckb-vm's Rust interpreter and 1.7 to 2.3 times faster than Risky's
  reference interpreter, which decodes every instruction.
- Risky checks every access against its region table and permissions;
  libriscv was built with its default flat read-write arena. How much of the
  gap that explains has not been measured.

### Engines that generate host code

Risky's JIT in process (warm) and as a fresh process (cold), against QEMU's
JIT and libriscv's interpreter. Median milliseconds at
`f01c2eb` ([in process](benchmarks/comparison-inprocess.json),
[fresh process](benchmarks/comparison-processes.json)):

| Fixture | Risky JIT, in process | Risky JIT, fresh process | QEMU user, fresh process | libriscv interpreter, fresh process |
| --- | ---: | ---: | ---: | ---: |
| `loop_int` | 2.28 | 5.00 | 4.41 | 7.12 |
| `loop_branch` | 0.656 | 2.59 | 3.53 | 3.67 |
| `memcpy` | 0.540 | 2.44 | 3.06 | 3.72 |
| `fib` | 19.6 | 29.1 | 24.9 | 32.3 |
| `sha256_1mib` | 30.4 | 39.2 | 22.0 | fails |
| `base64_decode` | 14.4 | 23.7 | 9.31 | 30.3 |
| `string_scan` | 22.8 | 31.6 | 17.7 | 64.5 |

- In process, Risky's JIT is 1.2 to 2.5 times faster than libriscv's
  interpreter on every fixture both run.
- As fresh processes, QEMU is 1.2 to 2.5 times faster than Risky's JIT
  on the four longer fixtures. On the three short ones, Risky's JIT is faster
  on `loop_branch` and `memcpy` and 14% slower on `loop_int`.

libriscv can also translate guest code to C and compile it with the host C
compiler. That mode is not included above because it needs a C compiler at
run time and compiling costs more than running these programs: a fresh
libriscv process with no cached translation takes 48 to 522 ms on these
fixtures, against 2.4 to 40.1 ms for a cold Risky JIT process. Once its
translations are cached, it is the fastest engine on most of them, at
2.5 to 21.7 ms per process
([data](benchmarks/comparison-processes-libriscv-translation.json)).

## Python and JavaScript examples

The [Python](examples/python/README.md) and
[JavaScript](examples/javascript/README.md) examples run CPython 3.12.3 and
QuickJS-NG v0.11.0 guests over three request records and check the JSON report
they print. Each sample is a fresh process, after one discarded warm-up
process, so JIT samples are cold. Five samples at `183c70b`
([data](benchmarks/languages.json)):

| Guest | Engine | Median | Range |
| --- | --- | ---: | ---: |
| Python | Predecoded interpreter | 7,413.8 ms | 7,404.7–7,465.5 ms |
| Python | JIT | 3,984.6 ms | 3,978.8–4,027.7 ms |
| JavaScript | Predecoded interpreter | 60.5 ms | 59.7–61.3 ms |
| JavaScript | JIT | 233.4 ms | 230.1–238.0 ms |

The JavaScript example is short enough that compiling dominates, so the JIT is
slower than the interpreter there.

```sh
python3 scripts/bench-languages.py --samples 5 > benchmarks/languages.json
```

## Runtime microbenchmarks

Criterion benchmarks of the runtime itself, in process, at
`183c70b` ([data](benchmarks/criterion.json)). Each value is
the median time per iteration.

| Workload | Reference | Predecoded | JIT | Reference, sparse | Predecoded, sparse | JIT, sparse |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Integer loop | 23.20 ms | 15.09 ms | 2.31 ms | 126.69 ms | 53.80 ms | 10.91 ms |
| Branch loop | 14.08 ms | 9.47 ms | 5.51 ms | 37.45 ms | 13.20 ms | 9.18 ms |
| Copy 1 MiB | 18.28 ms | 10.79 ms | 5.36 ms | 51.87 ms | 22.96 ms | 18.98 ms |
| Recursive fib(28) | 302.16 ms | 174.30 ms | 24.93 ms | 1177.08 ms | 631.41 ms | 545.95 ms |
| SHA-256 of 1 MiB | 1589.05 ms | 801.43 ms | 34.96 ms | 3831.85 ms | 1261.27 ms | 615.63 ms |
| Base64 decode, 1 KiB × 1,000 | 263.14 ms | 124.35 ms | 14.30 ms | 708.48 ms | 196.72 ms | 91.31 ms |
| String scan, 256 KiB × 100 | 636.39 ms | 339.94 ms | 23.34 ms | 2056.17 ms | 486.53 ms | 202.55 ms |
| 10,000 one-byte `write` calls | 1.49 ms | 954.6 µs | 869.9 µs | 11.67 ms | 9.39 ms | 9.47 ms |

On x86-64 the JIT sends every `SparsePages` access through a helper call, so
memory-heavy workloads gain less from the JIT on sparse memory.

| Operation | Median |
| --- | ---: |
| Parse and predecode the musl `hello` ELF | 443.5 µs |
| Load the same module from a `.risky` image | 1.10 ms |
| Create an instance from a parsed module | 17.7 µs |
| Create an instance from a snapshot | 38.65 ms |
| Run `hello` on an existing instance, reference interpreter | 18.2 µs |
| Run `hello` on an existing instance, predecoded interpreter | 18.1 µs |
| Parse, create, and run musl `hello`, reference interpreter | 826.8 µs |
| Same, predecoded interpreter | 825.4 µs |
| Same, JIT, cold | 3.33 ms |
| Same, JIT, warm in-process cache | 814.9 µs |
| Same, JIT, warm on-disk cache | 1.93 ms |
| JIT start with no cache | 3.47 ms |
| JIT start from an on-disk cache | 2.54 ms |
| Copy-on-write clone of 256 resident pages | 4.3 µs |
| First write to a shared 4 KiB page | 1.7 µs |
| Write to an unshared page | 17.9 ns |

```sh
bash elfs/build.sh
cargo bench --locked -p risky-runtime --features linux,jit,sparse,typed,image-cache,snapshot --bench elfs
cargo bench --locked -p risky-runtime --features linux,jit,sparse,snapshot --bench cow
```

## Method

- **Interleaving.** This host's cores run between 2.8 and 4.2 GHz depending
  on load elsewhere on the machine. Measured one after another, two engines
  can see different clocks, which looks like a difference between engines.
  The comparison harnesses therefore run engines round-robin, and the
  in-process harness records the core clock. Criterion runs one benchmark at a
  time, so use its numbers for one engine's trends rather than for comparing
  engines.
- **Correctness first.** Every compared run's exit code must match Risky's
  reference interpreter; engines that fail are reported, not timed.
- **Scope.** The fixtures are single-threaded integer programs. They do not
  measure floating point, system-call-heavy code, or many concurrent
  instances. QEMU user mode passes guest system calls to the host kernel, and
  neither QEMU nor libriscv checks them against a capability policy.

Reproduce the comparisons from the repository root:

```sh
bash elfs/build.sh
cargo run --release --manifest-path lab/runtime-comparisons/Cargo.toml --example interleaved > benchmarks/comparison-inprocess.json
QEMU_RISCV64=/path/to/qemu-riscv64 python3 lab/runtime-comparisons/compare-processes.py --samples 10 > benchmarks/comparison-processes.json
QEMU_RISCV64=/path/to/qemu-riscv64 python3 lab/runtime-comparisons/compare-processes.py --samples 10 --libriscv-binary-translation > benchmarks/comparison-processes-libriscv-translation.json
python3 lab/microvm-comparison/compare-firecracker.py --samples 20 > benchmarks/microvm.json
```
