# risky-capsule

Signed guest packages, permission manifests, and host admission policy.

Use `SignedCapsule::from_bytes` to decode a package and `verify` with a trusted signer set to authenticate it. Use `policy::Policy` to evaluate the requested capabilities against host policy before running the guest. The capsule CLI supports local authoring and inspection.

From the repository root:

```sh
cargo test -p risky-capsule
```

See the [workspace README](https://github.com/AminRezaei0x443/risky#readme) and [security policy](https://github.com/AminRezaei0x443/risky/blob/main/SECURITY.md).
