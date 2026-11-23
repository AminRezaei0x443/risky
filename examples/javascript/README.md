# JavaScript guest

Run [report.js](../../crates/risky-runtime/examples/guests/report.js) using a static RISC-V QuickJS-NG interpreter embedded in
Rust. The [launcher](../../crates/risky-runtime/examples/javascript.rs) passes the
script through `-e`, captures output, and checks the guest exit status. It exposes
no host filesystem and grants no network or process capability. It grants
allocation and clock access for interpreter initialization.

The build script requires git, CMake, make, and a RISC-V musl cross-compiler.
Set `CROSS` to the compiler prefix (including its trailing hyphen):

```sh
CROSS=/path/to/riscv64-linux-musl-cross/bin/riscv64-linux-musl- \
  bash elfs/runtimes/build-quickjs.sh
cargo run --release -p risky-runtime --features linux --example javascript
```

The script pins QuickJS-NG v0.11.0 to an exact source commit. A toolchain archive
is available from [musl.cc](https://musl.cc/); choose the RISC-V Linux cross-toolchain
appropriate for your build host. This recipe is validated with musl; other libc configurations need separate
compatibility checks.

Expected output:

```json
{"requests":3,"total_ms":84,"slowest_route":"/api/search"}
```

Enable native compilation, or supply an existing compatible guest:

```sh
cargo run --release -p risky-runtime --features linux,jit --example javascript
cargo run --release -p risky-runtime --features linux --example javascript -- /path/to/qjs-rv64
```

The launcher reserves a 256 MiB guest arena and uses the same finite instruction,
syscall, output, and cooperative deadline limits as the Python example. The source
is embedded with `include_str!`; editing it rebuilds the launcher. This is an
embedded QuickJS interpreter, not a Node.js environment.
