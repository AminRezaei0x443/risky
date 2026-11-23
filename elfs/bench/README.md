# risky-bench

Bare RV64 workloads for engine and runtime measurements.

The fixtures cover arithmetic loops, branches, memory copies, string scanning, hashing, and typed guest calls. Build them before running the Criterion suites.

From the repository root:

```sh
bash elfs/build.sh bench
```
