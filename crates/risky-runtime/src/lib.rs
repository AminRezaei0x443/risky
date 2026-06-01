//! risky-runtime: Module, Runtime, builder, run loop.
//!
//! M0 wires the reference interpreter ([`risky_core::step`]) to
//! [`risky_memory::ContigArena`] and [`risky_syscall::SyscallHandler`].
//! Engines, sparse pages, snapshots, and cancellation land in later
//! milestones.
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

#[cfg(feature = "experimental-async")]
mod async_run;
mod caps;
#[cfg(target_arch = "aarch64")]
mod jit;
mod limits;
mod module;
mod runtime;
mod tracer;
mod typed;

#[cfg(feature = "experimental-async")]
pub use async_run::Slice;
pub use caps::{
    Cap, CapCheck, CapDecision, CapMediator, Caps, DenyReason, FileOps, Manifest, ManifestError,
    Mediator, ModuleHash, NetTarget, PathPattern, RngSource,
};
pub use limits::{CancelToken, LimitState, Limits};
pub use module::{Module, ModuleConfig};
pub use runtime::{
    CALL_RETURN_SENTINEL, CallError, CallResult, CallTarget, Engine, HeapLayout, RunMode,
    RunOutcome, Runtime, RuntimeBuilder, RuntimeConfig, RuntimeError, Snapshot,
};
pub use risky_syscall::AllocError;
pub use tracer::Tracer;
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
#[cfg(target_arch = "aarch64")]
pub use jit::BlockStat;
