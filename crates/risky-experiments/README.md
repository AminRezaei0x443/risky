# risky-experiments

Experimental, unpublished research models of scheduling, signals, network polling, and gas metering.

The models are not wired into `risky-runtime` or its Linux adapter; they test possible runtime designs in isolation. The scheduler follows the same protocol as the finite futex models in `tools/tla`, which are not mechanically linked to the code, and the signal-set code contains Kani proof harnesses. Run the crate's tests, and use `cargo kani -p risky-experiments` for the signal-set properties.

From the repository root:

```sh
cargo test -p risky-experiments
```

See the [workspace README](https://github.com/AminRezaei0x443/risky#readme) and [security policy](https://github.com/AminRezaei0x443/risky/blob/main/SECURITY.md).
