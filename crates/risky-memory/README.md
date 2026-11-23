# risky-memory

Guest memory backends for Risky's interpreters and native engines.

`ContigArena` backs absolute guest addresses with a contiguous allocation and a region table. Map guest ranges explicitly and use `GuestMemory` methods for permission-checked access. The `sparse` feature adds `SparsePages`, with independently allocated 4 KiB pages and copy-on-write cloning. Loader methods may initialize bytes before execution and belong on the trusted host side.

From the repository root:

```sh
cargo test -p risky-memory --features sparse
```

See the [workspace README](https://github.com/AminRezaei0x443/risky#readme) and [security policy](https://github.com/AminRezaei0x443/risky/blob/main/SECURITY.md).
