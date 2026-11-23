# risky-experiments

Research implementations for scheduling, signals, network polling, and gas metering.

The models exercise possible runtime behavior independently of the production execution path. The scheduler is related to the finite futex models in `tools/tla`, and the signal-set code contains Kani proof harnesses. Run the crate's tests and use `cargo kani -p risky-experiments` for the signal-set properties.

From the repository root:

```sh
cargo test -p risky-experiments
```

See the [workspace README](https://github.com/AminRezaei0x443/risky#readme) and [security policy](https://github.com/AminRezaei0x443/risky/blob/main/SECURITY.md).
