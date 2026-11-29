# risky-capsule

Signed guest packages, capability manifests, and host admission policy. Experimental: the container format and capability grammar may change incompatibly.

Use `SignedCapsule::from_bytes` to decode a package and `verify` with a non-empty trusted signer set to authenticate it; an empty set accepts any correctly signed capsule, including a self-signed one. Use `policy::Policy` to check or narrow the requested capabilities before running the guest. This crate enforces nothing at run time: `risky-gateway` converts the manifest into `risky-runtime` capabilities, and the runtime documentation describes what is enforced. The `capsule` binary supports key generation, authoring, signing, verification, and inspection.

From the repository root:

```sh
cargo test -p risky-capsule
```

See the [workspace README](https://github.com/AminRezaei0x443/risky#readme) and [security policy](https://github.com/AminRezaei0x443/risky/blob/main/SECURITY.md).
