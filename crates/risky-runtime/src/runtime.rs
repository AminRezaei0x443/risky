//! Mutable instance state and the M0 run loop.

use crate::caps::{
    CapCheck, CapDecision, CapMediator, Caps, DenyReason, Manifest, ManifestError, Mediator,
};
use crate::limits::{LimitState, Limits};
use crate::module::Module;
use crate::tracer::Tracer;
#[cfg(feature = "jit")]
use risky_core::GuestMemory;
use risky_core::host::{AllocError, SyscallContext, SyscallHandler, SyscallOutcome, extract_args};
use risky_core::{
    Cpu64, ExitReason, LoaderMemory, Predecoded, StepOutcome, Trap, step, step_with_instr,
};
use risky_memory::ContigArena;
#[cfg(feature = "sparse")]
use risky_memory::SparsePages;
#[cfg(feature = "linux")]
use risky_syscall::LinuxLike;
#[cfg(feature = "linux")]
/// Default host adapter: Linux when enabled, otherwise deny all calls.
pub type DefaultHandler = LinuxLike;
#[cfg(not(feature = "linux"))]
/// Default host adapter: Linux when enabled, otherwise deny all calls.
pub type DefaultHandler = risky_core::host::Deny;

use std::sync::Arc;
use thiserror::Error;

/// How the run loop terminates.
#[derive(Clone, Debug)]
pub enum RunOutcome {
    /// Guest called the `exit` syscall with the carried code.
    Exited(i32),
    /// Guest hit a trap the runtime doesn't translate (illegal
    /// instruction, misaligned access, page fault, ECALL outside of
    /// userspace mode).
    Trapped(Trap),
    /// A [`Limits`] cap fired; the static string names which one.
    LimitReached(&'static str),
    /// Set only when running in test-runner mode: guest signalled via
    /// `tohost` magic memory location. Payload 1 = pass; otherwise the
    /// `(code >> 1)` failcode (where the spec encodes `(n << 1) | 1`).
    TestSignal {
        /// Raw `tohost` payload — encoded `(failcode << 1) | 1`; 1 == pass.
        raw: u64,
    },
    /// M12.11: the capability layer requested a hard abort — a gate
    /// returned [`CapDecision::Halt`] (e.g.
    /// [`RuntimeConfig::halt_on_cap_deny`] escalating a denial). The
    /// guest did **not** execute the offending syscall and the run
    /// stopped immediately; CPU/memory state is inspectable but the
    /// guest is mid-flight (PC still at the `ecall`).
    Halted(DenyReason),
}

/// How the run loop interprets `ECALL` and the `tohost` poll.
#[derive(Clone, Debug)]
pub enum RunMode {
    /// Linux-style userspace: ECALL goes to the syscall handler.
    Userspace,
    /// riscv-tests style: poll `tohost_addr` after each step; exit on non-zero.
    TestRunner {
        /// Guest address polled for the `tohost` payload.
        tohost_addr: u64,
    },
}

/// Which execution engine the high-level [`Runtime::run`] /
/// [`Runtime::call`] paths use. Selected via
/// [`RuntimeConfig::engine`] / [`RuntimeConfig::with_engine`].
///
/// The low-level `run_reference` / `run_fast` / `run_jit` methods
/// remain available directly; `Engine` just picks the default for
/// the ergonomic entry points.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Engine {
    /// Reference interpreter — slowest, simplest, always available.
    /// The conformance oracle.
    Reference,
    /// Predecoded fast interpreter — batched limit checks, no JIT.
    /// Available on all targets.
    Fast,
    /// Baseline JIT — fastest where a native backend is available.
    /// Falls back to the fast interpreter when `jit` is disabled or the host ISA is unsupported.
    Jit,
}

impl Engine {
    /// The best engine available on the build target: `Jit` on native
    /// JIT hosts, `Fast` elsewhere.
    #[must_use]
    pub fn best() -> Self {
        #[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
        {
            Engine::Jit
        }
        #[cfg(not(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64"))))]
        {
            Engine::Fast
        }
    }
}

/// Per-instance configuration for [`Runtime`]. Build via
/// [`RuntimeConfig::default`] + `with_*` setters, or use the
/// [`RuntimeBuilder`] chain (`Runtime::builder()`).
#[derive(Clone)]
pub struct RuntimeConfig {
    /// Total guest memory window. `[mem_base, mem_base + mem_size)`.
    pub mem_base: u64,
    /// Size of the guest memory window, in bytes.
    pub mem_size: usize,
    /// Resource limits (instruction count, syscall count, output bytes,
    /// wall deadline, cancellation token).
    pub limits: Limits,
    /// Stack region. Used only when `linux_stack` is true.
    pub stack_top: u64,
    /// Size of the stack region (descending from `stack_top`).
    pub stack_size: u64,
    /// Build a Linux-like initial stack with argv/envp/auxv.
    pub linux_stack: bool,
    /// argv passed to the guest. Default: `["program"]`.
    pub argv: Vec<Vec<u8>>,
    /// envp passed to the guest as `KEY=VAL` byte strings.
    pub envp: Vec<Vec<u8>>,
    /// HWCAP bits advertised via AT_HWCAP. Default: RV64IMAC.
    pub hwcap: u64,
    /// How the run loop interprets `ECALL` / `tohost` polling.
    pub mode: RunMode,
    /// Execution engine for the ergonomic [`Runtime::run`] /
    /// [`Runtime::call`] entry points. Default: [`Engine::best`]
    /// (Jit on aarch64, Fast elsewhere).
    pub engine: Engine,
    /// Optional observability sink. `None` (default) means no tracing
    /// overhead. Set via [`RuntimeConfig::with_tracer`].
    pub tracer: Option<Arc<dyn Tracer>>,
    /// Capabilities granted to the guest. **Default is [`Caps::empty`] —
    /// secure-by-default (M13.6)**: `host_alloc` and boundary-crossing
    /// syscalls (openat/connect/getrandom/…) are denied unless explicitly
    /// granted. Pre-M13 callers opt back into the old behavior with
    /// [`Caps::permissive_legacy`]; the conformance suite and bench fixtures
    /// do exactly that.
    pub caps: Caps,
    /// Plugin manifest — declares the capabilities the plugin requires.
    /// Validated against `caps` at instantiate time; mismatches fail
    /// fast with [`RuntimeError::ManifestUnsatisfied`]. Default is
    /// [`Manifest::empty`] (no requirements, no validation).
    pub manifest: Manifest,
    /// M12.11: escalate capability denials to a hard run abort. When
    /// `true`, a syscall the mediator denies ends the run with
    /// [`RunOutcome::Halted`] instead of returning `-EPERM` to the
    /// guest and continuing. Default `false` (soft-deny) — the guest
    /// keeps running and can handle the error like a real `EPERM`.
    pub halt_on_cap_deny: bool,
}

impl std::fmt::Debug for RuntimeConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuntimeConfig")
            .field("mem_base", &self.mem_base)
            .field("mem_size", &self.mem_size)
            .field("limits", &self.limits)
            .field("stack_top", &self.stack_top)
            .field("stack_size", &self.stack_size)
            .field("linux_stack", &self.linux_stack)
            .field("argv", &self.argv)
            .field("envp", &self.envp)
            .field("hwcap", &self.hwcap)
            .field("mode", &self.mode)
            .field("engine", &self.engine)
            .field("tracer", &self.tracer.as_ref().map(|_| "<tracer>"))
            .field("caps", &self.caps)
            .field("manifest", &self.manifest)
            .field("halt_on_cap_deny", &self.halt_on_cap_deny)
            .finish()
    }
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        let mem_size = 64 * 1024 * 1024;
        Self {
            mem_base: 0,
            mem_size,
            limits: Limits::default(),
            // Stack at top of the arena. Linker scripts typically place
            // .text at low addresses; programs run upward, stack grows down.
            stack_top: mem_size as u64,
            stack_size: 256 * 1024,
            linux_stack: cfg!(feature = "linux"),
            argv: vec![b"program".to_vec()],
            envp: Vec::new(),
            hwcap: risky_elf::HWCAP_IMAC,
            mode: RunMode::Userspace,
            engine: Engine::best(),
            tracer: None,
            caps: Caps::empty(),
            manifest: Manifest::empty(),
            halt_on_cap_deny: false,
        }
    }
}

impl RuntimeConfig {
    /// Fluent setter for the execution engine. Chains off
    /// [`RuntimeConfig::default`]:
    /// `RuntimeConfig::default().with_engine(Engine::Fast)`.
    #[must_use]
    pub fn with_engine(mut self, engine: Engine) -> Self {
        self.engine = engine;
        self
    }

    /// Fluent setter for an observability [`Tracer`]. Off by default.
    #[must_use]
    pub fn with_tracer(mut self, tracer: Arc<dyn Tracer>) -> Self {
        self.tracer = Some(tracer);
        self
    }

    /// Fluent setter for the granted [`Caps`]. Default:
    /// [`Caps::permissive_legacy`] (M13.1; enforcement lands in M13.2).
    #[must_use]
    pub fn with_caps(mut self, caps: Caps) -> Self {
        self.caps = caps;
        self
    }

    /// Fluent setter for the plugin [`Manifest`]. Validated against
    /// `caps` at instantiate. Default: [`Manifest::empty`] (no
    /// requirements declared).
    #[must_use]
    pub fn with_manifest(mut self, manifest: Manifest) -> Self {
        self.manifest = manifest;
        self
    }

    /// Fluent setter for [`halt_on_cap_deny`](Self::halt_on_cap_deny)
    /// (M12.11). `true` turns capability denials into hard run aborts.
    #[must_use]
    pub fn with_halt_on_cap_deny(mut self, halt: bool) -> Self {
        self.halt_on_cap_deny = halt;
        self
    }

    /// Fluent setter for resource limits.
    #[must_use]
    pub fn with_limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    /// Fluent setter for guest argv (each element a byte string).
    #[must_use]
    pub fn with_argv(mut self, argv: Vec<Vec<u8>>) -> Self {
        self.argv = argv;
        self
    }

    /// Fluent setter for guest envp (`KEY=VAL` byte strings).
    #[must_use]
    pub fn with_envp(mut self, envp: Vec<Vec<u8>>) -> Self {
        self.envp = envp;
        self
    }

    /// Fluent setter for the guest memory window size (bytes).
    #[must_use]
    pub fn with_mem_size(mut self, mem_size: usize) -> Self {
        self.mem_size = mem_size;
        self.stack_top = mem_size as u64;
        self
    }
}

/// Fluent builder for [`Runtime`]. The recommended construction path:
///
/// ```no_run
/// # use risky_runtime::{Engine, Runtime, Module, ModuleConfig};
/// # let bytes: Vec<u8> = vec![];
/// # let module = Module::from_elf(bytes, &ModuleConfig::new()).unwrap();
/// let mut rt = Runtime::builder()
///     .engine(Engine::Jit)
///     .mem_size(16 * 1024 * 1024)
///     .build(&module)
///     .unwrap();
/// ```
///
/// Each setter consumes and returns `self` so calls chain. The
/// terminal `.build(&module)` (or `.build_with` / `.build_sparse`)
/// constructs the runtime and returns ownership.
#[derive(Clone, Debug, Default)]
pub struct RuntimeBuilder {
    cfg: RuntimeConfig,
}

impl RuntimeBuilder {
    /// Equivalent to [`Runtime::builder`]; spell out a fresh builder
    /// from anywhere a `RuntimeBuilder` is in scope.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the execution engine (default: [`Engine::best`]).
    #[must_use]
    pub fn engine(mut self, e: Engine) -> Self {
        self.cfg.engine = e;
        self
    }

    /// Set resource limits (default: `Limits::default()`).
    #[must_use]
    pub fn limits(mut self, l: Limits) -> Self {
        self.cfg.limits = l;
        self
    }

    /// Set guest argv (default: `[b"program"]`).
    #[must_use]
    pub fn argv(mut self, argv: Vec<Vec<u8>>) -> Self {
        self.cfg.argv = argv;
        self
    }

    /// Set guest envp as `KEY=VAL` byte strings (default: empty).
    #[must_use]
    pub fn envp(mut self, envp: Vec<Vec<u8>>) -> Self {
        self.cfg.envp = envp;
        self
    }

    /// Set the guest memory window size in bytes (default: 64 MiB).
    /// Also pushes `stack_top` to the new ceiling.
    #[must_use]
    pub fn mem_size(mut self, n: usize) -> Self {
        self.cfg.mem_size = n;
        self.cfg.stack_top = n as u64;
        self
    }

    /// Set the guest memory base address (default: 0).
    #[must_use]
    pub fn mem_base(mut self, base: u64) -> Self {
        self.cfg.mem_base = base;
        self
    }

    /// Set the stack region size (default: 256 KiB).
    #[must_use]
    pub fn stack_size(mut self, n: u64) -> Self {
        self.cfg.stack_size = n;
        self
    }

    /// Toggle the Linux-style initial stack (argv/envp/auxv) setup.
    /// Default: on. Turn off for bare-metal entry without a libc.
    #[must_use]
    pub fn linux_stack(mut self, on: bool) -> Self {
        self.cfg.linux_stack = on;
        self
    }

    /// Set the HWCAP bits advertised via AT_HWCAP (default:
    /// `HWCAP_IMAC`).
    #[must_use]
    pub fn hwcap(mut self, hwcap: u64) -> Self {
        self.cfg.hwcap = hwcap;
        self
    }

    /// Set the run mode (default: `RunMode::Userspace`).
    #[must_use]
    pub fn mode(mut self, mode: RunMode) -> Self {
        self.cfg.mode = mode;
        self
    }

    /// Attach an observability tracer (default: none).
    #[must_use]
    pub fn tracer(mut self, t: Arc<dyn Tracer>) -> Self {
        self.cfg.tracer = Some(t);
        self
    }

    /// Grant capabilities. Default (M13.1):
    /// [`Caps::permissive_legacy`]; new code should construct via
    /// [`Caps::empty`] and grant explicitly. Enforcement lands in
    /// M13.2.
    #[must_use]
    pub fn caps(mut self, caps: Caps) -> Self {
        self.cfg.caps = caps;
        self
    }

    /// Declare the plugin [`Manifest`] (required capabilities). The
    /// granted caps are validated against this at `.build()` —
    /// missing kinds fail fast with
    /// [`RuntimeError::ManifestUnsatisfied`].
    #[must_use]
    pub fn manifest(mut self, manifest: Manifest) -> Self {
        self.cfg.manifest = manifest;
        self
    }

    /// M12.11: escalate capability denials to a hard run abort
    /// ([`RunOutcome::Halted`]) instead of a guest-visible `-EPERM`.
    /// Default: off (soft-deny).
    #[must_use]
    pub fn halt_on_cap_deny(mut self, halt: bool) -> Self {
        self.cfg.halt_on_cap_deny = halt;
        self
    }

    /// Replace the accumulated config wholesale. Useful when most of
    /// the config is held externally and the builder is just used for
    /// the final construction step.
    #[must_use]
    pub fn config(mut self, cfg: RuntimeConfig) -> Self {
        self.cfg = cfg;
        self
    }

    /// View the accumulated config without consuming the builder.
    #[must_use]
    pub fn current_config(&self) -> &RuntimeConfig {
        &self.cfg
    }

    /// Terminal step: construct a Runtime with the default
    /// `LinuxLike` handler + [`ContigArena`] backend.
    pub fn build(self, module: &Module) -> Result<Runtime, RuntimeError> {
        Runtime::instantiate(module, self.cfg)
    }

    /// Construct a Runtime with a custom syscall handler.
    pub fn build_with<H: SyscallHandler>(
        self,
        module: &Module,
        handler: H,
    ) -> Result<Runtime<H>, RuntimeError> {
        Runtime::instantiate_with(module, self.cfg, handler)
    }

    /// Construct a Runtime backed by [`SparsePages`] instead of the
    /// default [`ContigArena`].
    #[cfg(all(feature = "linux", feature = "sparse"))]
    pub fn build_sparse(
        self,
        module: &Module,
    ) -> Result<Runtime<LinuxLike, SparsePages>, RuntimeError> {
        Runtime::instantiate_sparse(module, self.cfg)
    }

    /// Construct a SparsePages-backed Runtime with a custom syscall
    /// handler.
    #[cfg(feature = "sparse")]
    pub fn build_sparse_with<H: SyscallHandler>(
        self,
        module: &Module,
        handler: H,
    ) -> Result<Runtime<H, SparsePages>, RuntimeError> {
        Runtime::instantiate_sparse_with(module, self.cfg, handler)
    }
}

/// A live guest instance. Holds CPU state, the memory backend `M`,
/// the syscall handler `H`, and per-Runtime caches (limit state,
/// JIT mirror, capability mediator). Construct via
/// [`Runtime::builder`] or the lower-level `instantiate*` constructors.
pub struct Runtime<H: SyscallHandler = DefaultHandler, M: LoaderMemory = ContigArena> {
    cpu: Cpu64,
    mem: M,
    /// Syscall handler — `LinuxLike` by default. Exposed so embedders
    /// can read handler-specific state (e.g. captured stdout from
    /// `LinuxLike`) after a run.
    pub syscalls: H,
    pub(crate) cfg: RuntimeConfig,
    tohost_addr: Option<u64>,
    /// Heap region layout for the LinuxLike handler. Computed once at load.
    pub layout: HeapLayout,
    /// Cumulative limit counters (retired/syscalls/output_bytes/wall_start).
    /// Persists across `run` / `run_slice` invocations so a budget set on
    /// [`RuntimeConfig::limits`] caps the total work the runtime does over
    /// its lifetime, not per call. Reset via [`Runtime::reset_limits`] or
    /// [`Runtime::reset`].
    limit_state: LimitState,
    /// Capability mediator built from [`RuntimeConfig::caps`] at
    /// instantiate time. Consulted by [`Runtime::host_alloc`] (M13.2);
    /// future M13.x will also gate syscalls through it.
    mediator: Arc<dyn Mediator>,
    /// Shared predecoded ops; cloned cheaply (Arc) per instance.
    predecoded: Arc<Predecoded>,
    /// Shared JIT block cache (per-Module). All Runtimes derived from
    /// the same Module hit the same cache; snapshot/reset cycles also
    /// preserve it. Both successes and failures are cached — the latter
    /// avoids re-attempting compile on every iteration of a block whose
    /// first op the codegen can't lower.
    #[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
    jit_cache: Arc<crate::jit::JitBlockCache>,
    /// Per-Runtime unsynchronized mirror of the shared cache. First
    /// dispatch for a PC pays the shared cache's `RwLock` cost; later
    /// dispatches in this Runtime hit the local map directly. Stores
    /// the raw `fn` pointer for one-load dispatch + an Arc to keep the
    /// backing JitEntry alive past any shared-cache evictions (we
    /// never evict in M6, but this is the safe pattern).
    #[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
    jit_local: std::collections::HashMap<u64, Option<JitLocalEntry>>,
    /// Module-shared hybrid AOT image. Only ContigArena dispatches it;
    /// missing PCs fall through to the ordinary baseline JIT.
    #[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
    aot_image: Option<Arc<crate::aot::InstalledAotImage>>,
}

#[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
#[derive(Clone)]
struct JitLocalEntry {
    /// Raw entry-point address. Cast to a backend-specific `extern
    /// "C" fn(*mut Cpu64, *mut M) -> u64` at dispatch time — the
    /// calling convention is identical across backends.
    fn_ptr: usize,
    /// Native linked entry. On x86_64 this may skip the resident-register
    /// prologue; on AArch64 it equals `fn_ptr`.
    linked_fn_ptr: usize,
    /// Whether `linked_fn_ptr` requires an active resident-register frame.
    resident_abi: bool,
    /// Holds the shared JitEntry alive so `fn_ptr` stays valid.
    #[allow(dead_code)]
    keepalive: Arc<crate::jit::JitEntry>,
}

/// Errors from `instantiate*` constructors.
#[derive(Debug, Error)]
pub enum RuntimeError {
    /// Invalid arena or stack geometry.
    #[error("invalid runtime memory layout")]
    InvalidLayout,
    /// Memory-backend error (mapping, permission, bounds).
    #[error("memory: {0:?}")]
    Mem(risky_core::MemFault),
    /// ELF loader error.
    #[error("load: {0}")]
    Load(#[from] risky_elf::LoadError),
    /// `stack_top` falls outside the configured memory window.
    #[error("stack top {stack_top:#x} above arena end {arena_end:#x}")]
    StackOutOfRange {
        /// Configured `stack_top`.
        stack_top: u64,
        /// Computed `mem_base + mem_size`.
        arena_end: u64,
    },
    /// Plugin manifest required a capability the host didn't grant.
    /// Caught at `instantiate` — the guest never runs.
    #[error("manifest unsatisfied: {0}")]
    ManifestUnsatisfied(#[from] ManifestError),
}

impl<H: SyscallHandler> Runtime<H, ContigArena> {
    /// Instantiate a runtime from a parsed module, with a custom syscall
    /// handler. Always backed by [`ContigArena`]; for SparsePages use
    /// `instantiate_sparse_with` with the `sparse` feature.
    pub fn instantiate_with(
        module: &Module,
        cfg: RuntimeConfig,
        syscalls: H,
    ) -> Result<Self, RuntimeError> {
        cfg.manifest.validate(&cfg.caps)?;
        environment::validate(&cfg)?;
        let mut mem = ContigArena::new(cfg.mem_base, cfg.mem_size);
        let (loaded, layout) = environment::load_memory(module, &cfg, &mut mem)?;

        let mut cpu = Cpu64::new();
        cpu.pc = if module.entry != 0 {
            module.entry
        } else {
            loaded.entry
        };
        if cfg.linux_stack {
            cpu.set_x(2, loaded.initial_sp); // sp = x2
        }
        if loaded.initial_tp != 0 {
            cpu.set_x(4, loaded.initial_tp); // tp = x4
        }

        let tohost_addr = match cfg.mode {
            RunMode::TestRunner { tohost_addr } => Some(tohost_addr),
            RunMode::Userspace => None,
        };

        // M25.1: configure the handler's brk/mmap region for EVERY
        // construction path (not just the LinuxLike-default `instantiate`).
        // Without this a custom handler saw `mmap_top = 0` and returned
        // `-4096` from guest `mmap` — which glibc-static uses as a valid
        // pointer, faulting early in startup.
        let mut syscalls = syscalls;
        syscalls.configure_layout(
            layout.program_break,
            layout.brk_max,
            layout.mmap_floor,
            layout.mmap_top,
        );

        Ok(Self {
            cpu,
            mem,
            syscalls,
            tohost_addr,
            layout,
            mediator: Arc::new(CapMediator::new(cfg.caps.clone())),
            cfg,
            limit_state: LimitState::new(),
            predecoded: module.predecoded.clone(),
            #[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
            jit_cache: module.jit_cache.clone(),
            #[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
            jit_local: std::collections::HashMap::new(),
            #[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
            aot_image: module.aot_image.clone(),
        })
    }
}

#[cfg(feature = "sparse")]
impl<H: SyscallHandler> Runtime<H, SparsePages> {
    /// Instantiate a runtime backed by [`SparsePages`] — supports `mmap`
    /// at arbitrary high guest addresses. Unlike the `ContigArena`
    /// flavor, this doesn't pre-allocate any host memory; pages appear
    /// only when the ELF loader / heap layout maps them.
    pub fn instantiate_sparse_with(
        module: &Module,
        cfg: RuntimeConfig,
        syscalls: H,
    ) -> Result<Self, RuntimeError> {
        cfg.manifest.validate(&cfg.caps)?;
        environment::validate(&cfg)?;
        let mut mem = SparsePages::new();
        let (loaded, layout) = environment::load_memory(module, &cfg, &mut mem)?;

        let mut cpu = Cpu64::new();
        cpu.pc = if module.entry != 0 {
            module.entry
        } else {
            loaded.entry
        };
        if cfg.linux_stack {
            cpu.set_x(2, loaded.initial_sp);
        }
        if loaded.initial_tp != 0 {
            cpu.set_x(4, loaded.initial_tp);
        }

        let tohost_addr = match cfg.mode {
            RunMode::TestRunner { tohost_addr } => Some(tohost_addr),
            RunMode::Userspace => None,
        };

        let mut syscalls = syscalls;
        syscalls.configure_layout(
            layout.program_break,
            layout.brk_max,
            layout.mmap_floor,
            layout.mmap_top,
        );

        Ok(Self {
            cpu,
            mem,
            syscalls,
            tohost_addr,
            layout,
            mediator: Arc::new(CapMediator::new(cfg.caps.clone())),
            cfg,
            limit_state: LimitState::new(),
            predecoded: module.predecoded.clone(),
            // SparsePages JIT (M10.6 → M11.9): use the Module's dedicated
            // SparsePages cache (`jit_cache_sparse`), compiled for
            // `BackendKind::SparsePages`. It is kept separate from the
            // ContigArena cache so a backend mismatch can never dispatch
            // wrong-backend code, but is now shared across SparsePages
            // instances of the same Module instead of being recompiled per
            // instance.
            #[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
            jit_cache: module.jit_cache_sparse.clone(),
            #[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
            jit_local: std::collections::HashMap::new(),
            #[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
            aot_image: None,
        })
    }
}

impl<H: SyscallHandler, M: LoaderMemory> Runtime<H, M> {
    /// Host-driven anonymous allocation in guest memory. Forwards to
    /// the syscall handler's [`SyscallHandler::host_alloc`] — for
    /// `LinuxLike` that carves `len` bytes (page-rounded up) of RW
    /// memory from the guest's mmap region. From the guest's view the
    /// buffer was just mmap'd by "someone" and handed to it.
    ///
    /// Pair with [`host_free`](Self::host_free) when the buffer is no
    /// longer needed. LIFO frees fully reclaim the address space; out-
    /// of-order frees leak until the runtime is reset.
    ///
    /// **M13.2 gating:** consults the capability [`Mediator`] before
    /// allocating. Returns [`AllocError::Denied`] when `Cap::Mem` is
    /// not granted by the runtime's [`Caps`].
    ///
    /// Custom handlers without an mmap-equivalent return
    /// [`AllocError::Unsupported`].
    pub fn host_alloc(&mut self, len: u64) -> Result<u64, AllocError> {
        let op = CapCheck::MemAlloc { len };
        let decision = self.mediator.check(op);
        if let Some(t) = &self.cfg.tracer {
            t.on_cap_check(&op, &decision);
        }
        match decision {
            CapDecision::Allow => self.syscalls.host_alloc(len),
            // Halt degrades to a deny here: host_alloc happens outside a
            // run, so there is nothing to abort (M12.11).
            CapDecision::Deny(_) | CapDecision::Halt(_) => Err(AllocError::Denied),
        }
    }

    /// Release an allocation made via [`host_alloc`](Self::host_alloc).
    /// LIFO with respect to other live host allocations.
    pub fn host_free(&mut self, addr: u64, len: u64) {
        self.syscalls.host_free(addr, len);
    }
}

impl<H: SyscallHandler, M: LoaderMemory> Runtime<H, M> {
    /// Read-only view of the guest CPU state (`x`/`f` registers, PC,
    /// CSRs, instret counter).
    pub fn cpu(&self) -> &Cpu64 {
        &self.cpu
    }

    /// Mutable view of the guest CPU state. Useful for setting up
    /// custom entry conditions before `run` / `run_slice`.
    pub fn cpu_mut(&mut self) -> &mut Cpu64 {
        &mut self.cpu
    }

    /// Mutable access to the backing memory. Embedders can scribble
    /// into guest memory directly with this — pair with `read_guest`
    /// / `write_guest` for permission-checked bulk ops.
    pub fn mem(&mut self) -> &mut M {
        &mut self.mem
    }

    /// Cumulative native AOT entries through this module-shared image.
    ///
    /// The counter is shared across runtimes instantiated from the same
    /// module. Zero means no image is installed or no covered PC ran yet.
    #[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
    #[must_use]
    pub fn aot_entries(&self) -> u64 {
        self.aot_image.as_ref().map_or(0, |image| image.entries())
    }

    /// Guest instructions retired in AOT code when `RISKY_AOT_STATS` is
    /// enabled before installing the module image.
    #[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
    #[must_use]
    pub fn aot_retired(&self) -> u64 {
        self.aot_image.as_ref().map_or(0, |image| image.retired())
    }

    /// Read `len` bytes from guest memory at `addr`. Requires `R`
    /// permission on every covered address. Returns a fresh `Vec<u8>`;
    /// for zero-copy reads use [`Runtime::mem`] directly.
    pub fn read_guest(&self, addr: u64, len: usize) -> Result<Vec<u8>, Trap> {
        let mut buf = vec![0u8; len];
        self.mem
            .read_bytes(addr, &mut buf)
            .map_err(|_| Trap::LoadFault {
                pc: self.cpu.pc,
                addr,
            })?;
        Ok(buf)
    }

    /// Write `src` to guest memory starting at `addr`. Requires `W`
    /// permission on every covered address.
    pub fn write_guest(&mut self, addr: u64, src: &[u8]) -> Result<(), Trap> {
        self.mem
            .write_bytes(addr, src)
            .map_err(|_| Trap::StoreFault {
                pc: self.cpu.pc,
                addr,
            })
    }

    /// Mutate the resource [`Limits`] in-place. Embedders use this to
    /// tighten or relax bounds between runs without rebuilding the
    /// whole `RuntimeConfig`.
    pub fn limits_mut(&mut self) -> &mut Limits {
        &mut self.cfg.limits
    }

    /// Handle a trapping `ECALL`. Returns `Some(outcome)` if the run
    /// should terminate (`Exit`), else `None` to continue. Routes via
    /// `mtvec` in test mode (matching M-mode hardware) or via the
    /// syscall handler in userspace mode.
    #[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
    fn handle_ecall(&mut self, epc: u64, state: &mut LimitState) -> Option<RunOutcome> {
        self.cpu.reservation = None;
        match self.cfg.mode {
            RunMode::TestRunner { .. } => {
                self.cpu.write_csr(0x341, epc);
                self.cpu.write_csr(0x342, 11);
                self.cpu.write_csr(0x343, 0);
                let mtvec = self.cpu.read_csr(0x305);
                self.cpu.pc = mtvec & !0x3u64;
                state.retired += 1;
                None
            }
            RunMode::Userspace => self.run_syscall(state),
        }
    }

    /// Persist a run-loop's [`LimitState`] back to the Runtime and
    /// update `cpu.instret` to match. Called at every exit point from
    /// `run` / `run_fast` / `run_jit` so cumulative counters carry
    /// across calls.
    #[inline]
    fn finalize_run_state(&mut self, state: &LimitState) {
        self.cpu.instret = state.retired;
        self.limit_state = state.clone();
    }

    /// Read-only view of the cumulative limit counters
    /// (retired/syscalls/output bytes/wall start). Updates after each
    /// `run` / `run_slice` invocation.
    pub fn limit_state(&self) -> &LimitState {
        &self.limit_state
    }

    /// Restart the budget without touching CPU or memory. Resets
    /// retired/syscalls/output_bytes to 0 and `wall_start` to now.
    /// Useful when an embedder wants to continue a guest past a hit
    /// `LimitReached` (e.g. with a freshly-granted budget) without
    /// snapshotting.
    pub fn reset_limits(&mut self) {
        self.limit_state = LimitState::new();
    }

    /// Fire the tracer's `on_limit` hook, if a tracer is attached.
    #[inline]
    fn trace_limit(&self, which: &str) {
        if let Some(t) = &self.cfg.tracer {
            t.on_limit(which);
        }
    }

    /// Fire the tracer's `on_syscall` hook, if a tracer is attached.
    #[inline]
    fn trace_syscall(&self, nr: u64, args: &[u64; 6]) {
        if let Some(t) = &self.cfg.tracer {
            t.on_syscall(nr, args);
        }
    }

    /// M13.5/M13.7: consult the capability mediator before a boundary-crossing
    /// syscall, firing the `on_cap_check` audit hook for the (single) final
    /// decision. M13.7 adds `openat` path-scope: even when the `File` *kind*
    /// is granted, the target path must match a granted `Cap::File` pattern.
    /// M12.11: when [`RuntimeConfig::halt_on_cap_deny`] is set, a `Deny` from
    /// either check escalates to `Halt` — the audit hook sees the final
    /// (escalated) decision.
    fn gate_syscall(&self, nr: u64, args: &[u64; 6]) -> CapDecision {
        let op = CapCheck::Syscall { nr, args: *args };
        let mut decision = self.mediator.check(op);
        if matches!(decision, CapDecision::Allow) && nr == 56 {
            // openat(dirfd, pathname, flags, mode): a1 is the path pointer.
            if let Some(path) = self.read_cstr(args[1]) {
                if !self.cfg.caps.allows_file_path(&path) {
                    decision = CapDecision::Deny(DenyReason::OutOfScope {
                        detail: format!("openat path `{path}` outside granted Cap::File scope"),
                    });
                }
            }
        }
        if self.cfg.halt_on_cap_deny {
            if let CapDecision::Deny(reason) = decision {
                decision = CapDecision::Halt(reason);
            }
        }
        if let Some(t) = &self.cfg.tracer {
            t.on_cap_check(&op, &decision);
        }
        decision
    }

    /// Read a NUL-terminated C string from guest memory (capped at 4096
    /// bytes). Returns `None` on a fault, non-UTF-8, or no terminator in range.
    fn read_cstr(&self, mut addr: u64) -> Option<String> {
        let mut bytes = Vec::new();
        for _ in 0..4096 {
            let b = self.mem.read_u8(addr).ok()?;
            if b == 0 {
                return String::from_utf8(bytes).ok();
            }
            bytes.push(b);
            addr = addr.wrapping_add(1);
        }
        None
    }

    /// Trace + capability-gate + dispatch one Userspace syscall. Shared by
    /// `run`, `run_fast`, and the JIT ecall path. Returns `Some(outcome)` when
    /// the run should end (guest exit), `None` to keep looping. On a
    /// capability denial the syscall is skipped and the guest sees `-EPERM`.
    fn run_syscall(&mut self, state: &mut LimitState) -> Option<RunOutcome> {
        state.syscalls += 1;
        let (nr, args) = extract_args(&self.cpu);
        self.trace_syscall(nr, &args);
        match self.gate_syscall(nr, &args) {
            CapDecision::Deny(_) => {
                // Capability denied: -EPERM in a0, step past the ecall, keep going.
                self.cpu.set_x(10, (-1i64) as u64);
                self.cpu.pc = self.cpu.pc.wrapping_add(4);
                state.retired += 1;
                return None;
            }
            CapDecision::Halt(reason) => {
                // M12.11 hard abort: the syscall does not execute; PC stays
                // at the ecall so the halt site is inspectable.
                self.finalize_run_state(state);
                return Some(RunOutcome::Halted(reason));
            }
            CapDecision::Allow => {}
        }
        let ctx = SyscallContext {
            cpu: &mut self.cpu,
            mem: &mut self.mem,
            nr,
            args,
        };
        match self.syscalls.dispatch(ctx) {
            SyscallOutcome::Continue => {
                self.cpu.pc = self.cpu.pc.wrapping_add(4);
                state.retired += 1;
                None
            }
            SyscallOutcome::Exit(code) => {
                self.finalize_run_state(state);
                Some(RunOutcome::Exited(code))
            }
        }
    }

    /// Run using the predecoded fast interpreter.
    ///
    /// Semantics are identical to [`Self::run`]; the only difference is the
    /// hot-path uses pre-decoded `Instr` slots and amortizes the limit /
    /// `tohost` checks across batches of `BATCH` retired instructions.
    /// Falls back to per-instruction `step_fast` (and ultimately `step`)
    /// when PC enters a non-predecoded region.
    pub fn run_fast(&mut self) -> RunOutcome {
        // Batch size for amortizing the outer-loop limit + tohost checks.
        // Tradeoff: larger = less overhead but coarser limit precision.
        // 256 retired insts is well below any realistic per-step deadline
        // budget (~µs at MIPS rates) and adds <1% overhead to small loops.
        const BATCH: u64 = 256;

        let mut state = self.limit_state.clone();
        let pre = self.predecoded.clone();
        let has_tohost = self.tohost_addr.is_some();
        loop {
            if let Some(name) = state.check(&self.cfg.limits) {
                self.finalize_run_state(&state);
                self.trace_limit(name);
                return RunOutcome::LimitReached(name);
            }
            if has_tohost
                && let Some(addr) = self.tohost_addr
                && let Ok(v) = self.mem.read_u64(addr)
                && v != 0
            {
                self.finalize_run_state(&state);
                return RunOutcome::TestSignal { raw: v };
            }

            // Inner batch: run up to BATCH instructions without rechecking
            // limits or tohost.
            let batch_end = state.retired + BATCH;
            let outcome = loop {
                if state.retired >= batch_end {
                    break StepOutcome::Ok;
                }
                let pc = self.cpu.pc;
                let (outcome, retired) = if let Some(slot) = pre.slot(pc) {
                    // Fused slots (length == 8) represent two original
                    // RISC-V instructions; count both for instret/limit
                    // accounting so the count matches the reference interp.
                    let n = if slot.length == 8 { 2 } else { 1 };
                    let r = step_with_instr(
                        &mut self.cpu,
                        &mut self.mem,
                        pc,
                        slot.instr,
                        u64::from(slot.length),
                    );
                    (r, n)
                } else {
                    (step(&mut self.cpu, &mut self.mem), 1)
                };
                match outcome {
                    StepOutcome::Ok => state.retired += retired,
                    other => break other,
                }
            };

            match outcome {
                StepOutcome::Ok => {} // batch exhausted, loop
                StepOutcome::Trapped(Trap::EnvCall { pc: epc }) => {
                    self.cpu.reservation = None;
                    match self.cfg.mode {
                        RunMode::TestRunner { .. } => {
                            self.cpu.write_csr(0x341, epc);
                            self.cpu.write_csr(0x342, 11);
                            self.cpu.write_csr(0x343, 0);
                            let mtvec = self.cpu.read_csr(0x305);
                            self.cpu.pc = mtvec & !0x3u64;
                            state.retired += 1;
                        }
                        RunMode::Userspace => {
                            if let Some(outcome) = self.run_syscall(&mut state) {
                                return outcome;
                            }
                        }
                    }
                }
                StepOutcome::Trapped(t) => {
                    self.finalize_run_state(&state);
                    return RunOutcome::Trapped(t);
                }
            }
        }
    }

    /// Run until exit, trap, limit, or test signal.
    pub fn run(&mut self) -> RunOutcome {
        let mut state = self.limit_state.clone();
        loop {
            if let Some(name) = state.check(&self.cfg.limits) {
                self.finalize_run_state(&state);
                self.trace_limit(name);
                return RunOutcome::LimitReached(name);
            }
            match step(&mut self.cpu, &mut self.mem) {
                StepOutcome::Ok => {
                    state.retired += 1;
                    if let Some(addr) = self.tohost_addr
                        && let Ok(v) = self.mem.read_u64(addr)
                        && v != 0
                    {
                        self.finalize_run_state(&state);
                        return RunOutcome::TestSignal { raw: v };
                    }
                }
                StepOutcome::Trapped(Trap::EnvCall { pc: epc }) => {
                    self.cpu.reservation = None;
                    match self.cfg.mode {
                        RunMode::TestRunner { .. } => {
                            // Bare-metal test convention: vector to mtvec
                            // with mepc/mcause/mtval set, like real M-mode.
                            self.cpu.write_csr(0x341, epc); // mepc
                            self.cpu.write_csr(0x342, 11); // mcause = ECALL from M
                            self.cpu.write_csr(0x343, 0); // mtval
                            let mtvec = self.cpu.read_csr(0x305);
                            // Direct mode: PC = mtvec & ~3. (Vectored mode
                            // would offset by cause * 4 for interrupts.)
                            self.cpu.pc = mtvec & !0x3u64;
                            state.retired += 1;
                        }
                        RunMode::Userspace => {
                            if let Some(outcome) = self.run_syscall(&mut state) {
                                return outcome;
                            }
                        }
                    }
                }
                StepOutcome::Trapped(t) => {
                    self.finalize_run_state(&state);
                    return RunOutcome::Trapped(t);
                }
            }
        }
    }

    /// Shared first half of [`call`](Self::call): resolve `target` to a
    /// PC, load up to 8 `u64` args into `a0..a7`, install
    /// [`CALL_RETURN_SENTINEL`] in `ra`, and set the entry PC.
    pub(crate) fn call_prepare(
        &mut self,
        module: &Module,
        target: CallTarget<'_>,
        args: &[u64],
    ) -> Result<(), CallError> {
        let pc = match target {
            CallTarget::Addr(a) => a,
            CallTarget::Symbol(name) => module
                .symbol(name)
                .ok_or_else(|| CallError::UnknownSymbol(name.to_string()))?,
        };
        // Argument registers a0..a7 = x10..x17.
        for (i, &arg) in args.iter().take(8).enumerate() {
            self.cpu.set_x(10 + i as u8, arg);
        }
        self.cpu.set_x(1, CALL_RETURN_SENTINEL); // ra
        self.cpu.pc = pc;
        Ok(())
    }

    /// Shared second half of [`call`](Self::call): map a [`RunOutcome`]
    /// into a [`CallResult`]. A fault fetching from the sentinel address
    /// means the guest `ret`-urned to us — the success case.
    pub(crate) fn call_finish(&self, outcome: RunOutcome) -> CallResult {
        match outcome {
            RunOutcome::Trapped(Trap::InstructionFault { pc }) if pc == CALL_RETURN_SENTINEL => {
                CallResult::Returned {
                    a0: self.cpu.x(10),
                    a1: self.cpu.x(11),
                }
            }
            RunOutcome::Trapped(t) => CallResult::Trapped(t),
            RunOutcome::Exited(c) => CallResult::Exited(c),
            RunOutcome::LimitReached(s) => CallResult::LimitReached(s),
            RunOutcome::Halted(r) => CallResult::Halted(r),
            RunOutcome::TestSignal { raw } => CallResult::Trapped(Trap::IllegalInstruction {
                pc: self.cpu.pc,
                raw: raw as u32,
            }),
        }
    }
}

// Engine-selectable run + call. On native-JIT hosts the backend must
// implement `JitBackend` so `Engine::Jit` can reach the backend's JIT
// path or an intentional temporary fallback. The two impls are mutually
// exclusive by `cfg`, so there is no overlap.
#[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
impl<H: SyscallHandler, M: JitBackend> Runtime<H, M> {
    /// Run using the engine selected by [`RuntimeConfig::engine`].
    ///
    /// `Reference` → [`run`](Self::run), `Fast` → [`run_fast`](Self::run_fast),
    /// `Jit` → [`run_jit`](Self::run_jit). For one-off engine choice
    /// without touching the config, call those methods directly.
    pub fn run_engine(&mut self) -> RunOutcome {
        match self.cfg.engine {
            Engine::Reference => self.run(),
            Engine::Fast => self.run_fast(),
            Engine::Jit => M::run_jit_for(self),
        }
    }

    /// Call a guest function and run it to completion under the
    /// configured [`Engine`]. Resolves `target` to a PC, places up to 8
    /// `u64` arguments in `a0..a7` (RISC-V calling convention), installs
    /// [`CALL_RETURN_SENTINEL`] in `ra`, and runs until the guest
    /// returns to the sentinel — at which point the fetch faults and we
    /// report [`CallResult::Returned`].
    ///
    /// Works with any handler `H` and either memory backend `M`. Other
    /// exits (exit syscall, trap, limit) surface as their own
    /// `CallResult` variants.
    pub fn call(
        &mut self,
        module: &Module,
        target: CallTarget<'_>,
        args: &[u64],
    ) -> Result<CallResult, CallError> {
        self.call_prepare(module, target, args)?;
        let outcome = self.run_engine();
        Ok(self.call_finish(outcome))
    }
}

#[cfg(not(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64"))))]
impl<H: SyscallHandler, M: LoaderMemory> Runtime<H, M> {
    /// Run using the engine selected by [`RuntimeConfig::engine`].
    /// `Engine::Jit` falls back to the fast interpreter on targets
    /// without a native JIT backend.
    pub fn run_engine(&mut self) -> RunOutcome {
        match self.cfg.engine {
            Engine::Reference => self.run(),
            Engine::Fast | Engine::Jit => self.run_fast(),
        }
    }

    /// Call a guest function and run it under the configured [`Engine`].
    /// See the native-JIT variant for full semantics. `Engine::Jit`
    /// runs via the fast interpreter here.
    pub fn call(
        &mut self,
        module: &Module,
        target: CallTarget<'_>,
        args: &[u64],
    ) -> Result<CallResult, CallError> {
        self.call_prepare(module, target, args)?;
        let outcome = self.run_engine();
        Ok(self.call_finish(outcome))
    }
}

/// Where to enter when calling a guest function via [`Runtime::call`].
#[derive(Debug, Clone)]
pub enum CallTarget<'a> {
    /// Absolute guest PC to jump to.
    Addr(u64),
    /// Symbol name; resolved against the [`Module`]'s symbol table.
    Symbol(&'a str),
}

/// Magic return-address installed in `ra` for [`Runtime::call`]. The
/// guest's eventual `ret` lands here and faults on instruction fetch,
/// which we interpret as a successful function return.
///
/// Chosen to be 8-byte aligned and unlikely to overlap any real mapping.
pub const CALL_RETURN_SENTINEL: u64 = 0xdead_beef_dead_be00;

/// Outcome of [`Runtime::call`].
#[derive(Debug, Clone)]
pub enum CallResult {
    /// Guest returned. `a0`/`a1` carry the return values per the RISC-V
    /// calling convention.
    Returned {
        /// First return-value register.
        a0: u64,
        /// Second return-value register (used for tuple returns).
        a1: u64,
    },
    /// Guest called `exit` mid-function.
    Exited(i32),
    /// Guest tripped a trap we don't translate to a return — illegal
    /// instr, misaligned, etc.
    Trapped(Trap),
    /// Hit a resource limit before returning.
    LimitReached(&'static str),
    /// The capability layer hard-aborted the call (M12.11) — see
    /// [`RunOutcome::Halted`].
    Halted(DenyReason),
}

/// Errors from [`Runtime::call`] before the guest runs (e.g. symbol
/// lookup). For runtime outcomes (`Exited`/`Trapped`/`LimitReached`),
/// see [`CallResult`].
#[derive(Debug, thiserror::Error)]
pub enum CallError {
    /// The requested symbol wasn't in the module's export table.
    #[error("symbol `{0}` not found in module")]
    UnknownSymbol(String),
}

impl From<ExitReason> for RunOutcome {
    fn from(value: ExitReason) -> Self {
        match value {
            ExitReason::Exited(c) => RunOutcome::Exited(c),
            ExitReason::Trap(t) => RunOutcome::Trapped(t),
            ExitReason::LimitReached(s) => RunOutcome::LimitReached(s),
            ExitReason::Ebreak => RunOutcome::Trapped(Trap::Breakpoint { pc: 0 }),
            ExitReason::TestSignal { code } => RunOutcome::TestSignal { raw: code as u64 },
        }
    }
}

#[cfg(not(feature = "linux"))]
impl Runtime<DefaultHandler> {
    /// Construct an interpreter instance with a deny-all host handler.
    pub fn instantiate(module: &Module, cfg: RuntimeConfig) -> Result<Self, RuntimeError> {
        Self::instantiate_with(module, cfg, DefaultHandler::default())
    }

    /// Start a builder with no implicit Linux environment.
    #[must_use]
    pub fn builder() -> RuntimeBuilder {
        RuntimeBuilder::new()
    }
}

mod environment;
pub use environment::HeapLayout;
#[cfg(feature = "linux")]
mod linux;
#[cfg(feature = "snapshot")]
pub use linux::Snapshot;
#[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
mod accelerated;
#[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
pub use accelerated::JitBackend;
