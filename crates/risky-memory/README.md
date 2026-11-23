# risky-memory

Guest memory backends for Risky's interpreters and native engines.

`ContigArena` backs one guest address window with a single zeroed host allocation and a table of mapped regions. Map guest ranges explicitly, then use `GuestMemory` methods for permission-checked access; accesses outside a mapped region, or without the needed permission, fault and leave memory unchanged. The `sparse` feature adds `SparsePages`, which allocates 4 KiB pages only when they are mapped and supports copy-on-write cloning. The `*_unchecked` methods and the `LoaderMemory` write ignore guest permissions so loaders can fill read-only and executable segments; call them only from trusted host code.

From the repository root:

```sh
cargo test -p risky-memory --features sparse
```

See the [workspace README](https://github.com/AminRezaei0x443/risky#readme) and [security policy](https://github.com/AminRezaei0x443/risky/blob/main/SECURITY.md).
