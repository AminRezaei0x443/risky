//! Embedding API for running RV64GC user-space guest programs inside a Rust
//! host process.
//!
//! **Status:** beta, part of the experimental 0.9 series. The `cranelift` and
//! `experimental-async` features are experimental. Risky is not an
//! independently audited sandbox: the host process, its syscall handler and
//! filesystem adapters, and any native-code artifacts are inside the trust
//! boundary. Read the repository's `SECURITY.md` before running untrusted
//! guests.
//!
//! # Entry points
//!
//! - [`Module`] is a parsed, immutable ELF image ([`Module::from_elf`]). Parse
//!   once and instantiate many times.
//! - [`Runtime`] is one guest instance: CPU state, guest memory, a
//!   [`SyscallHandler`], cumulative limit counters, and a capability mediator.
//!   Construct it with [`Runtime::builder`] ([`RuntimeBuilder`]) or with
//!   [`Runtime::instantiate`] / [`Runtime::instantiate_with`] and a
//!   [`RuntimeConfig`].
//! - [`Runtime::run_engine`] runs the engine selected by
//!   [`RuntimeConfig::engine`] and returns a [`RunOutcome`].
//!   [`Runtime::run`] always uses the reference interpreter and
//!   [`Runtime::run_fast`] always uses the predecoded interpreter.
//! - [`Runtime::call`] calls a guest function by symbol or address and returns
//!   a [`CallResult`].
//! - [`Limits`] bounds retired instructions, syscalls, and wall time, and
//!   carries an optional [`CancelToken`].
//! - [`Caps`] lists the capabilities granted to the guest. A [`Manifest`]
//!   declares what the guest requires and is checked when the runtime is
//!   constructed.
//! - [`Tracer`] receives syscall, capability-decision, limit, and JIT events.
//!
//! # Quick start
//!
//! ```no_run
//! use risky_runtime::{Caps, Engine, Limits, Module, ModuleConfig, RunOutcome, Runtime};
//! use std::time::Duration;
//!
//! let bytes = std::fs::read("plugin.elf")?;
//! let module = Module::from_elf(bytes, &ModuleConfig::new())?;
//! let mut rt = Runtime::builder()
//!     .engine(Engine::best())
//!     // Default-deny. Grant only what the guest needs.
//!     .caps(Caps::empty())
//!     .limits(Limits {
//!         instruction_limit: 10_000_000,
//!         syscall_limit: 10_000,
//!         wall_deadline: Some(Duration::from_secs(2)),
//!         ..Limits::default()
//!     })
//!     .build(&module)?;
//! match rt.run_engine() {
//!     RunOutcome::Exited(code) => println!("exited with {code}"),
//!     RunOutcome::LimitReached(which) => eprintln!("limit reached: {which}"),
//!     other => eprintln!("stopped: {other:?}"),
//! }
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! Without the `linux` feature, [`DefaultHandler`] is
//! `risky_core::host::Deny`, which returns `-EPERM` for every syscall,
//! including `exit`. Such a guest can stop only by trapping, by reaching a
//! limit, or (under [`Runtime::call`]) by returning. Enable `linux` for the
//! supported Linux syscall subset, or supply your own handler:
//!
//! ```no_run
//! use risky_runtime::{
//!     Module, ModuleConfig, Runtime, SyscallContext, SyscallHandler, SyscallOutcome,
//! };
//!
//! /// Implements only Linux `exit` (93); every other call returns `-ENOSYS`.
//! struct ExitOnly;
//!
//! impl SyscallHandler for ExitOnly {
//!     fn dispatch(&mut self, ctx: SyscallContext<'_>) -> SyscallOutcome {
//!         if ctx.nr == 93 {
//!             return SyscallOutcome::Exit(ctx.args[0] as i32);
//!         }
//!         ctx.cpu.set_x(10, (-38i64) as u64); // a0 = -ENOSYS
//!         SyscallOutcome::Continue
//!     }
//! }
//!
//! let module = Module::from_elf(std::fs::read("plugin.elf")?, &ModuleConfig::new())?;
//! let mut rt = Runtime::builder()
//!     .linux_stack(false)
//!     .build_with(&module, ExitOnly)?;
//! let outcome = rt.run_engine();
//! # let _ = outcome;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! # Cargo features
//!
//! No feature is enabled by default. The default build provides the reference
//! and predecoded interpreters, contiguous guest memory, ELF loading, limits,
//! capability mediation, tracing, and the deny-all default handler.
//!
//! | Feature | Adds |
//! | --- | --- |
//! | `linux` | `LinuxLike` as [`DefaultHandler`], the Linux initial stack (argv, envp, auxv), and the brk/mmap layout. |
//! | `jit` | Baseline native JIT (`Engine::Jit`, `Runtime::run_jit`), per-module block caches, and the optional on-disk code cache. Native code is generated only on x86-64 and AArch64; on other targets `Engine::Jit` runs the predecoded interpreter. |
//! | `sparse` | `SparsePages` guest memory (`RuntimeBuilder::build_sparse_with`; `build_sparse` also needs `linux`). |
//! | `snapshot` | Implies `linux`. `Snapshot`, `Runtime::snapshot`, `Runtime::reset`, `Runtime::instantiate_from`, and, with `sparse`, copy-on-write `Runtime::instantiate_sparse_from`. |
//! | `typed` | `Runtime::typed_call`, the `HostInt`/`HostArg` marshalling traits, and `declare_calls!`. |
//! | `audit` | `SyscallAudit` and the hash-chained `AuditLog`. With `linux`, also the `replay` module. |
//! | `image-cache` | `Module::to_risky` and `Module::from_risky`. |
//! | `experimental-async` | Experimental. `Runtime::run_slice`, `run_async`, `call_async`, and `Slice`. |
//! | `cranelift` | Experimental. Implies `jit` and `image-cache`. On x86-64 only: the `aot` module, `ModuleConfig::with_aot_image`, and a trace/region tier inside `run_jit` that is off unless the `RISKY_TRACE` or `RISKY_REGION` environment variable is set. |
//!
//! # Limits
//!
//! Limit counters are cumulative over a runtime's lifetime: they persist
//! across `run*`, `call*`, and `run_slice` calls until
//! [`Runtime::reset_limits`] (or `Runtime::reset` with `snapshot`). The wall
//! clock starts when the runtime is constructed or its limits are reset, not
//! when each run starts.
//!
//! Limits are checked only at engine checkpoints. The reference interpreter
//! checks before every instruction. The predecoded interpreter checks every
//! 256 retired instructions and after each `ECALL`, so it can overshoot
//! `instruction_limit` by up to one batch. The JIT checks before each native
//! dispatch; a chain of linked native blocks can run up to
//! `risky_core::JIT_LINK_BUDGET` block transfers before returning, so it can
//! overshoot further. Wall deadlines and cancellation cannot interrupt a
//! blocking host callback. [`Limits::output_byte_limit`] is currently not
//! enforced. Guest memory size does not bound host-side allocations such as
//! module metadata, code caches, captured output, or audit logs.
//!
//! # Capabilities
//!
//! [`RuntimeConfig::caps`] defaults to [`Caps::empty`]. What the runtime
//! enforces during execution:
//!
//! - Each guest syscall number is mapped by [`syscall_required_cap`]. A call
//!   that maps to a capability kind the guest was not granted is not
//!   dispatched: the guest sees `-EPERM` in `a0` and continues, or, with
//!   [`RuntimeConfig::halt_on_cap_deny`], the run ends with
//!   [`RunOutcome::Halted`]. The mediator allows calls with no mapping.
//! - For `openat`, `unlinkat`, and the path form of `newfstatat`, the guest
//!   path, after [`normalize_guest_path`], must also be covered by one
//!   [`Cap::File`] grant whose [`FileOps`] include what the call needs
//!   (`openat`: read and/or write from its access mode, write for
//!   `O_CREAT`/`O_TRUNC`/`O_APPEND`, stat for `O_PATH`; `unlinkat`: write;
//!   `newfstatat`: stat). The call is denied if the path is not a
//!   NUL-terminated UTF-8 string of at most 4095 bytes, or is relative to a
//!   directory descriptor other than `AT_FDCWD`. Normalization is textual:
//!   symlinks inside a mounted host directory are not resolved. Reads and
//!   writes on already-open descriptors are not checked again.
//! - [`Runtime::host_alloc`] requires at least one [`Cap::Mem`] grant.
//!
//! The other scopes inside a capability (`Cap::Mem` ranges, [`Cap::Net`]
//! targets and ports, the `Cap::Spawn` allowlist, `Cap::Time` resolution,
//! `Cap::Rng` source, and the `Cap::Cycles` budget) are used only by
//! [`Manifest::validate`]; they are not applied to individual guest
//! operations. Use [`Limits`] for execution budgets, and confine resources in
//! the syscall handler and filesystem adapter (for example, a read-only
//! mount).
//!
//! # Threading
//!
//! - [`Module`] is `Send + Sync`. Clones are cheap (`Arc`-backed) and share
//!   the same predecoded code and JIT caches, so blocks compiled by one
//!   runtime are reused by the others.
//! - [`Runtime`] is `Send` when its handler is `Send` (as `LinuxLike` is).
//!   Execution takes `&mut self`, so one thread drives a runtime at a time.
//!   To run guests in parallel, create one runtime per thread from a shared
//!   module.
//! - [`RuntimeConfig`], [`Limits`], [`CancelToken`], and `Arc<dyn Tracer>`
//!   are `Send + Sync`. A [`CancelToken`] can be cancelled from any thread.

#![warn(missing_docs)]

#[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
pub mod aot;
#[cfg(feature = "experimental-async")]
mod async_run;
#[cfg(feature = "audit")]
mod audit;
#[cfg(feature = "audit")]
pub mod audit_chain;
mod caps;
#[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
mod jit;
mod limits;
mod module;
#[cfg(all(feature = "audit", feature = "linux"))]
pub mod replay;
mod runtime;
mod tracer;
#[cfg(feature = "typed")]
mod typed;

#[cfg(feature = "experimental-async")]
pub use async_run::Slice;
#[cfg(feature = "audit")]
pub use audit::{SyscallAudit, SyscallRecord, syscall_name};
#[cfg(feature = "audit")]
pub use audit_chain::{AuditEvent, AuditLog, AuditRecord, CapVerdict, verify_chain};
pub use caps::{
    Cap, CapCheck, CapDecision, CapMediator, Caps, DenyReason, FileOps, Manifest, ManifestError,
    Mediator, ModuleHash, NetTarget, PathPattern, RngSource, normalize_guest_path,
    syscall_required_cap,
};
pub use limits::{CancelToken, LimitState, Limits};
pub use module::{Module, ModuleConfig, ModuleError};
#[cfg(all(feature = "audit", feature = "linux"))]
pub use replay::{Recording, ReplayVerdict, record, replay};
pub use risky_core::host::AllocError;
#[cfg(feature = "snapshot")]
pub use runtime::Snapshot;
pub use runtime::{
    CALL_RETURN_SENTINEL, CallError, CallResult, CallTarget, DefaultHandler, Engine, HeapLayout,
    RunMode, RunOutcome, Runtime, RuntimeBuilder, RuntimeConfig, RuntimeError,
};
pub use tracer::{JitEdgeCount, JitEdgeProfiler, Tracer};
#[cfg(feature = "typed")]
pub use typed::{HostArg, HostArgs, HostInt, StagedArgs, TypedCallError, TypedCallResult};

/// Declare typed wrappers around guest functions.
///
/// Each declaration `fn name(args...) -> R;` generates a host function
/// `fn name(rt: &mut Runtime, module: &Module, args...) ->
/// Result<TypedCallResult<R>, TypedCallError>` that calls the guest symbol
/// named `name` through [`Runtime::typed_call`]. The return type defaults to
/// `()`. Argument types must implement [`HostArg`] (so [`HostInt`] types,
/// `&[u8]`, and `&str`); the return type must implement [`HostInt`].
/// Attributes and visibility on each declaration are passed through.
///
/// The generated wrappers take the default `Runtime<DefaultHandler,
/// ContigArena>`. For other handler or memory backends, call
/// [`Runtime::typed_call`] directly.
///
/// # Example
///
/// ```no_run
/// use risky_runtime::{Module, ModuleConfig, Runtime, TypedCallResult};
///
/// risky_runtime::declare_calls! {
///     /// Guest `u64 add_one(u64)`.
///     fn add_one(x: u64) -> u64;
///     pub fn classify(input: i32) -> bool;
/// }
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let module = Module::from_elf(std::fs::read("plugin.elf")?, &ModuleConfig::new())?;
/// let mut rt = Runtime::builder().build(&module)?;
/// match add_one(&mut rt, &module, 41)? {
///     TypedCallResult::Returned(v) => assert_eq!(v, 42),
///     other => return Err(format!("call did not return: {other:?}").into()),
/// }
/// # let _ = classify;
/// # Ok(())
/// # }
/// ```
#[cfg(feature = "typed")]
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
    () => {
        ()
    };
    ($t:ty) => {
        $t
    };
}
pub use risky_core::host::{SyscallContext, SyscallHandler, SyscallOutcome};
pub use risky_core::{ExitReason, Trap};
#[cfg(feature = "linux")]
pub use risky_syscall::LinuxLike;

/// Per-block JIT cache statistics returned by [`Module::jit_stats`].
#[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
pub use jit::BlockStat;
#[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
#[doc(hidden)]
pub use jit::fuzzing as jit_cache_fuzzing;

#[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
mod tracejit;

/// Memory backends that [`Runtime::run_engine`] can dispatch to the JIT.
#[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
pub use runtime::JitBackend;
