# risky-gateway

Experimental MCP tool gateway for running signed Risky capsules.

The library converts capsule manifests into runtime capabilities and creates a fresh runtime for each tool call, with an audit chain of the run. Every run is bounded by `RunLimits`: by default 10^9 instructions (a smaller `Cycles` cap in the manifest lowers this), 100,000 syscalls, and 10 seconds of wall time. Guests see an empty virtual filesystem.

`mcp::Registry` fails closed. Declared capabilities are intersected with a host policy, by default `mcp::default_policy()`, which allows only `Cycles`, coarse `Time`, and `Rng`. Code-mode capsules sent by clients are refused until trusted signer keys are configured; `trust_any_signer` is an explicit development-only opt-in.

The bundled binary refuses to start without trusted signer keys from `--trust HEX`, `--trust-file PATH`, or `RISKY_GATEWAY_TRUSTED` (comma-separated), unless `--trust-any-signer` is passed. It configures no auth token.

From the repository root:

```sh
cargo run -p risky-gateway -- --trust <signer-key-hex> tool.capsule
```

See the [workspace README](https://github.com/AminRezaei0x443/risky#readme) and [security policy](https://github.com/AminRezaei0x443/risky/blob/main/SECURITY.md).
