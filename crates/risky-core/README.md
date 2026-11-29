# risky-core

RV64 CPU state, decoding, instruction execution, and guest memory and host-call contracts.

Use `Cpu64` with `step` for reference execution or with `step_fast` and a `Predecoded` image for cached decoding. Supply a `GuestMemory` implementation for guest bytes and a `SyscallHandler` for guest environment calls. The crate supports `no_std` with an allocator. The `jit` feature exposes metadata for native dispatch.

From the repository root:

```sh
cargo test -p risky-core
```

See the [workspace README](https://github.com/AminRezaei0x443/risky#readme) and [security policy](https://github.com/AminRezaei0x443/risky/blob/main/SECURITY.md).
