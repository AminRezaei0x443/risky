# risky-runtime

The embedding API for loading and running RV64GC user-space guest programs inside a Rust host process. The crate is beta; the `cranelift` and `experimental-async` features are experimental.

Parse a guest once with `Module::from_elf`, configure an instance with `RuntimeBuilder` or `RuntimeConfig`, and call `run_engine` to run it with the selected engine. `run` always uses the reference interpreter. The default build has the reference and predecoded interpreters and a deny-all host handler, which also refuses `exit`. Enable `linux` for the supported Linux syscall subset, or pass a custom `SyscallHandler` for another guest ABI.

Capabilities start empty. During execution the runtime gates syscalls by capability kind and checks the normalized paths and operations of file syscalls; other scopes inside a capability are checked only when a manifest is validated. Limits are checked at engine checkpoints, so the predecoded interpreter and the JIT can overshoot the instruction limit, and no limit interrupts a blocking host call. `Limits::output_byte_limit` is not currently enforced.

Optional features: `linux`, `jit` (native code on x86-64 and AArch64), `sparse`, `snapshot`, `typed`, `audit`, `image-cache`, `experimental-async`, and `cranelift` (x86-64). The crate documentation describes each feature, the enforcement model, and the threading model. The repository README has a restricted filesystem example.

From the repository root:

```sh
cargo test -p risky-runtime --features linux
```

See the [workspace README](https://github.com/AminRezaei0x443/risky#readme) and [security policy](https://github.com/AminRezaei0x443/risky/blob/main/SECURITY.md).
