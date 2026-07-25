# M27.1 — static CPython AOT coverage audit

Captured 2026-07-25 on the static RV64GC CPython 3.12.3 fixture used by
M25/M26. This is the first gate for the practical hybrid architecture:
measure how much real CPython code can reach the existing wide Cranelift
lowering before building an artifact or changing Runtime dispatch.

## Result

| property | result |
|---|---:|
| executable `PT_LOAD` bytes | 4,367,019 |
| defined non-empty function symbols | 8,251 |
| unique `(address, size)` functions | 7,469 |
| union of symbol-described function bytes | 2,598,602 (59.51%) |
| completely decoded functions | 7,469 (100%) |
| completely supported functions | **7,062 (94.55%)** |
| decoded guest instructions | 905,511 |
| supported guest instructions | **899,512 (99.34%)** |
| conditional branches | 114,749 |
| direct calls/jumps | 101,866 |
| indirect calls/returns | 13,196 |
| syscall/breakpoint exits | 357 |

This substantially de-risks symbol-guided AOT: the integer/memory lowering
already covers nearly every static instruction in declared functions. The
407 functions rejected in full are concentrated around floating point,
atomics, and a small number of CSR operations. They can remain baseline-JIT
fallbacks without preventing a useful first artifact.

The 59.51% byte figure does **not** mean 40.49% of executed code is unknown.
It compares declared `STT_FUNC` ranges with the entire executable segment,
which also contains alignment, linker stubs, assembler labels with zero size,
and code not described by non-empty function symbols. Dynamic coverage must
be measured after installing the hybrid image.

## Main unsupported classes

| instruction | occurrences | affected functions |
|---|---:|---:|
| `Fld` | 2,290 | 175 |
| `Fsd` | 488 | 110 |
| `FmvDX` | 303 | 72 |
| `FmulD` | 292 | 66 |
| `AmoSwapW` | 235 | 138 |
| `FaddD` | 232 | 59 |
| `LrW` / `ScW` | 232 / 232 | 145 / 145 |

The complete histogram is retained in
`docs/bench/data/m27-cpython-aot-audit-2026-07-25.txt`.

## Implementation

- `risky-elf::Elf64::function_symbols` now exposes structured ELF symbol
  rows instead of forcing offline tooling to infer sizes and types from the
  legacy name/address map.
- `risky_runtime::aot::audit_module` de-duplicates aliases, unions overlapping
  symbol ranges, walks the real predecoded RV64GC slots, and separates
  explicit side-exit terminators from unsupported body operations.
- `aot_audit` is a reproducible example:

```sh
cargo run --release -p risky-runtime --features cranelift \
  --example aot_audit -- elfs/cpython/python-rv64
```

## What this proves—and does not

It proves that a hybrid AOT compiler can begin with thousands of complete
real CPython/glibc functions instead of a toy kernel. It does not prove those
functions are dynamically hot, that every indirect target is statically
known, or that compiling every eligible function is profitable.

The next stage therefore compiles symbol functions into independently
callable, multi-entry Cranelift units with:

- exact per-block fuel admission;
- existing `ContigArena` permission/bounds windows;
- side exits for syscalls, unsupported targets, and unsupported functions;
- a Runtime PC-to-native table that falls back to the baseline JIT.
