//! Static assertions that pin down the threading model:
//!
//!   * `Module` is `Send + Sync`. One parsed program can be shared
//!     across any number of threads; each thread instantiates its own
//!     `Runtime` from the shared `Module`.
//!   * `Runtime` is `Send`. A runtime can be moved to another thread,
//!     but only one thread executes it at a time — execution mutates
//!     CPU + memory state. (It is intentionally **not** `Sync`.)
//!   * `RuntimeConfig` and `Tracer` are `Send + Sync` so the same
//!     config or observer can serve many runtimes / threads.
//!
//! Each `assert_*::<T>()` line is a compile-time check; if `T` ever
//! loses the required bound, this file stops compiling.

#[cfg(feature = "snapshot")]
use risky_runtime::Snapshot;
use risky_runtime::{CancelToken, Limits, Module, RunOutcome, Runtime, RuntimeConfig, Tracer};

const fn assert_send<T: Send>() {}
const fn assert_send_sync<T: Send + Sync>() {}

#[test]
fn threading_bounds() {
    // Shared, immutable state — must be Send + Sync.
    assert_send_sync::<Module>();
    assert_send_sync::<RuntimeConfig>();
    assert_send_sync::<Limits>();
    assert_send_sync::<CancelToken>();
    #[cfg(feature = "snapshot")]
    assert_send_sync::<Snapshot>();
    assert_send_sync::<RunOutcome>();

    // Tracer is Send + Sync by trait bound — a single observer can
    // serve many Runtimes / threads.
    assert_send_sync::<std::sync::Arc<dyn Tracer>>();

    // Runtime is Send (moveable across threads) but not Sync
    // (execution mutates Cpu64 + mem in place; only one thread at a
    // time owns it).
    assert_send::<Runtime>();
    // Intentionally NOT asserting `assert_sync::<Runtime>()`.
}
