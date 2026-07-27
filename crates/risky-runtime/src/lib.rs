//! Embed [`Runtime`] and run user-space RV64GC plugins under a
//! sandbox.
//!
//! # Quick start
//!
//! ```no_run
//! use risky_runtime::{Engine, Limits, Module, ModuleConfig, Runtime};
//!
//! let bytes = std::fs::read("plugin.elf")?;
//! let module = Module::from_elf(bytes, &ModuleConfig::new())?;
//! let mut rt = Runtime::builder()
//!     .engine(Engine::best())
//!     .limits(Limits { instruction_limit: 10_000_000, ..Limits::default() })
//!     .build(&module)?;
//! let outcome = rt.run();
//! println!("{outcome:?}");
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! See [`declare_calls!`] for typed function calls, [`Tracer`] for
//! observability, [`Caps`] and [`Manifest`] for capability-based
//! sandboxing.
//!
//! # Stability
//!
//! As of `0.1.0` the embedding surface below is the committed API:
//!
//! - **Stable**: `Module`, `Runtime`, `RuntimeBuilder`,
//!   `RuntimeConfig`, `Limits`, `Engine`, `CallResult`,
//!   `TypedCallResult`, `declare_calls!`, the `Tracer` hooks, the
//!   `Caps` / `Cap` / `Manifest` / `Mediator` surface. Breaking
//!   changes here will bump the minor version.
//! - **Experimental** (gated behind the `experimental-async`
//!   feature): `Slice`, `Runtime::run_slice`, `Runtime::run_async`,
//!   `Runtime::call_async`. Public surface and limit semantics may
//!   change before this stabilizes.
//! - **Internal but `pub`**: items in `risky_jit::*` are re-exported
//!   for the diagnostic surface (e.g. [`BlockStat`]); they're not
//!   considered part of the embedding API.
//!
//! Re-exports from `risky-core` and `risky-syscall` (`Trap`,
//! `ExitReason`, `LinuxLike`, `SyscallContext`, `SyscallHandler`,
//! `SyscallOutcome`) are stable to the same extent as the crates
//! that own them.
//!
//! # Threading model
//!
//! - [`Module`] is `Send + Sync`. One parsed program — including its
//!   shared JIT block cache — can be wrapped in an `Arc` and shared
//!   across any number of threads. Cloning a `Module` is cheap (the
//!   ELF bytes, predecoded slots, and JIT cache are all `Arc`s) and
//!   the clone observes the **same** JIT cache, so blocks compiled
//!   by one runtime are reused by all others.
//! - [`Runtime`] is `Send` but **not** `Sync`. Execution mutates CPU
//!   and memory state in place; only one host thread may drive a
//!   given runtime at a time. To run many guests in parallel, spawn
//!   one runtime per thread from the shared module.
//! - [`RuntimeConfig`] and [`Tracer`] are `Send + Sync`. A single
//!   config template or observer can serve every runtime in the
//!   process.
//!
//! These bounds are pinned by `tests/send_sync.rs`; the
//! `tests/multi_instance.rs` stress test exercises the shared JIT
//! cache from multiple threads.

#![warn(missing_docs)]

#[cfg(feature = "experimental-async")]
mod async_run;
#[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
pub mod aot;
mod audit;
pub mod audit_chain;
pub mod replay;
mod caps;
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
mod jit;
mod limits;
pub mod gas;
mod module;
pub mod netpoll;
mod runtime;
pub mod sched;
pub mod signals;
mod tracer;
mod typed;

#[cfg(feature = "experimental-async")]
pub use async_run::Slice;
pub use caps::{
    Cap, CapCheck, CapDecision, CapMediator, Caps, DenyReason, FileOps, Manifest, ManifestError,
    Mediator, ModuleHash, NetTarget, PathPattern, RngSource, syscall_required_cap,
};
pub use limits::{CancelToken, LimitState, Limits};
pub use module::{Module, ModuleConfig, ModuleError};
pub use runtime::{
    CALL_RETURN_SENTINEL, CallError, CallResult, CallTarget, Engine, HeapLayout, RunMode,
    RunOutcome, Runtime, RuntimeBuilder, RuntimeConfig, RuntimeError, Snapshot,
};
pub use risky_syscall::AllocError;
pub use audit::{syscall_name, SyscallAudit, SyscallRecord};
pub use audit_chain::{AuditEvent, AuditLog, AuditRecord, CapVerdict, verify_chain};
pub use replay::{Recording, ReplayVerdict, record, replay};
pub use tracer::{JitEdgeCount, JitEdgeProfiler, Tracer};
pub use typed::{HostArg, HostArgs, HostInt, StagedArgs, TypedCallError, TypedCallResult};

/// Declare typed wrappers around guest function exports.
///
/// Each declaration generates a `fn` that takes a `&mut Runtime` and
/// a `&Module`, calls the guest symbol with the named arguments, and
/// returns a [`TypedCallResult`] of the declared return type
/// (defaulting to `()`). Argument and return types must implement
/// [`HostInt`].
///
/// # Example
///
/// ```ignore
/// risky_runtime::declare_calls! {
///     fn add_one(x: u64) -> u64;
///     fn square(x: u64) -> u64;
///     pub fn classify(input: i32) -> bool;
/// }
/// ```
///
/// The generated wrappers target the default
/// `Runtime<LinuxLike, ContigArena>`. For other handler/backend
/// combinations, call [`Runtime::typed_call`] directly.
#[macro_export]
macro_rules! declare_calls {
    (
        $(
            $(#[$attr:meta])*
            $vis:vis fn $name:ident (
                $( $arg:ident : $arg_ty:ty ),* $(,)?
            ) $( -> $ret:ty )? ;
        )*
    ) => {
        $(
            $(#[$attr])*
            $vis fn $name(
                rt: &mut $crate::Runtime,
                module: &$crate::Module,
                $( $arg: $arg_ty, )*
            ) -> ::core::result::Result<
                $crate::TypedCallResult<$crate::__decl_calls_ret_ty!($($ret)?)>,
                $crate::TypedCallError,
            > {
                $crate::Runtime::typed_call(
                    rt,
                    module,
                    ::core::stringify!($name),
                    ( $( $arg, )* ),
                )
            }
        )*
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __decl_calls_ret_ty {
    () => { () };
    ($t:ty) => { $t };
}
pub use risky_core::{ExitReason, Trap};
pub use risky_syscall::{LinuxLike, SyscallContext, SyscallHandler, SyscallOutcome};

/// Diagnostic surface for the JIT block cache — used by the M8
/// profiling spike to inspect per-block host-bytes/guest-ops ratios.
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
pub use jit::BlockStat;
