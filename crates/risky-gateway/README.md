# risky-gateway

MCP tool gateway for running signed Risky capsules.

The library translates capsule manifests into runtime capabilities and creates a fresh runtime for each tool call. The bundled CLI takes local capsule files and accepts any valid signing key. Embedders should configure the signer trust set and host policy when loading capsules.

From the repository root:

```sh
cargo run -p risky-gateway -- tool.capsule
```

See the [workspace README](https://github.com/AminRezaei0x443/risky#readme) and [security policy](https://github.com/AminRezaei0x443/risky/blob/main/SECURITY.md).
