# risky-jit

Baseline native compilation for x86-64 and AArch64 hosts.

`compile_block` lowers a guest basic block to host machine code. `ExecMem` owns the resulting executable mapping. Use `risky-runtime` for dispatch, fault handling, and engine selection. Native execution, external code caches, and the experimental `cranelift` backend have separate assurance considerations.

From the repository root:

```sh
cargo test -p risky-jit
```

See the [workspace README](https://github.com/AminRezaei0x443/risky#readme) and [security policy](https://github.com/AminRezaei0x443/risky/blob/main/SECURITY.md).
