//! Mutable instance state and the M0 run loop.

use crate::caps::{
    CapCheck, CapDecision, CapMediator, Caps, DenyReason, Manifest, ManifestError, Mediator,
};
use crate::limits::{LimitState, Limits};
use crate::module::Module;
use crate::tracer::Tracer;
use risky_core::{
    Cpu64, ExitReason, GuestMemory, LoaderMemory, Perm, Predecoded, StepOutcome, Trap, step,
    step_with_instr,
};
use risky_elf::{LoadOptions, load_into};
use risky_memory::{ArenaSnapshot, ContigArena, SparsePages};
use risky_syscall::{
    AllocError, LinuxLike, LinuxLikeSnapshot, SyscallContext, SyscallHandler, SyscallOutcome,
    extract_args,
};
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
    /// Falls back to the fast interpreter on unsupported host ISAs.
    Jit,
}

impl Engine {
    /// The best engine available on the build target: `Jit` on native
    /// JIT hosts, `Fast` elsewhere.
    #[must_use]
    pub fn best() -> Self {
        #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
        {
            Engine::Jit
        }
        #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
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
            linux_stack: true,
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
    /// [`LinuxLike`] handler + [`ContigArena`] backend.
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
    pub fn build_sparse(
        self,
        module: &Module,
    ) -> Result<Runtime<LinuxLike, SparsePages>, RuntimeError> {
        Runtime::instantiate_sparse(module, self.cfg)
    }

    /// Construct a SparsePages-backed Runtime with a custom syscall
    /// handler.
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
pub struct Runtime<H: SyscallHandler = LinuxLike, M: LoaderMemory = ContigArena> {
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
    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    jit_cache: Arc<crate::jit::JitBlockCache>,
    /// Per-Runtime unsynchronized mirror of the shared cache. First
    /// dispatch for a PC pays the shared cache's `RwLock` cost; later
    /// dispatches in this Runtime hit the local map directly. Stores
    /// the raw `fn` pointer for one-load dispatch + an Arc to keep the
    /// backing JitEntry alive past any shared-cache evictions (we
    /// never evict in M6, but this is the safe pattern).
    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    jit_local: std::collections::HashMap<u64, Option<JitLocalEntry>>,
    /// Module-shared hybrid AOT image. Only ContigArena dispatches it;
    /// missing PCs fall through to the ordinary baseline JIT.
    #[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
    aot_image: Option<Arc<crate::aot::InstalledAotImage>>,
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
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

/// Where the heap, mmap region, and stack live in the arena.
#[derive(Clone, Copy, Debug)]
pub struct HeapLayout {
    /// Initial program break (top of `.bss`, page-aligned).
    pub program_break: u64,
    /// Upper bound for `brk` growth.
    pub brk_max: u64,
    /// Lower bound of the mmap bump region (== `brk_max`).
    pub mmap_floor: u64,
    /// Upper bound of the mmap bump region; `mmap` carves down from here.
    pub mmap_top: u64,
    /// Lowest address of the stack region.
    pub stack_base: u64,
    /// Top of the stack (initial `sp`).
    pub stack_top: u64,
}

/// Errors from `instantiate*` constructors.
#[derive(Debug, Error)]
pub enum RuntimeError {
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
    /// `instantiate_sparse_with` (M4 still WIP).
    pub fn instantiate_with(
        module: &Module,
        cfg: RuntimeConfig,
        syscalls: H,
    ) -> Result<Self, RuntimeError> {
        cfg.manifest.validate(&cfg.caps)?;
        let arena_end = cfg.mem_base + cfg.mem_size as u64;
        if cfg.linux_stack && cfg.stack_top > arena_end {
            return Err(RuntimeError::StackOutOfRange {
                stack_top: cfg.stack_top,
                arena_end,
            });
        }
        let mut mem = ContigArena::new(cfg.mem_base, cfg.mem_size);
        let opts = LoadOptions {
            page_size: module.page_size,
            setup_linux_stack: cfg.linux_stack,
            stack_top: cfg.stack_top,
            stack_size: cfg.stack_size,
            argv: cfg.argv.clone(),
            envp: cfg.envp.clone(),
            hwcap: cfg.hwcap,
        };
        let loaded = load_into(&module.bytes, &mut mem, &opts)?;

        // Lay out heap + mmap between .bss and the stack. Pre-map as RW.
        let layout = if cfg.linux_stack {
            let page = 0x1000u64;
            let program_break = (loaded.program_break + page - 1) & !(page - 1);
            let stack_base = cfg.stack_top - cfg.stack_size;
            let free = stack_base.saturating_sub(program_break);
            // Split: first 1/4 for brk heap, remainder for mmap.
            let brk_extent = (free / 4) & !(page - 1);
            let brk_max = program_break + brk_extent;
            let mmap_floor = brk_max;
            let mmap_top = stack_base & !(page - 1);
            if program_break < stack_base {
                // One big RW mapping for [program_break, stack_base).
                let len = (stack_base - program_break) as usize;
                if len > 0 {
                    mem.map(program_break, len, Perm::RW)
                        .map_err(RuntimeError::Mem)?;
                }
            }
            HeapLayout {
                program_break,
                brk_max,
                mmap_floor,
                mmap_top,
                stack_base,
                stack_top: cfg.stack_top,
            }
        } else {
            HeapLayout {
                program_break: loaded.program_break,
                brk_max: loaded.program_break,
                mmap_floor: 0,
                mmap_top: 0,
                stack_base: 0,
                stack_top: 0,
            }
        };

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
            #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
            jit_cache: module.jit_cache.clone(),
            #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
            jit_local: std::collections::HashMap::new(),
            #[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
            aot_image: module.aot_image.clone(),
        })
    }
}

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
        let mut mem = SparsePages::new();
        let opts = LoadOptions {
            page_size: module.page_size,
            setup_linux_stack: cfg.linux_stack,
            stack_top: cfg.stack_top,
            stack_size: cfg.stack_size,
            argv: cfg.argv.clone(),
            envp: cfg.envp.clone(),
            hwcap: cfg.hwcap,
        };
        let loaded = load_into(&module.bytes, &mut mem, &opts)?;

        let layout = if cfg.linux_stack {
            let page = 0x1000u64;
            let program_break = (loaded.program_break + page - 1) & !(page - 1);
            let stack_base = cfg.stack_top - cfg.stack_size;
            let free = stack_base.saturating_sub(program_break);
            let brk_extent = (free / 4) & !(page - 1);
            let brk_max = program_break + brk_extent;
            let mmap_floor = brk_max;
            let mmap_top = stack_base & !(page - 1);
            if program_break < stack_base {
                let len = (stack_base - program_break) as usize;
                if len > 0 {
                    mem.map(program_break, len, Perm::RW)
                        .map_err(RuntimeError::Mem)?;
                }
            }
            HeapLayout {
                program_break,
                brk_max,
                mmap_floor,
                mmap_top,
                stack_base,
                stack_top: cfg.stack_top,
            }
        } else {
            HeapLayout {
                program_break: loaded.program_break,
                brk_max: loaded.program_break,
                mmap_floor: 0,
                mmap_top: 0,
                stack_base: 0,
                stack_top: 0,
            }
        };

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
            #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
            jit_cache: module.jit_cache_sparse.clone(),
            #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
            jit_local: std::collections::HashMap::new(),
            #[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
            aot_image: None,
        })
    }
}

impl Runtime<LinuxLike, SparsePages> {
    /// SparsePages flavour of [`Runtime::instantiate`] (LinuxLike default).
    pub fn instantiate_sparse(module: &Module, cfg: RuntimeConfig) -> Result<Self, RuntimeError> {
        let mut rt = Self::instantiate_sparse_with(module, cfg, LinuxLike::new())?;
        let l = rt.layout;
        rt.syscalls
            .configure(l.program_break, l.brk_max, l.mmap_floor, l.mmap_top);
        Ok(rt)
    }

    /// M17.3: spawn a fresh Runtime from `template`, sharing its memory
    /// image **copy-on-write**. No page bytes are copied and `load_into`
    /// does not re-run — the new instance holds the same page buffers
    /// (via [`SparsePages::cow_clone`]) and the first write to any
    /// shared page copies just that 4 KiB page.
    ///
    /// This is the many-instance path: instantiate one template (or run
    /// it to a warmed-up state first), then `instantiate_sparse_from`
    /// per plugin invocation. N instances of the same image cost ~one
    /// image of host RAM until they diverge.
    ///
    /// CPU state, heap layout, and `LinuxLike` handler state (brk /
    /// mmap cursor / fd table modulo `dyn` vfs — see
    /// [`LinuxLikeSnapshot`]) are cloned from the template. The
    /// cumulative [`LimitState`] starts fresh; the JIT caches are the
    /// Module-shared ones, so spawned instances pay zero cold-start
    /// compiles for already-hot blocks.
    ///
    /// The `module` must be the same Module (or a clone) the template
    /// was instantiated from — it supplies predecoded code + JIT cache.
    pub fn instantiate_sparse_from(module: &Module, template: &Self) -> Self {
        let mut syscalls = LinuxLike::new();
        syscalls.restore_from(&template.syscalls.snapshot());
        Self {
            cpu: template.cpu.clone(),
            mem: template.mem.cow_clone(),
            syscalls,
            tohost_addr: template.tohost_addr,
            layout: template.layout,
            mediator: Arc::clone(&template.mediator),
            cfg: template.cfg.clone(),
            limit_state: LimitState::new(),
            predecoded: module.predecoded.clone(),
            #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
            jit_cache: module.jit_cache_sparse.clone(),
            #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
            jit_local: std::collections::HashMap::new(),
            #[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
            aot_image: None,
        }
    }
}

impl<H: SyscallHandler, M: LoaderMemory> Runtime<H, M> {
    /// Host-driven anonymous allocation in guest memory. Forwards to
    /// the syscall handler's [`SyscallHandler::host_alloc`] — for
    /// [`LinuxLike`] that carves `len` bytes (page-rounded up) of RW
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

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
impl<H: SyscallHandler> Runtime<H, ContigArena> {
    /// Run using the baseline JIT, falling back to the reference
    /// interpreter for unsupported instructions and traps.
    ///
    /// The JIT compiles one basic block at a time on demand, caches the
    /// native code per `start_pc`, and dispatches by looking up `cpu.pc`
    /// in the cache. Unsupported ops (JALR, ECALL, FP, ...) cause the
    /// block to exit; the runtime then takes one interpreter step and
    /// re-enters the JIT lookup loop.
    ///
    /// Native-JIT host + ContigArena only. Other backends should use
    /// [`run_fast`](Self::run_fast) until their backend lands.
    pub fn run_jit(&mut self) -> RunOutcome {
        let mut state = self.limit_state.clone();
        let pre = self.predecoded.clone();
        // M24.5: the trace JIT (opt-in via RISKY_TRACE) records hot loops and
        // runs them as one Cranelift function. Engine state is a run-local so
        // this needs no struct/constructor changes.
        #[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
        let mut tracejit = tracejit::TraceEngine::new();
        loop {
            if let Some(name) = state.check(&self.cfg.limits) {
                self.finalize_run_state(&state);
                self.trace_limit(name);
                return RunOutcome::LimitReached(name);
            }
            if let Some(addr) = self.tohost_addr
                && let Ok(v) = self.mem.read_u64(addr)
                && v != 0
            {
                self.finalize_run_state(&state);
                return RunOutcome::TestSignal { raw: v };
            }

            let pc = self.cpu.pc;
            let pre_instret = self.cpu.instret;
            #[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
            let native_fuel = if self.cfg.limits.instruction_limit == 0 {
                u64::MAX
            } else {
                self.cfg
                    .limits
                    .instruction_limit
                    .saturating_sub(state.retired)
            };
            #[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
            let aot_stop = self.aot_image.as_ref().and_then(|image| {
                // SAFETY: `run_jit` exclusively owns both mutable fields for
                // the complete native call. The module validated and
                // installed this image against the exact guest ELF.
                unsafe { image.dispatch(pc, &raw mut self.cpu, &raw mut self.mem, native_fuel) }
            });
            #[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
            let stop_code = aot_stop
                .or_else(|| {
                    if tracejit.should_poll(&self.cpu) {
                        tracejit.run_or_form(&mut self.cpu, &mut self.mem, &pre, pc, native_fuel)
                    } else {
                        None
                    }
                })
                .or_else(|| self.dispatch_jit(&pre, pc));
            #[cfg(not(all(feature = "cranelift", target_arch = "x86_64")))]
            let stop_code = self.dispatch_jit(&pre, pc);
            let retired_now = self.cpu.instret.wrapping_sub(pre_instret);
            state.retired = state.retired.wrapping_add(retired_now);

            match stop_code {
                Some(risky_jit::STOP_NEXT_BLOCK) => {}
                #[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
                Some(risky_jit::STOP_FUEL) => {
                    self.finalize_run_state(&state);
                    self.trace_limit("instruction_limit");
                    return RunOutcome::LimitReached("instruction_limit");
                }
                Some(risky_jit::STOP_FAULT) => {
                    // A JIT load/store helper set cpu.pending_trap.
                    // Consume it and surface as a precise trap.
                    let trap = self
                        .cpu
                        .take_pending_trap()
                        .expect("STOP_FAULT without pending_trap");
                    self.finalize_run_state(&state);
                    return RunOutcome::Trapped(trap);
                }
                Some(risky_jit::STOP_UNSUPPORTED) | None => {
                    match step(&mut self.cpu, &mut self.mem) {
                        StepOutcome::Ok => {
                            state.retired = state.retired.wrapping_add(1);
                        }
                        StepOutcome::Trapped(Trap::EnvCall { pc: epc }) => {
                            if let Some(out) = self.handle_ecall(epc, &mut state) {
                                return out;
                            }
                        }
                        StepOutcome::Trapped(t) => {
                            self.finalize_run_state(&state);
                            return RunOutcome::Trapped(t);
                        }
                    }
                }
                Some(_unknown) => {
                    return RunOutcome::Trapped(Trap::IllegalInstruction { pc, raw: 0 });
                }
            }
        }
    }

    /// Look up or compile a block for `pc`. Returns the JIT's stop code,
    /// or `None` if compilation produced no useful block (caller falls
    /// back to interp). Hot path: read the `fn` pointer directly from
    /// the per-Runtime mirror (one HashMap lookup, no Arc deref).
    /// Cold path: shared `jit_cache` (RwLock + compile + Arc insert).
    fn dispatch_jit(&mut self, pre: &Predecoded, pc: u64) -> Option<u64> {
        let (fn_ptr, linked_fn_ptr, resident_abi, hit) = match self.jit_local.entry(pc) {
            std::collections::hash_map::Entry::Occupied(e) => {
                let local = e.into_mut().as_ref()?;
                (local.fn_ptr, local.linked_fn_ptr, local.resident_abi, true)
            }
            std::collections::hash_map::Entry::Vacant(slot) => {
                let local = self
                    .jit_cache
                    .get_or_compile(
                        pre,
                        pc,
                        risky_jit::BackendKind::ContigArena,
                        self.cfg.tracer.as_deref(),
                    )
                    .map(|arc| JitLocalEntry {
                        fn_ptr: arc.entry,
                        linked_fn_ptr: arc.linked_entry,
                        resident_abi: arc.resident_abi,
                        keepalive: arc,
                    });
                let local = slot.insert(local).as_ref()?;
                (local.fn_ptr, local.linked_fn_ptr, local.resident_abi, false)
            }
        };
        if let Some(t) = &self.cfg.tracer {
            t.on_jit_dispatch(pc, hit);
        }
        // Refill the IBC bucket for this `pc` so a subsequent JALR
        // miss to this same target finds the entry inline. The helper
        // is shared conceptually with both native emitters: discard the
        // always-zero RV64GC alignment bit before applying the mask.
        let bucket = risky_core::cpu::ibc_bucket(pc);
        self.cpu.ibc[bucket] = risky_core::cpu::IbcEntry {
            target_pc: pc,
            entry: fn_ptr as u64,
        };
        self.cpu.resident_ibc[bucket] = if resident_abi {
            risky_core::cpu::IbcEntry {
                target_pc: pc,
                entry: linked_fn_ptr as u64,
            }
        } else {
            risky_core::cpu::IbcEntry::default()
        };
        // Reset the block-linking budget so the linked-block chain
        // can run up to JIT_LINK_BUDGET tail-calls before falling
        // back to the runtime for limit/tohost/cancellation checks.
        self.cpu.jit_link_budget = risky_core::JIT_LINK_BUDGET;
        // SAFETY: `fn_ptr` is held alive by the keepalive `Arc` in
        // `self.jit_local`. The compiled code was emitted with the
        // `ContigArena` backend, matching `Self`'s `M`. Both
        // pointers are exclusive via `&mut self`.
        let cpu_ptr = &raw mut self.cpu;
        let mem_ptr = &raw mut self.mem;
        let f: extern "C" fn(*mut Cpu64, *mut ContigArena) -> u64 =
            unsafe { std::mem::transmute::<usize, _>(fn_ptr) };
        let edge_seq = self.cfg.tracer.as_ref().map(|_| self.cpu.jit_edge_seq);
        let stop = f(cpu_ptr, mem_ptr);
        if let (Some(previous), Some(tracer)) = (edge_seq, self.cfg.tracer.as_ref())
            && self.cpu.jit_edge_seq != previous
        {
            tracer.on_jit_edge_sample(self.cpu.jit_edge_from, self.cpu.jit_edge_to);
        }
        Some(stop)
    }
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
impl<H: SyscallHandler> Runtime<H, SparsePages> {
    /// M10.6: SparsePages-backed JIT. Uses a private (per-Runtime)
    /// JIT cache compiled with `BackendKind::SparsePages`. Memory
    /// ops route through helpers — no inline fast path until M10.6b.
    ///
    /// Falls back to the interpreter on unsupported instructions
    /// (same shape as the `ContigArena` flavor).
    pub fn run_jit(&mut self) -> RunOutcome {
        let mut state = self.limit_state.clone();
        let pre = self.predecoded.clone();
        loop {
            if let Some(name) = state.check(&self.cfg.limits) {
                self.finalize_run_state(&state);
                self.trace_limit(name);
                return RunOutcome::LimitReached(name);
            }
            if let Some(addr) = self.tohost_addr
                && let Ok(v) = self.mem.read_u64(addr)
                && v != 0
            {
                self.finalize_run_state(&state);
                return RunOutcome::TestSignal { raw: v };
            }

            let pc = self.cpu.pc;
            let pre_instret = self.cpu.instret;
            let stop_code = self.dispatch_jit_sparse(&pre, pc);
            let retired_now = self.cpu.instret.wrapping_sub(pre_instret);
            state.retired = state.retired.wrapping_add(retired_now);

            match stop_code {
                Some(risky_jit::STOP_NEXT_BLOCK) => {}
                Some(risky_jit::STOP_FAULT) => {
                    let trap = self
                        .cpu
                        .take_pending_trap()
                        .expect("STOP_FAULT without pending_trap");
                    self.finalize_run_state(&state);
                    return RunOutcome::Trapped(trap);
                }
                Some(risky_jit::STOP_UNSUPPORTED) | None => {
                    match step(&mut self.cpu, &mut self.mem) {
                        StepOutcome::Ok => {
                            state.retired = state.retired.wrapping_add(1);
                        }
                        StepOutcome::Trapped(Trap::EnvCall { pc: epc }) => {
                            if let Some(out) = self.handle_ecall(epc, &mut state) {
                                return out;
                            }
                        }
                        StepOutcome::Trapped(t) => {
                            self.finalize_run_state(&state);
                            return RunOutcome::Trapped(t);
                        }
                    }
                }
                Some(_unknown) => {
                    return RunOutcome::Trapped(Trap::IllegalInstruction { pc, raw: 0 });
                }
            }
        }
    }

    fn dispatch_jit_sparse(&mut self, pre: &Predecoded, pc: u64) -> Option<u64> {
        let (fn_ptr, linked_fn_ptr, resident_abi, hit) = match self.jit_local.entry(pc) {
            std::collections::hash_map::Entry::Occupied(e) => {
                let local = e.into_mut().as_ref()?;
                (local.fn_ptr, local.linked_fn_ptr, local.resident_abi, true)
            }
            std::collections::hash_map::Entry::Vacant(slot) => {
                let local = self
                    .jit_cache
                    .get_or_compile(
                        pre,
                        pc,
                        risky_jit::BackendKind::SparsePages,
                        self.cfg.tracer.as_deref(),
                    )
                    .map(|arc| JitLocalEntry {
                        fn_ptr: arc.entry,
                        linked_fn_ptr: arc.linked_entry,
                        resident_abi: arc.resident_abi,
                        keepalive: arc,
                    });
                let local = slot.insert(local).as_ref()?;
                (local.fn_ptr, local.linked_fn_ptr, local.resident_abi, false)
            }
        };
        if let Some(t) = &self.cfg.tracer {
            t.on_jit_dispatch(pc, hit);
        }
        let bucket = risky_core::cpu::ibc_bucket(pc);
        self.cpu.ibc[bucket] = risky_core::cpu::IbcEntry {
            target_pc: pc,
            entry: fn_ptr as u64,
        };
        self.cpu.resident_ibc[bucket] = if resident_abi {
            risky_core::cpu::IbcEntry {
                target_pc: pc,
                entry: linked_fn_ptr as u64,
            }
        } else {
            risky_core::cpu::IbcEntry::default()
        };
        self.cpu.jit_link_budget = risky_core::JIT_LINK_BUDGET;
        // SAFETY: `fn_ptr` was emitted by compile_block_for(.., SparsePages);
        // calling it with a `*mut SparsePages` matches the embedded
        // helper-address table. Kept alive by the `Arc` in `jit_local`.
        let cpu_ptr = &raw mut self.cpu;
        let mem_ptr = &raw mut self.mem;
        let f: extern "C" fn(*mut Cpu64, *mut SparsePages) -> u64 =
            unsafe { std::mem::transmute::<usize, _>(fn_ptr) };
        let edge_seq = self.cfg.tracer.as_ref().map(|_| self.cpu.jit_edge_seq);
        let stop = f(cpu_ptr, mem_ptr);
        if let (Some(previous), Some(tracer)) = (edge_seq, self.cfg.tracer.as_ref())
            && self.cpu.jit_edge_seq != previous
        {
            tracer.on_jit_edge_sample(self.cpu.jit_edge_from, self.cpu.jit_edge_to);
        }
        Some(stop)
    }
}

/// Memory backends that expose a JIT entry point. Implemented for the
/// concrete backends on native-JIT hosts so the engine-dispatching
/// [`Runtime::run_engine`] / [`Runtime::call`] can stay generic over
/// the backend while still reaching the backend-specific `run_jit`.
///
/// Sealed in practice: the only implementors are [`ContigArena`] and
/// [`SparsePages`], both defined in this crate's dependency graph.
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
pub trait JitBackend: LoaderMemory + Sized {
    #[doc(hidden)]
    fn run_jit_for<H: SyscallHandler>(rt: &mut Runtime<H, Self>) -> RunOutcome;
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
impl JitBackend for ContigArena {
    fn run_jit_for<H: SyscallHandler>(rt: &mut Runtime<H, Self>) -> RunOutcome {
        rt.run_jit()
    }
}

#[cfg(target_arch = "aarch64")]
impl JitBackend for SparsePages {
    fn run_jit_for<H: SyscallHandler>(rt: &mut Runtime<H, Self>) -> RunOutcome {
        rt.run_jit()
    }
}

#[cfg(target_arch = "x86_64")]
impl JitBackend for SparsePages {
    fn run_jit_for<H: SyscallHandler>(rt: &mut Runtime<H, Self>) -> RunOutcome {
        rt.run_jit()
    }
}

// Engine-selectable run + call. On native-JIT hosts the backend must
// implement `JitBackend` so `Engine::Jit` can reach the backend's JIT
// path or an intentional temporary fallback. The two impls are mutually
// exclusive by `cfg`, so there is no overlap.
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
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

#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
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

impl Runtime<LinuxLike> {
    /// Start a fluent [`RuntimeBuilder`]. The recommended entry point
    /// for constructing a Runtime.
    #[must_use]
    pub fn builder() -> RuntimeBuilder {
        RuntimeBuilder::new()
    }

    /// Default instantiation with the LinuxLike handler.
    pub fn instantiate(module: &Module, cfg: RuntimeConfig) -> Result<Self, RuntimeError> {
        let mut rt = Self::instantiate_with(module, cfg, LinuxLike::new())?;
        let l = rt.layout;
        rt.syscalls
            .configure(l.program_break, l.brk_max, l.mmap_floor, l.mmap_top);
        Ok(rt)
    }

    /// Instantiate a fresh Runtime starting at a previously captured
    /// snapshot. The Module supplies the predecoded code + ELF bytes
    /// (shared via Arc); the snapshot supplies CPU + memory + handler
    /// state.
    ///
    /// Faster than `instantiate(); reset()` because the arena is sized
    /// to match the snapshot up-front and skips the ELF re-load pass.
    pub fn instantiate_from(module: &Module, snapshot: &Snapshot) -> Result<Self, RuntimeError> {
        // Direct construct-from-snapshot — avoids a wasted 64 MiB zero-fill
        // when the default `ContigArena::new` allocates only to be
        // overwritten by `restore_from`.
        let mem = ContigArena::from_snapshot(&snapshot.arena);
        let mut syscalls = LinuxLike::new();
        syscalls.restore_from(&snapshot.syscalls);
        let cfg = RuntimeConfig {
            mem_base: snapshot.arena.base,
            mem_size: snapshot.arena.bytes.len(),
            ..RuntimeConfig::default()
        };
        Ok(Self {
            cpu: snapshot.cpu.clone(),
            mem,
            syscalls,
            tohost_addr: snapshot.tohost_addr,
            layout: snapshot.layout,
            mediator: Arc::new(CapMediator::new(cfg.caps.clone())),
            cfg,
            limit_state: LimitState::new(),
            predecoded: module.predecoded.clone(),
            #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
            jit_cache: module.jit_cache.clone(),
            #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
            jit_local: std::collections::HashMap::new(),
            #[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
            aot_image: module.aot_image.clone(),
        })
    }

    /// Capture a snapshot of the runtime: CPU state + arena bytes +
    /// LinuxLike handler state. The `Module` (predecoded code + ELF
    /// bytes) is shared via Arc and is not part of the snapshot.
    ///
    /// The `vfs` field of the syscall handler is **not** captured (it's
    /// a `dyn Trait`); see [`LinuxLikeSnapshot`].
    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            cpu: self.cpu.clone(),
            arena: self.mem.snapshot(),
            syscalls: self.syscalls.snapshot(),
            tohost_addr: self.tohost_addr,
            layout: self.layout,
        }
    }

    /// Restore from a snapshot taken from a Runtime of the same Module +
    /// arena geometry. Returns `Err` if the arena base/size don't match.
    /// Also clears the cumulative [`LimitState`] — a reset starts a
    /// fresh budget.
    pub fn reset(&mut self, snap: &Snapshot) -> Result<(), RuntimeError> {
        self.mem
            .restore_from(&snap.arena)
            .map_err(RuntimeError::Mem)?;
        self.cpu = snap.cpu.clone();
        self.tohost_addr = snap.tohost_addr;
        self.layout = snap.layout;
        self.syscalls.restore_from(&snap.syscalls);
        self.limit_state = LimitState::new();
        Ok(())
    }
}

/// Captured Runtime state suitable for restore. Created via
/// [`Runtime::snapshot`], replayed via [`Runtime::reset`] or
/// [`Runtime::instantiate_from`].
#[derive(Clone, Debug)]
pub struct Snapshot {
    /// CPU state at the snapshot point.
    pub cpu: Cpu64,
    /// Memory contents.
    pub arena: ArenaSnapshot,
    /// `LinuxLike` handler state (program break, mmap pointer, fd table).
    pub syscalls: LinuxLikeSnapshot,
    /// Configured `tohost` poll address, if any.
    pub tohost_addr: Option<u64>,
    /// Resolved heap layout.
    pub layout: HeapLayout,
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

/// M24.5 — trace JIT: record a hot loop by interpreting one iteration, then
/// compile the whole loop (including through indirect dispatch) as one
/// Cranelift function so guest registers stay in host registers across it.
/// Opt-in via `RISKY_TRACE`; `RISKY_TRACE_THRESHOLD` sets the hotness bar.
#[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
mod tracejit {
    use risky_core::{Cpu64, Instr, Predecoded, StepOutcome, step};
    use risky_jit::ExecMem;
    use risky_jit::ir::Cond;
    use risky_jit::trace::{
        RecordedRegion, RecordedTrace, RegionBlock, RegionTerm, TRACE_EXIT_BRANCH,
        TRACE_EXIT_INDIRECT, TraceBlock, TraceTerm, body_supported,
        compile_region_with_memory_hoist, compile_trace, note_background_queued,
        note_background_ready, note_compiled, note_deoptimized, note_entry, note_installed,
        note_persistent_hit, note_persistent_write, note_record_and_compile_ns,
        note_record_attempt, note_record_failure,
    };
    use risky_memory::ContigArena;
    use sha2::{Digest, Sha256};
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::mpsc::{self, Receiver, TryRecvError};
    use std::time::Instant;

    struct Installed {
        fnptr: usize,
        instrs_per_iteration: u64,
        low_value_streak: u32,
        _mem: ExecMem,
    }

    struct PreparedRegion {
        region: RecordedRegion,
        instrs_per_iteration: u64,
        memory_hoist: bool,
        cache_key: [u8; 32],
    }

    struct CompiledRegion {
        bytes: Vec<u8>,
        instrs_per_iteration: u64,
    }

    struct PendingCompile {
        receiver: Receiver<Option<CompiledRegion>>,
    }

    enum RegionFormation {
        Installed(Installed),
        Pending(PendingCompile),
        Rejected,
    }

    #[derive(Clone, Copy)]
    enum RegionCompileMode {
        Synchronous,
        Background { cpu: Option<usize> },
    }

    #[derive(Clone, Copy)]
    enum RegionMemoryMode {
        Checked,
        Hoisted,
    }

    const REGION_SAMPLE_SLOTS: usize = 256;

    #[derive(Clone, Copy)]
    struct SampleHead {
        pc: u64,
        count: u32,
    }

    pub(super) struct TraceEngine {
        enabled: bool,
        region_enabled: bool,
        region_record_iters: usize,
        region_sample_threshold: u32,
        region_min_instrs: u64,
        region_compile_mode: RegionCompileMode,
        region_cache_dir: Option<PathBuf>,
        region_memory_mode: RegionMemoryMode,
        threshold: u32,
        max_blocks: usize,
        max_record_instrs: u64,
        max_trace_iters: u64,
        deopt_after: u32,
        exact_fuel_tail: bool,
        hits: HashMap<u64, u32>,
        sampled_heads: [SampleHead; REGION_SAMPLE_SLOTS],
        last_edge_sequence: u64,
        installed_count: usize,
        cache: HashMap<u64, Option<Installed>>,
        pending: Option<(u64, PendingCompile)>,
        handoff_head: Option<u64>,
    }

    impl TraceEngine {
        pub(super) fn new() -> Self {
            let enabled = std::env::var_os("RISKY_TRACE").is_some();
            let region_enabled = std::env::var_os("RISKY_REGION").is_some();
            let region_record_iters = std::env::var("RISKY_REGION_RECORD_ITERS")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(16);
            let region_sample_threshold = std::env::var("RISKY_REGION_SAMPLE_THRESHOLD")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(8);
            let region_min_instrs = std::env::var("RISKY_REGION_MIN_INSTRS")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(128);
            let region_background = std::env::var_os("RISKY_REGION_BACKGROUND").is_some();
            let region_background_cpu = std::env::var("RISKY_REGION_BACKGROUND_CPU")
                .ok()
                .and_then(|value| value.parse().ok());
            let region_compile_mode = if region_background {
                RegionCompileMode::Background {
                    cpu: region_background_cpu,
                }
            } else {
                RegionCompileMode::Synchronous
            };
            let region_cache_dir = std::env::var_os("RISKY_REGION_CACHE_DIR").map(PathBuf::from);
            let region_memory_mode = if std::env::var_os("RISKY_REGION_MEM_HOIST").is_some() {
                RegionMemoryMode::Hoisted
            } else {
                RegionMemoryMode::Checked
            };
            let threshold = std::env::var("RISKY_TRACE_THRESHOLD")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(50);
            let max_record_instrs = std::env::var("RISKY_TRACE_RECORD_BUDGET")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(65_536);
            let max_blocks = std::env::var("RISKY_TRACE_MAX_BLOCKS")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(512);
            let max_trace_iters = std::env::var("RISKY_TRACE_ITER_BUDGET")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(65_536);
            // 0 recreates M24.5's permanent-install behavior for comparison.
            let deopt_after = std::env::var("RISKY_TRACE_DEOPT_AFTER")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(if region_enabled { 2 } else { 16 });
            if std::env::var_os("RISKY_TRACE_DEBUG").is_some() {
                eprintln!(
                    "trace engine new: trace={enabled} region={region_enabled} threshold={threshold}"
                );
            }
            TraceEngine {
                enabled: enabled || region_enabled,
                region_enabled,
                region_record_iters,
                region_sample_threshold,
                region_min_instrs,
                region_compile_mode,
                region_cache_dir,
                region_memory_mode,
                threshold,
                max_blocks,
                max_record_instrs,
                max_trace_iters,
                deopt_after,
                exact_fuel_tail: false,
                hits: HashMap::new(),
                sampled_heads: [SampleHead { pc: 0, count: 0 }; REGION_SAMPLE_SLOTS],
                last_edge_sequence: 0,
                installed_count: 0,
                cache: HashMap::new(),
                pending: None,
                handoff_head: None,
            }
        }

        /// Keep the region-disabled and no-candidate hot path outside the
        /// large recorder/dispatcher function. LLVM can inline this pair of
        /// comparisons into `run_jit`, avoiding a call on every baseline JIT
        /// dispatch for workloads whose native-edge sampler never nominates a
        /// region.
        #[inline]
        pub(super) fn should_poll(&self, cpu: &Cpu64) -> bool {
            self.enabled
                && (!self.region_enabled
                    || self.installed_count != 0
                    || self.pending.is_some()
                    || cpu.jit_edge_seq != self.last_edge_sequence)
        }

        fn sample_slot(pc: u64) -> usize {
            ((pc >> 1) as usize) & (REGION_SAMPLE_SLOTS - 1)
        }

        fn note_sample(&mut self, pc: u64) {
            let slot = &mut self.sampled_heads[Self::sample_slot(pc)];
            if slot.pc != pc {
                *slot = SampleHead { pc, count: 1 };
            } else {
                slot.count = slot.count.saturating_add(1);
            }
        }

        fn sample_count(&self, pc: u64) -> u32 {
            let slot = self.sampled_heads[Self::sample_slot(pc)];
            if slot.pc == pc { slot.count } else { 0 }
        }

        /// If a trace covers `pc`, run it and return its stop code. Otherwise
        /// bump hotness and, at the threshold, record + compile a trace (which
        /// interprets one loop iteration — real guest work). Returns
        /// `Some(code)` whenever it advanced guest state (ran a trace, or
        /// executed recording steps), `None` to defer to per-block dispatch.
        pub(super) fn run_or_form(
            &mut self,
            cpu: &mut Cpu64,
            mem: &mut ContigArena,
            pre: &Predecoded,
            pc: u64,
            remaining_fuel: u64,
        ) -> Option<u64> {
            if !self.enabled {
                return None;
            }
            let new_region_sample =
                self.region_enabled && cpu.jit_edge_seq != self.last_edge_sequence;
            if new_region_sample {
                self.last_edge_sequence = cpu.jit_edge_seq;
                self.note_sample(cpu.jit_edge_to);
            }
            if self.exact_fuel_tail {
                return Some(risky_jit::STOP_UNSUPPORTED);
            }
            if let Some((head, pending)) = self.pending.take() {
                match pending.receiver.try_recv() {
                    Ok(Some(compiled)) => {
                        let installed = install_compiled(compiled)?;
                        self.installed_count += 1;
                        note_background_ready();
                        note_installed();
                        self.cache.insert(head, Some(installed));
                        self.handoff_head = Some(head);
                    }
                    Ok(None) | Err(TryRecvError::Disconnected) => {
                        note_record_failure();
                        self.cache.insert(head, None);
                    }
                    Err(TryRecvError::Empty) => {
                        self.pending = Some((head, pending));
                        return None;
                    }
                }
            }
            if let Some(head) = self.handoff_head {
                if pc != head {
                    // A baseline linked chain may have returned at an
                    // arbitrary block while compilation ran. Single-step to
                    // the region head once, then hand off to the installed
                    // wide unit.
                    return Some(risky_jit::STOP_UNSUPPORTED);
                }
                self.handoff_head = None;
            }
            // With no installed region and no newly sampled edge, the common
            // baseline-only path is two integer comparisons—no HashMap
            // lookup. This matters for recursive CPython workloads whose IBC
            // collisions return to Runtime frequently but never form a
            // profitable region.
            if self.region_enabled && !new_region_sample && self.installed_count == 0 {
                return None;
            }
            if let Some(entry) = self.cache.get_mut(&pc) {
                let Some(t) = entry else {
                    return None; // blacklisted: not a compilable loop
                };
                let fuel_iters = remaining_fuel / t.instrs_per_iteration.max(1);
                let allowed_iters = self.max_trace_iters.min(fuel_iters);
                if std::env::var_os("RISKY_TRACE_DEBUG").is_some() {
                    eprintln!(
                        "region/trace entry pc={pc:#x} remaining={remaining_fuel} per_iter={} allowed={allowed_iters}",
                        t.instrs_per_iteration
                    );
                }
                if allowed_iters == 0 {
                    // Preserve exact instruction fuel: the baseline JIT can
                    // execute a linked chain after the trace-head instruction
                    // and still overshoot. Keep the remainder of this run in
                    // single-step mode, not just the first tail instruction.
                    self.exact_fuel_tail = true;
                    return Some(risky_jit::STOP_UNSUPPORTED);
                }
                let f: extern "C" fn(*mut Cpu64, *mut ContigArena, u64) -> u64 =
                    unsafe { std::mem::transmute::<usize, _>(t.fnptr) };
                let before = cpu.instret;
                let raw_code = f(&raw mut *cpu, &raw mut *mem, allowed_iters);
                let retired = cpu.instret.wrapping_sub(before);
                let guard_exit = matches!(raw_code, TRACE_EXIT_BRANCH | TRACE_EXIT_INDIRECT);
                let low_value = guard_exit && retired < t.instrs_per_iteration.saturating_mul(8);
                if low_value {
                    t.low_value_streak = t.low_value_streak.saturating_add(1);
                } else {
                    t.low_value_streak = 0;
                }
                note_entry(retired, raw_code, low_value);
                let deopt = self.deopt_after != 0 && t.low_value_streak >= self.deopt_after;
                if deopt {
                    *entry = None;
                    self.installed_count = self.installed_count.saturating_sub(1);
                    note_deoptimized();
                }
                let normalized = match raw_code {
                    TRACE_EXIT_BRANCH | TRACE_EXIT_INDIRECT => risky_jit::STOP_NEXT_BLOCK,
                    code => code,
                };
                return Some(normalized);
            }
            if self.region_enabled {
                if self.sample_count(pc) < self.region_sample_threshold {
                    // Run the baseline JIT so M26.3 can sample hot linked
                    // edges. Region formation is driven by those samples,
                    // not by a callback/counter at every block entry.
                    return None;
                }
            } else {
                let count = self.hits.entry(pc).or_insert(0);
                *count += 1;
                if *count >= self.threshold {
                    // Fall through and form the linear trace.
                } else {
                    // Warm candidates with one precise interpreter step. Falling
                    // through to the baseline JIT here can execute an entire
                    // 4,096-linked-block chain after M26.1's inline JALR cache,
                    // skipping both the requested hotness threshold and an exact
                    // instruction-fuel boundary.
                    return Some(risky_jit::STOP_UNSUPPORTED);
                }
            }
            note_record_attempt();
            let record_budget = remaining_fuel.min(self.max_record_instrs);
            let attempt_started = Instant::now();
            if self.region_enabled {
                let prepared = record_region(
                    cpu,
                    mem,
                    pre,
                    pc,
                    RegionRecordConfig {
                        max_blocks: self.max_blocks,
                        max_record_instrs: record_budget,
                        record_iters: self.region_record_iters,
                        min_region_instrs: self.region_min_instrs,
                        memory_hoist: matches!(self.region_memory_mode, RegionMemoryMode::Hoisted),
                    },
                );
                let formation = prepared.map_or(RegionFormation::Rejected, |prepared| {
                    if let Some(dir) = &self.region_cache_dir
                        && let Some(compiled) = load_persistent(dir, &prepared)
                        && let Some(installed) = install_compiled(compiled)
                    {
                        note_persistent_hit();
                        return RegionFormation::Installed(installed);
                    }
                    if let RegionCompileMode::Background {
                        cpu: background_cpu,
                    } = self.region_compile_mode
                    {
                        let (sender, receiver) = mpsc::sync_channel(1);
                        let cache_dir = self.region_cache_dir.clone();
                        std::thread::Builder::new()
                            .name(format!("risky-clif-{pc:x}"))
                            .spawn(move || {
                                if let Some(cpu) = background_cpu {
                                    pin_background_thread(cpu);
                                }
                                let _ =
                                    sender.send(compile_prepared(prepared, cache_dir.as_deref()));
                            })
                            .ok()
                            .map_or(RegionFormation::Rejected, |_| {
                                note_background_queued();
                                RegionFormation::Pending(PendingCompile { receiver })
                            })
                    } else {
                        let cache_dir = self.region_cache_dir.clone();
                        compile_prepared(prepared, cache_dir.as_deref())
                            .and_then(install_compiled)
                            .map_or(RegionFormation::Rejected, RegionFormation::Installed)
                    }
                });
                note_record_and_compile_ns(
                    u64::try_from(attempt_started.elapsed().as_nanos()).unwrap_or(u64::MAX),
                );
                match formation {
                    RegionFormation::Installed(installed) => {
                        self.installed_count += 1;
                        note_installed();
                        self.cache.insert(pc, Some(installed));
                    }
                    RegionFormation::Pending(pending) => {
                        self.pending = Some((pc, pending));
                    }
                    RegionFormation::Rejected => {
                        note_record_failure();
                        self.cache.insert(pc, None);
                    }
                }
            } else {
                let installed =
                    record_and_compile(cpu, mem, pre, pc, self.max_blocks, record_budget);
                note_record_and_compile_ns(
                    u64::try_from(attempt_started.elapsed().as_nanos()).unwrap_or(u64::MAX),
                );
                if installed.is_some() {
                    self.installed_count += 1;
                    note_installed();
                } else {
                    note_record_failure();
                }
                self.cache.insert(pc, installed);
            }
            // Recording executed guest work (advanced cpu.pc/instret), so the
            // run loop must NOT re-dispatch the (now stale) `pc`.
            Some(risky_jit::STOP_NEXT_BLOCK)
        }
    }

    fn is_terminator(i: &Instr) -> bool {
        matches!(
            i,
            Instr::Beq { .. }
                | Instr::Bne { .. }
                | Instr::Blt { .. }
                | Instr::Bge { .. }
                | Instr::Bltu { .. }
                | Instr::Bgeu { .. }
                | Instr::Jal { .. }
                | Instr::Jalr { .. }
                | Instr::FusedAuipcJalr { .. }
                | Instr::Ecall
                | Instr::Ebreak
                | Instr::Mret
                | Instr::Sret
                | Instr::Wfi
        )
    }

    fn build_term(i: Instr, pc: u64, len: u64, succ: u64) -> Option<TraceTerm> {
        let br = |cond: Cond, rs1: u8, rs2: u8, imm: i64| {
            let taken_pc = pc.wrapping_add(imm as u64);
            let fall_pc = pc + len;
            TraceTerm::Branch {
                cond,
                rs1,
                rs2,
                taken_pc,
                fall_pc,
                recorded_taken: succ == taken_pc,
            }
        };
        Some(match i {
            Instr::Beq { rs1, rs2, imm } => br(Cond::EQ, rs1, rs2, imm),
            Instr::Bne { rs1, rs2, imm } => br(Cond::NE, rs1, rs2, imm),
            Instr::Blt { rs1, rs2, imm } => br(Cond::LT, rs1, rs2, imm),
            Instr::Bge { rs1, rs2, imm } => br(Cond::GE, rs1, rs2, imm),
            Instr::Bltu { rs1, rs2, imm } => br(Cond::LO, rs1, rs2, imm),
            Instr::Bgeu { rs1, rs2, imm } => br(Cond::HS, rs1, rs2, imm),
            Instr::Jal { rd, imm } => TraceTerm::Jump {
                target_pc: pc.wrapping_add(imm as u64),
                link_reg: rd,
                link_pc: pc + len,
            },
            Instr::Jalr { rd, rs1, imm } => TraceTerm::Indirect {
                rs1,
                imm,
                link_reg: rd,
                link_pc: pc + len,
                recorded_target: succ,
            },
            // Ecall/Ebreak/system/fused-jalr: not traceable.
            _ => return None,
        })
    }

    fn step_n(cpu: &mut Cpu64, mem: &mut ContigArena, n: u32) -> bool {
        for _ in 0..n {
            if !matches!(step(cpu, mem), StepOutcome::Ok) {
                return false;
            }
        }
        true
    }

    /// Interpret from `head` block-by-block, capturing the linear trace until
    /// it loops back to `head` (compile it) or aborts (unmapped/unsupported/
    /// too long/not a simple loop). Executing here is real guest progress.
    fn record_and_compile(
        cpu: &mut Cpu64,
        mem: &mut ContigArena,
        pre: &Predecoded,
        head: u64,
        max_blocks: usize,
        max_record_instrs: u64,
    ) -> Option<Installed> {
        let mut blocks: Vec<TraceBlock> = Vec::new();
        let mut recorded_instrs = 0u64;
        loop {
            let start = cpu.pc;
            let mut body: Vec<(u64, Instr, u64)> = Vec::new();
            let mut count: u32 = 0;
            let term = loop {
                let pc = cpu.pc;
                let slot = *pre.slot(pc)?;
                let len = u64::from(slot.length);
                if len == 0 {
                    return None; // mid-instruction sentinel
                }
                let delta = if slot.length == 8 { 2 } else { 1 };
                if is_terminator(&slot.instr) {
                    if recorded_instrs.saturating_add(u64::from(delta)) > max_record_instrs {
                        return None;
                    }
                    if !step_n(cpu, mem, delta) {
                        return None; // trapped stepping the terminator
                    }
                    recorded_instrs += u64::from(delta);
                    count += delta;
                    break build_term(slot.instr, pc, len, cpu.pc)?;
                }
                if !body_supported(&slot.instr) {
                    return None;
                }
                body.push((pc, slot.instr, len));
                count += delta;
                if recorded_instrs.saturating_add(u64::from(delta)) > max_record_instrs {
                    return None;
                }
                if !step_n(cpu, mem, delta) {
                    return None; // trapped in body (e.g. real fault)
                }
                recorded_instrs += u64::from(delta);
                if body.len() > 8192 {
                    return None;
                }
            };
            let succ = term.recorded_succ();
            blocks.push(TraceBlock {
                start_pc: start,
                body,
                instr_count: count,
                term,
            });
            if succ == head {
                let tr = RecordedTrace {
                    head_pc: head,
                    blocks,
                };
                let instrs_per_iteration = tr.blocks.iter().map(|b| u64::from(b.instr_count)).sum();
                let compile_started = Instant::now();
                let cb = compile_trace(&tr)?;
                note_compiled(
                    u64::try_from(compile_started.elapsed().as_nanos()).unwrap_or(u64::MAX),
                    tr.blocks.len() as u64,
                    instrs_per_iteration,
                    cb.bytes.len() as u64,
                );
                let mut exec = ExecMem::alloc(cb.bytes.len()).ok()?;
                exec.write(&cb.bytes);
                exec.finalize();
                let fnptr = exec.as_ptr() as usize;
                return Some(Installed {
                    fnptr,
                    instrs_per_iteration,
                    low_value_streak: 0,
                    _mem: exec,
                });
            }
            if blocks.len() >= max_blocks {
                return None;
            }
        }
    }

    /// Record several complete head-to-head iterations, merge their observed
    /// blocks/indirect targets into one subgraph, reject any newly-created
    /// cycle that bypasses the region head, then compile the whole graph.
    struct RegionRecordConfig {
        max_blocks: usize,
        max_record_instrs: u64,
        record_iters: usize,
        min_region_instrs: u64,
        memory_hoist: bool,
    }

    const REGION_CACHE_MAGIC: &[u8; 8] = b"RCLIF001";
    const REGION_CACHE_ABI: &[u8] = b"risky-region-x86_64-v2-memhoist-cranelift-0.116";
    const MAX_PERSISTED_REGION_BYTES: usize = 16 * 1024 * 1024;

    #[cfg(target_os = "linux")]
    fn pin_background_thread(cpu: usize) {
        // SAFETY: `set` is initialized before use; libc validates the CPU
        // index against the fixed-size set and the kernel validates the final
        // affinity mask. Failure is deliberately best-effort.
        unsafe {
            let mut set: libc::cpu_set_t = std::mem::zeroed();
            libc::CPU_ZERO(&mut set);
            libc::CPU_SET(cpu, &mut set);
            let _ = libc::sched_setaffinity(0, std::mem::size_of_val(&set), &raw const set);
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn pin_background_thread(_cpu: usize) {}

    fn region_cache_key(
        region: &RecordedRegion,
        instrs_per_iteration: u64,
        memory_hoist: bool,
    ) -> [u8; 32] {
        let mut hash = Sha256::new();
        hash.update(REGION_CACHE_ABI);
        hash.update(instrs_per_iteration.to_le_bytes());
        hash.update([u8::from(memory_hoist)]);
        hash.update(format!("{region:?}").as_bytes());
        hash.finalize().into()
    }

    fn region_cache_path(dir: &Path, key: &[u8; 32]) -> PathBuf {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut name = String::with_capacity(64 + 6);
        for &byte in key {
            name.push(HEX[(byte >> 4) as usize] as char);
            name.push(HEX[(byte & 0xf) as usize] as char);
        }
        name.push_str(".rclif");
        dir.join(name)
    }

    fn load_persistent(dir: &Path, prepared: &PreparedRegion) -> Option<CompiledRegion> {
        let bytes = std::fs::read(region_cache_path(dir, &prepared.cache_key)).ok()?;
        if bytes.len() < 88
            || &bytes[..8] != REGION_CACHE_MAGIC
            || bytes[8..40] != prepared.cache_key
        {
            return None;
        }
        let instrs = u64::from_le_bytes(bytes[40..48].try_into().ok()?);
        let code_len = usize::try_from(u64::from_le_bytes(bytes[48..56].try_into().ok()?)).ok()?;
        if instrs != prepared.instrs_per_iteration
            || code_len > MAX_PERSISTED_REGION_BYTES
            || bytes.len() != 88 + code_len
        {
            return None;
        }
        let code = &bytes[88..];
        let code_hash: [u8; 32] = Sha256::digest(code).into();
        if bytes[56..88] != code_hash {
            return None;
        }
        Some(CompiledRegion {
            bytes: code.to_vec(),
            instrs_per_iteration: instrs,
        })
    }

    fn write_persistent(dir: &Path, key: &[u8; 32], compiled: &CompiledRegion) -> bool {
        if compiled.bytes.len() > MAX_PERSISTED_REGION_BYTES
            || std::fs::create_dir_all(dir).is_err()
        {
            return false;
        }
        let path = region_cache_path(dir, key);
        let temp = path.with_extension(format!("tmp-{}", std::process::id()));
        let mut bytes = Vec::with_capacity(88 + compiled.bytes.len());
        bytes.extend_from_slice(REGION_CACHE_MAGIC);
        bytes.extend_from_slice(key);
        bytes.extend_from_slice(&compiled.instrs_per_iteration.to_le_bytes());
        bytes.extend_from_slice(&(compiled.bytes.len() as u64).to_le_bytes());
        bytes.extend_from_slice(&Sha256::digest(&compiled.bytes));
        bytes.extend_from_slice(&compiled.bytes);
        if std::fs::write(&temp, bytes).is_err() {
            return false;
        }
        if std::fs::rename(&temp, path).is_err() {
            let _ = std::fs::remove_file(temp);
            return false;
        }
        true
    }

    fn compile_prepared(
        prepared: PreparedRegion,
        cache_dir: Option<&Path>,
    ) -> Option<CompiledRegion> {
        let blocks = prepared.region.blocks.len() as u64;
        let compile_started = Instant::now();
        let compiled = compile_region_with_memory_hoist(&prepared.region, prepared.memory_hoist)?;
        note_compiled(
            u64::try_from(compile_started.elapsed().as_nanos()).unwrap_or(u64::MAX),
            blocks,
            prepared.instrs_per_iteration,
            compiled.bytes.len() as u64,
        );
        let compiled = CompiledRegion {
            bytes: compiled.bytes,
            instrs_per_iteration: prepared.instrs_per_iteration,
        };
        if let Some(dir) = cache_dir
            && write_persistent(dir, &prepared.cache_key, &compiled)
        {
            note_persistent_write();
        }
        Some(compiled)
    }

    fn install_compiled(compiled: CompiledRegion) -> Option<Installed> {
        let mut exec = ExecMem::alloc(compiled.bytes.len()).ok()?;
        exec.write(&compiled.bytes);
        exec.finalize();
        let fnptr = exec.as_ptr() as usize;
        Some(Installed {
            fnptr,
            instrs_per_iteration: compiled.instrs_per_iteration,
            low_value_streak: 0,
            _mem: exec,
        })
    }

    fn record_region(
        cpu: &mut Cpu64,
        mem: &mut ContigArena,
        pre: &Predecoded,
        head: u64,
        config: RegionRecordConfig,
    ) -> Option<PreparedRegion> {
        use std::collections::BTreeMap;

        let mut merged: BTreeMap<u64, RegionBlock> = BTreeMap::new();
        let mut total_recorded = 0u64;
        let mut max_iteration_instrs = 0u64;
        for _ in 0..config.record_iters.max(1) {
            if cpu.pc != head || total_recorded >= config.max_record_instrs {
                break;
            }
            let remaining = config.max_record_instrs - total_recorded;
            let (blocks, retired) =
                record_one_iteration(cpu, mem, pre, head, config.max_blocks, remaining)?;
            total_recorded = total_recorded.saturating_add(retired);
            max_iteration_instrs = max_iteration_instrs.max(retired);
            for block in blocks {
                merge_region_block(&mut merged, block)?;
                if merged.len() > config.max_blocks {
                    return None;
                }
            }
        }
        if merged.is_empty() || max_iteration_instrs == 0 {
            return None;
        }
        let region = RecordedRegion {
            head_pc: head,
            blocks: merged.into_values().collect(),
        };
        if !cycles_flow_through_head(&region) {
            return None;
        }
        let max_region_instrs = max_region_iteration_instrs(&region)?;
        if max_region_instrs < config.min_region_instrs {
            return None;
        }
        let cache_key = region_cache_key(&region, max_region_instrs, config.memory_hoist);
        Some(PreparedRegion {
            region,
            instrs_per_iteration: max_region_instrs,
            memory_hoist: config.memory_hoist,
            cache_key,
        })
    }

    fn record_one_iteration(
        cpu: &mut Cpu64,
        mem: &mut ContigArena,
        pre: &Predecoded,
        head: u64,
        max_blocks: usize,
        max_record_instrs: u64,
    ) -> Option<(Vec<TraceBlock>, u64)> {
        let mut blocks = Vec::new();
        let mut recorded_instrs = 0u64;
        loop {
            let start = cpu.pc;
            let mut body = Vec::new();
            let mut count = 0u32;
            let term = loop {
                let pc = cpu.pc;
                let slot = *pre.slot(pc)?;
                let len = u64::from(slot.length);
                if len == 0 {
                    return None;
                }
                let delta = if slot.length == 8 { 2 } else { 1 };
                if recorded_instrs.saturating_add(u64::from(delta)) > max_record_instrs {
                    return None;
                }
                if is_terminator(&slot.instr) {
                    if !step_n(cpu, mem, delta) {
                        return None;
                    }
                    recorded_instrs += u64::from(delta);
                    count += delta;
                    break build_term(slot.instr, pc, len, cpu.pc)?;
                }
                if !body_supported(&slot.instr) {
                    return None;
                }
                body.push((pc, slot.instr, len));
                count += delta;
                if !step_n(cpu, mem, delta) {
                    return None;
                }
                recorded_instrs += u64::from(delta);
                if body.len() > 8192 {
                    return None;
                }
            };
            let successor = term.recorded_succ();
            blocks.push(TraceBlock {
                start_pc: start,
                body,
                instr_count: count,
                term,
            });
            if successor == head {
                return Some((blocks, recorded_instrs));
            }
            if blocks.len() >= max_blocks {
                return None;
            }
        }
    }

    fn merge_region_block(
        blocks: &mut std::collections::BTreeMap<u64, RegionBlock>,
        observed: TraceBlock,
    ) -> Option<()> {
        use std::collections::btree_map::Entry;

        match blocks.entry(observed.start_pc) {
            Entry::Vacant(entry) => {
                let term = match observed.term {
                    TraceTerm::Branch {
                        cond,
                        rs1,
                        rs2,
                        taken_pc,
                        fall_pc,
                        ..
                    } => RegionTerm::Branch {
                        cond,
                        rs1,
                        rs2,
                        taken_pc,
                        fall_pc,
                    },
                    TraceTerm::Jump {
                        target_pc,
                        link_reg,
                        link_pc,
                    } => RegionTerm::Jump {
                        target_pc,
                        link_reg,
                        link_pc,
                    },
                    TraceTerm::Indirect {
                        rs1,
                        imm,
                        link_reg,
                        link_pc,
                        recorded_target,
                    } => RegionTerm::Indirect {
                        rs1,
                        imm,
                        link_reg,
                        link_pc,
                        targets: vec![recorded_target],
                    },
                };
                entry.insert(RegionBlock {
                    start_pc: observed.start_pc,
                    body: observed.body,
                    instr_count: observed.instr_count,
                    term,
                });
            }
            Entry::Occupied(mut entry) => {
                let existing = entry.get_mut();
                if existing.body != observed.body || existing.instr_count != observed.instr_count {
                    return None;
                }
                match (&mut existing.term, observed.term) {
                    (
                        RegionTerm::Branch {
                            cond: left_cond,
                            rs1: left_rs1,
                            rs2: left_rs2,
                            taken_pc: left_taken,
                            fall_pc: left_fall,
                        },
                        TraceTerm::Branch {
                            cond,
                            rs1,
                            rs2,
                            taken_pc,
                            fall_pc,
                            ..
                        },
                    ) if *left_cond == cond
                        && *left_rs1 == rs1
                        && *left_rs2 == rs2
                        && *left_taken == taken_pc
                        && *left_fall == fall_pc => {}
                    (
                        RegionTerm::Jump {
                            target_pc: left_target,
                            link_reg: left_reg,
                            link_pc: left_link,
                        },
                        TraceTerm::Jump {
                            target_pc,
                            link_reg,
                            link_pc,
                        },
                    ) if *left_target == target_pc
                        && *left_reg == link_reg
                        && *left_link == link_pc => {}
                    (
                        RegionTerm::Indirect {
                            rs1: left_rs1,
                            imm: left_imm,
                            link_reg: left_reg,
                            link_pc: left_link,
                            targets,
                        },
                        TraceTerm::Indirect {
                            rs1,
                            imm,
                            link_reg,
                            link_pc,
                            recorded_target,
                        },
                    ) if *left_rs1 == rs1
                        && *left_imm == imm
                        && *left_reg == link_reg
                        && *left_link == link_pc =>
                    {
                        if !targets.contains(&recorded_target) {
                            targets.push(recorded_target);
                            targets.sort_unstable();
                        }
                    }
                    _ => return None,
                }
            }
        }
        Some(())
    }

    /// Unioning individually cyclic traces can theoretically create a novel
    /// cycle that never revisits the budgeted head. Reject such a graph.
    fn cycles_flow_through_head(region: &RecordedRegion) -> bool {
        let blocks: std::collections::HashMap<_, _> = region
            .blocks
            .iter()
            .map(|block| (block.start_pc, block))
            .collect();
        fn successors(term: &RegionTerm) -> Vec<u64> {
            match term {
                RegionTerm::Branch {
                    taken_pc, fall_pc, ..
                } => vec![*taken_pc, *fall_pc],
                RegionTerm::Jump { target_pc, .. } => vec![*target_pc],
                RegionTerm::Indirect { targets, .. } => targets.clone(),
            }
        }
        fn visit(
            pc: u64,
            head: u64,
            blocks: &std::collections::HashMap<u64, &RegionBlock>,
            colors: &mut std::collections::HashMap<u64, u8>,
        ) -> bool {
            if pc == head || !blocks.contains_key(&pc) {
                return true;
            }
            match colors.get(&pc).copied().unwrap_or(0) {
                1 => return false,
                2 => return true,
                _ => {}
            }
            colors.insert(pc, 1);
            let block = blocks[&pc];
            for next in successors(&block.term) {
                if !visit(next, head, blocks, colors) {
                    return false;
                }
            }
            colors.insert(pc, 2);
            true
        }

        let mut colors = std::collections::HashMap::new();
        region
            .blocks
            .iter()
            .filter(|block| block.start_pc != region.head_pc)
            .all(|block| visit(block.start_pc, region.head_pc, &blocks, &mut colors))
    }

    /// Maximum instructions on any in-region path from the head back to the
    /// head (or to a side exit). The graph is acyclic after removing the head,
    /// as checked above. Using an observed-path maximum is insufficient:
    /// merging several traces can create a longer legal combination of their
    /// branches than any one recording happened to take.
    fn max_region_iteration_instrs(region: &RecordedRegion) -> Option<u64> {
        let blocks: std::collections::HashMap<_, _> = region
            .blocks
            .iter()
            .map(|block| (block.start_pc, block))
            .collect();
        fn successors(term: &RegionTerm) -> Vec<u64> {
            match term {
                RegionTerm::Branch {
                    taken_pc, fall_pc, ..
                } => vec![*taken_pc, *fall_pc],
                RegionTerm::Jump { target_pc, .. } => vec![*target_pc],
                RegionTerm::Indirect { targets, .. } => targets.clone(),
            }
        }
        fn cost(
            pc: u64,
            head: u64,
            blocks: &std::collections::HashMap<u64, &RegionBlock>,
            memo: &mut std::collections::HashMap<u64, u64>,
        ) -> Option<u64> {
            if let Some(&known) = memo.get(&pc) {
                return Some(known);
            }
            let block = blocks.get(&pc)?;
            let tail = successors(&block.term)
                .into_iter()
                .map(|next| {
                    if next == head || !blocks.contains_key(&next) {
                        Some(0)
                    } else {
                        cost(next, head, blocks, memo)
                    }
                })
                .collect::<Option<Vec<_>>>()?
                .into_iter()
                .max()
                .unwrap_or(0);
            let total = u64::from(block.instr_count).saturating_add(tail);
            memo.insert(pc, total);
            Some(total)
        }
        cost(
            region.head_pc,
            region.head_pc,
            &blocks,
            &mut std::collections::HashMap::new(),
        )
    }
}
