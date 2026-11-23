//! Standalone research models of guest facilities that `risky-runtime` does
//! not provide.
//!
//! **Status:** experimental and unpublished (`publish = false`). None of these
//! models is wired into `risky-runtime` or `LinuxLike`: the runtime does not
//! schedule threads, deliver signals, poll descriptors, mediate network
//! connections, or charge gas. The APIs exist to test the designs in
//! isolation and may change or be removed.
//!
//! - [`sched`]: a deterministic round-robin green-thread scheduler over
//!   scripted thread actions, with futex wait and wake.
//! - [`signals`]: signal sets, dispositions, masks, and an
//!   instruction-count timer.
//! - [`netpoll`]: in-memory pipes, eventfds, a readiness poller, and a
//!   capability-checked `connect` over an embedder-supplied dialer.
//! - [`gas`]: weighted instruction costs, a gas meter, and a check of
//!   capability sets for deterministic configurations.
//!
//! The finite TLA+ futex models in `tools/tla` describe the scheduler's
//! intended protocol, and the signal-set primitives have Kani harnesses
//! (`cargo kani -p risky-experiments`). Neither is mechanically linked to
//! this code beyond those harnesses.

pub mod gas;
pub mod netpoll;
pub mod sched;
pub mod signals;
