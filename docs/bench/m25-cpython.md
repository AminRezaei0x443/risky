# M25.1 — real CPython 3.12 under risky — report

**Goal (moonshot, `docs/roadmap-m25-moonshot.md`):** run the *real*
Python — CPython, not MicroPython — sandboxed on risky, matching host
output. **Achieved.**

## Result

A static RV64 **CPython 3.12.3** (cross-built, 24 MB) runs under risky
with its stdlib mounted through the M18 `HostDirFs` VFS:

```
$ python3 -S -c "print(6*7)"     →  42     (Exited(0), 74.5M instrs)
```

`tests/cpython_m25.rs` runs `print(6*7)` and a real script
(list-comprehension + `sorted` + `sum` + `str.join`) on **ref, fast, and
jit**, asserting output identical to host CPython. Both pass.

The interpreter, object model, comprehensions, sorting, string ops, and
frozen `importlib` bootstrap all work — this is the genuine article, not
an embedded fork.

The five-workload performance matrix is in
`docs/bench/m25-cpython-bench.md`: risky/jit reaches **325-333 MIPS** on
compute-heavy Python (7.5-7.8× over reference), while the Cranelift
experiment covers 44.9% of blocks but is currently 1.4-2.0× slower.
The report also includes libriscv interpreter/BT results, its required
`brk`/stdlib workarounds, the measured 653.7s first-translation cost,
and all 150 raw samples.

## Build

`elfs/cpython/build.sh` cross-compiles CPython for `riscv64-linux-gnu`,
static, `-march=rv64gc`. The static-link fight (CPython's 3.12 module
build system + glibc static) was the main build hurdle:

- Disabling external-lib extensions (`_ctypes`→libffi, `_ssl`→openssl, …)
  wasn't enough — the cross-linker **segfaults** building *shared* `.so`
  extension modules under `-static` (`-shared` + `-static` is
  contradictory).
- The `*static*` Setup.local directive doesn't reliably add modules to
  the link line in 3.12's new module system (undefined `PyInit_*`).
- **Resolution:** disable *every* optional extension module (Setup.local
  `*disabled*`), leaving only the always-static core built-ins. A
  minimal core interpreter — exactly what M25.1 needs — with zero `.so`
  links, so no segfault. `python-rv64` and the source tree are
  gitignored; reproduce with `build.sh`.

## Four risky bugs fixed en route

CPython is a far harder guest than MicroPython/QuickJS, and driving it
under risky (with qemu as the oracle for the same binary) surfaced four
real bugs — each fixed:

| # | Symptom | Root cause | Fix |
| --- | --- | --- | --- |
| 1 | Store fault at instret **1493**, addr ≈ `-2208` | `instantiate_with` (custom-handler path) never configured the brk/mmap region → `mmap_top=0` → guest `mmap` returned `-4096`, which glibc uses as a valid pointer | new `SyscallHandler::configure_layout` trait method, called from **every** construction path |
| 2 | `OSError: failed to make path absolute` | `getcwd` (nr 17) returned `-ENOSYS` | implemented `getcwd` (guest cwd = VFS root `/`) |
| 3 | Runs **20 billion** instrs, `MemoryError`/timeout | `getdents64` returned the *whole* directory every call → CPython's path scan looped forever | made `HostDirFs::readdir` stateful — entries once, then EOF |
| 4 | `OSError: [Errno 38] Function not implemented` | `fcntl` (nr 25) returned `-ENOSYS` on close-on-exec | implemented the fd-flag `fcntl` commands |

The progression tells the story: **1493 → 13.5M → 9.6B → 20.8M → 74.5M
instructions to a clean `42`.** Each fix peeled back one layer of a real
Python interpreter's startup.

## What this validates

- **M18 VFS under a real load.** CPython opens, stats, and directory-
  scans hundreds of stdlib files through the confined `HostDirFs` mount —
  the M18 file surface, exercised adversarially by a program that was
  not written for it. Bug #3 (getdents64 statefulness) is precisely the
  kind of gap only a real guest surfaces.
- **glibc-static works on risky.** A tiny `glibc_hello.c`
  (`printf("glibc hello %d", 6*7)`) runs cleanly (113k instrs, exit 0) —
  used to prove glibc bring-up and isolate bug #1 as CPython-specific
  (the early `mmap`).
- **All three engines.** ref/fast/jit each run CPython to identical
  output — the JIT correctly compiles a real interpreter's hot loops.

## Honest scope

This is the **interpreted** rung (M25.2 in the moonshot doc): CPython's
default bytecode VM, no guest code generation. The minimal build omits
optional C extensions (`_json`, `_socket`, `math`, …) — a `-c` script
using builtins + core stdlib works; scripts importing disabled modules
would need those built in. Threading (`_thread`/futex) isn't wired into
the run loop yet (M19 is the scheduler module, not yet in `Runtime`), so
multi-threaded Python is future work. But "**real CPython runs sandboxed
on risky**" — the moonshot's first named success — is done.
