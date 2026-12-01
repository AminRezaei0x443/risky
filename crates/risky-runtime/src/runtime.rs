//! Mutable instance state and the run loop.

use crate::caps::{
    CapCheck, CapDecision, CapMediator, Caps, DenyReason, FileOps, Manifest, ManifestError,
    Mediator,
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
/// Syscall handler used by [`Runtime::instantiate`] and
/// [`RuntimeBuilder::build`].
///
/// With the `linux` feature this is `LinuxLike`, which implements a subset of
/// the RV64 Linux syscall ABI over an empty virtual filesystem by default.
/// Without it, this is `risky_core::host::Deny`, which returns `-EPERM` for
/// every syscall, including `exit`.
pub type DefaultHandler = LinuxLike;
#[cfg(not(feature = "linux"))]
/// Syscall handler used by [`Runtime::instantiate`] and
/// [`RuntimeBuilder::build`].
///
/// With the `linux` feature this is `LinuxLike`, which implements a subset of
/// the RV64 Linux syscall ABI over an empty virtual filesystem by default.
/// Without it, this is `risky_core::host::Deny`, which returns `-EPERM` for
/// every syscall, including `exit`.
pub type DefaultHandler = risky_core::host::Deny;

use std::sync::Arc;
use thiserror::Error;

/// Why a run returned.
///
/// After any outcome the CPU and memory state remain inspectable, and the
/// cumulative limit counters have been saved to [`Runtime::limit_state`].
#[derive(Clone, Debug)]
pub enum RunOutcome {
    /// The syscall handler returned `SyscallOutcome::Exit` with this code
    /// (for `LinuxLike`, the guest called `exit` or `exit_group`).
    Exited(i32),
    /// The guest raised a trap the run loop does not handle: an illegal
    /// instruction, a load, store, or fetch fault, a misaligned access, or
    /// `EBREAK`. `ECALL` is not reported here; it is dispatched to the
    /// syscall handler ([`RunMode::Userspace`]) or vectored to `mtvec`
    /// ([`RunMode::TestRunner`]).
    Trapped(Trap),
    /// A limit was reached at an engine checkpoint. The string names it:
    /// `"instruction_limit"`, `"syscall_limit"`, `"output_byte_limit"`,
    /// `"wall_deadline"`, or `"cancelled"`. When several are exceeded, the
    /// first in that order is reported.
    LimitReached(&'static str),
    /// Only in [`RunMode::TestRunner`]: the 64-bit word at `tohost_addr`
    /// became non-zero. riscv-tests encodes pass as `1` and failure `n` as
    /// `(n << 1) | 1`.
    TestSignal {
        /// Raw value read from `tohost`.
        raw: u64,
    },
    /// The capability gate returned [`CapDecision::Halt`] for a syscall,
    /// which happens for any denial when
    /// [`RuntimeConfig::halt_on_cap_deny`] is set. The syscall was not
    /// dispatched and the PC still points at its `ECALL`.
    Halted(DenyReason),
}

/// How the run loop handles `ECALL` and test termination.
#[derive(Clone, Debug)]
pub enum RunMode {
    /// `ECALL` is a syscall: it is counted, capability-gated, traced, and
    /// dispatched to the syscall handler.
    Userspace,
    /// riscv-tests convention. `ECALL` writes `mepc`, `mcause = 11`, and
    /// `mtval = 0` and jumps to `mtvec` (direct mode) without calling the
    /// syscall handler. The run ends with [`RunOutcome::TestSignal`] when
    /// the word at `tohost_addr` becomes non-zero. The reference interpreter
    /// polls after every instruction, the predecoded interpreter every 256
    /// instructions, and the JIT before each native dispatch. Runtime
    /// construction maps every ELF segment RWX in this mode, as the
    /// riscv-tests physical-memory environment expects.
    TestRunner {
        /// Guest address of the 64-bit `tohost` word.
        tohost_addr: u64,
    },
}

/// Execution engine used by [`Runtime::run_engine`], [`Runtime::call`],
/// and the typed and async call paths. Set it with [`RuntimeConfig::engine`]
/// or [`RuntimeBuilder::engine`].
///
/// [`Runtime::run`] and [`Runtime::run_fast`] ignore this setting and always
/// use the reference and predecoded interpreters respectively.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Engine {
    /// Reference interpreter ([`Runtime::run`]). Decodes and checks limits
    /// before every instruction. Always available.
    Reference,
    /// Predecoded interpreter ([`Runtime::run_fast`]). Executes
    /// instructions decoded when the module was built, checks limits every
    /// 256 retired instructions, and falls back to the reference step for
    /// PCs outside the predecoded executable segments. Always available.
    Fast,
    /// Baseline native JIT (`Runtime::run_jit`). Requires the `jit` feature
    /// and an x86-64 or AArch64 host; otherwise [`Runtime::run_engine`] runs
    /// the predecoded interpreter instead.
    Jit,
}

impl Engine {
    /// `Jit` when built with the `jit` feature for x86-64 or AArch64,
    /// otherwise `Fast`.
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

/// Per-instance configuration consumed when a [`Runtime`] is constructed.
///
/// Start from [`RuntimeConfig::default`] and use the `with_*` setters or
/// struct update syntax, or use [`RuntimeBuilder`]. After construction, only
/// the limits can be changed ([`Runtime::limits_mut`]).
#[derive(Clone)]
pub struct RuntimeConfig {
    /// Lowest guest address of the contiguous memory window
    /// `[mem_base, mem_base + mem_size)`. Default: 0. The `SparsePages`
    /// constructors use the window only for the geometry checks.
    pub mem_base: u64,
    /// Size of the guest memory window in bytes. Default: 64 MiB. The
    /// `ContigArena` constructors allocate this much host memory up front.
    /// Assigning this field does not move `stack_top`; use
    /// [`with_mem_size`](Self::with_mem_size) or
    /// [`RuntimeBuilder::mem_size`] to move both.
    pub mem_size: usize,
    /// Execution limits. Default: [`Limits::default`].
    pub limits: Limits,
    /// Initial stack pointer and top of the stack region. Used only when
    /// `linux_stack` is true; must not exceed `mem_base + mem_size`.
    /// Default: 64 MiB, the end of the default window.
    pub stack_top: u64,
    /// Size in bytes of the stack region below `stack_top`. Used only when
    /// `linux_stack` is true. Default: 256 KiB.
    pub stack_size: u64,
    /// Build the Linux initial stack (argv, envp, auxv), set `sp`, and
    /// map the region between the program break and the stack as RW
    /// brk/mmap space. Default: `true` with the `linux` feature, `false`
    /// without it. Setting it without `linux` makes construction fail with
    /// `RuntimeError::Load(LoadError::LinuxDisabled)`.
    pub linux_stack: bool,
    /// Guest `argv` (requires `linux_stack`). Default: `["program"]`.
    pub argv: Vec<Vec<u8>>,
    /// Guest environment as `KEY=VAL` byte strings (requires
    /// `linux_stack`). Default: empty.
    pub envp: Vec<Vec<u8>>,
    /// Value of the `AT_HWCAP` auxv entry (requires `linux_stack`).
    /// Default: `risky_elf::HWCAP_IMAC`. This only advertises features; it
    /// does not change which instructions the engines execute.
    pub hwcap: u64,
    /// How `ECALL` and test termination are handled. Default:
    /// [`RunMode::Userspace`].
    pub mode: RunMode,
    /// Engine used by [`Runtime::run_engine`] and the call APIs. Default:
    /// [`Engine::best`].
    pub engine: Engine,
    /// Optional event observer. Default: `None`, which costs one `Option`
    /// check per event site.
    pub tracer: Option<Arc<dyn Tracer>>,
    /// Capabilities granted to the guest. Default: [`Caps::empty`], which
    /// denies [`Runtime::host_alloc`] and every syscall that
    /// [`syscall_required_cap`](crate::syscall_required_cap) maps to a
    /// capability kind. See the crate-level capability notes for what is
    /// and is not enforced. [`Caps::permissive_legacy`] grants every kind
    /// and is intended for trusted workloads only.
    pub caps: Caps,
    /// Capabilities the guest declares it requires. Checked against `caps`
    /// with [`Manifest::validate`] before anything else during
    /// construction; failure returns [`RuntimeError::ManifestUnsatisfied`].
    /// Default: [`Manifest::empty`], which always validates.
    pub manifest: Manifest,
    /// When `true`, a denied syscall ends the run with
    /// [`RunOutcome::Halted`] instead of returning `-EPERM` to the guest.
    /// Default: `false`. Does not affect [`Runtime::host_alloc`], which
    /// always reports a denial as [`AllocError::Denied`].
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
    /// Set [`engine`](Self::engine).
    #[must_use]
    pub fn with_engine(mut self, engine: Engine) -> Self {
        self.engine = engine;
        self
    }

    /// Set [`tracer`](Self::tracer).
    #[must_use]
    pub fn with_tracer(mut self, tracer: Arc<dyn Tracer>) -> Self {
        self.tracer = Some(tracer);
        self
    }

    /// Set the granted [`caps`](Self::caps).
    #[must_use]
    pub fn with_caps(mut self, caps: Caps) -> Self {
        self.caps = caps;
        self
    }

    /// Set the required [`manifest`](Self::manifest).
    #[must_use]
    pub fn with_manifest(mut self, manifest: Manifest) -> Self {
        self.manifest = manifest;
        self
    }

    /// Set [`halt_on_cap_deny`](Self::halt_on_cap_deny).
    #[must_use]
    pub fn with_halt_on_cap_deny(mut self, halt: bool) -> Self {
        self.halt_on_cap_deny = halt;
        self
    }

    /// Set [`limits`](Self::limits).
    #[must_use]
    pub fn with_limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    /// Set the guest [`argv`](Self::argv).
    #[must_use]
    pub fn with_argv(mut self, argv: Vec<Vec<u8>>) -> Self {
        self.argv = argv;
        self
    }

    /// Set the guest environment ([`envp`](Self::envp)).
    #[must_use]
    pub fn with_envp(mut self, envp: Vec<Vec<u8>>) -> Self {
        self.envp = envp;
        self
    }

    /// Set [`mem_size`](Self::mem_size) and move
    /// [`stack_top`](Self::stack_top) to `mem_size`. The stack then ends at
    /// the top of the window only when `mem_base` is 0.
    #[must_use]
    pub fn with_mem_size(mut self, mem_size: usize) -> Self {
        self.mem_size = mem_size;
        self.stack_top = mem_size as u64;
        self
    }
}

/// Builder for [`Runtime`] that accumulates a [`RuntimeConfig`].
///
/// Each setter consumes and returns the builder. A terminal `build*` method
/// constructs the runtime; see [`Runtime::instantiate_with`] for the
/// construction steps and errors.
///
/// ```no_run
/// use risky_runtime::{Cap, Caps, Engine, FileOps, Limits, Module, ModuleConfig, PathPattern, Runtime};
///
/// let module = Module::from_elf(std::fs::read("plugin.elf")?, &ModuleConfig::new())?;
/// let caps = Caps::empty().grant(Cap::File {
///     paths: vec![PathPattern::Prefix("/data/".into())],
///     ops: FileOps::READ,
/// });
/// let mut rt = Runtime::builder()
///     .engine(Engine::best())
///     .mem_size(16 * 1024 * 1024)
///     .caps(caps)
///     .limits(Limits { instruction_limit: 50_000_000, ..Limits::default() })
///     .build(&module)?;
/// let outcome = rt.run_engine();
/// # let _ = outcome;
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Clone, Debug, Default)]
pub struct RuntimeBuilder {
    cfg: RuntimeConfig,
}

impl RuntimeBuilder {
    /// A builder holding [`RuntimeConfig::default`]. Same as
    /// [`Runtime::builder`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set [`RuntimeConfig::engine`] (default: [`Engine::best`]).
    #[must_use]
    pub fn engine(mut self, e: Engine) -> Self {
        self.cfg.engine = e;
        self
    }

    /// Set [`RuntimeConfig::limits`] (default: [`Limits::default`]).
    #[must_use]
    pub fn limits(mut self, l: Limits) -> Self {
        self.cfg.limits = l;
        self
    }

    /// Set [`RuntimeConfig::argv`] (default: `["program"]`).
    #[must_use]
    pub fn argv(mut self, argv: Vec<Vec<u8>>) -> Self {
        self.cfg.argv = argv;
        self
    }

    /// Set [`RuntimeConfig::envp`] (`KEY=VAL` byte strings; default: empty).
    #[must_use]
    pub fn envp(mut self, envp: Vec<Vec<u8>>) -> Self {
        self.cfg.envp = envp;
        self
    }

    /// Set [`RuntimeConfig::mem_size`] (default: 64 MiB) and move
    /// [`RuntimeConfig::stack_top`] to `n`. The builder has no `stack_top`
    /// setter; when `mem_base` is not 0, set `stack_top` in a
    /// [`RuntimeConfig`] and pass it with [`config`](Self::config).
    #[must_use]
    pub fn mem_size(mut self, n: usize) -> Self {
        self.cfg.mem_size = n;
        self.cfg.stack_top = n as u64;
        self
    }

    /// Set [`RuntimeConfig::mem_base`] (default: 0). Does not move
    /// `stack_top`.
    #[must_use]
    pub fn mem_base(mut self, base: u64) -> Self {
        self.cfg.mem_base = base;
        self
    }

    /// Set [`RuntimeConfig::stack_size`] (default: 256 KiB).
    #[must_use]
    pub fn stack_size(mut self, n: u64) -> Self {
        self.cfg.stack_size = n;
        self
    }

    /// Set [`RuntimeConfig::linux_stack`]. Default: on with the `linux`
    /// feature, off without it. Turn it off for guests that set up their
    /// own stack.
    #[must_use]
    pub fn linux_stack(mut self, on: bool) -> Self {
        self.cfg.linux_stack = on;
        self
    }

    /// Set [`RuntimeConfig::hwcap`] (default: `risky_elf::HWCAP_IMAC`).
    #[must_use]
    pub fn hwcap(mut self, hwcap: u64) -> Self {
        self.cfg.hwcap = hwcap;
        self
    }

    /// Set [`RuntimeConfig::mode`] (default: [`RunMode::Userspace`]).
    #[must_use]
    pub fn mode(mut self, mode: RunMode) -> Self {
        self.cfg.mode = mode;
        self
    }

    /// Set [`RuntimeConfig::tracer`] (default: none).
    #[must_use]
    pub fn tracer(mut self, t: Arc<dyn Tracer>) -> Self {
        self.cfg.tracer = Some(t);
        self
    }

    /// Set [`RuntimeConfig::caps`] (default: [`Caps::empty`]).
    #[must_use]
    pub fn caps(mut self, caps: Caps) -> Self {
        self.cfg.caps = caps;
        self
    }

    /// Set [`RuntimeConfig::manifest`]. The `build*` methods return
    /// [`RuntimeError::ManifestUnsatisfied`] if the granted caps do not
    /// cover it.
    #[must_use]
    pub fn manifest(mut self, manifest: Manifest) -> Self {
        self.cfg.manifest = manifest;
        self
    }

    /// Set [`RuntimeConfig::halt_on_cap_deny`] (default: `false`).
    #[must_use]
    pub fn halt_on_cap_deny(mut self, halt: bool) -> Self {
        self.cfg.halt_on_cap_deny = halt;
        self
    }

    /// Replace the accumulated configuration, discarding earlier setter
    /// calls.
    #[must_use]
    pub fn config(mut self, cfg: RuntimeConfig) -> Self {
        self.cfg = cfg;
        self
    }

    /// The configuration accumulated so far.
    #[must_use]
    pub fn current_config(&self) -> &RuntimeConfig {
        &self.cfg
    }

    /// Construct a runtime with [`DefaultHandler`] and [`ContigArena`]
    /// memory. Equivalent to [`Runtime::instantiate`].
    ///
    /// # Errors
    ///
    /// See [`Runtime::instantiate_with`].
    pub fn build(self, module: &Module) -> Result<Runtime, RuntimeError> {
        Runtime::instantiate(module, self.cfg)
    }

    /// Construct a runtime with a custom syscall handler and
    /// [`ContigArena`] memory. Equivalent to [`Runtime::instantiate_with`].
    ///
    /// # Errors
    ///
    /// See [`Runtime::instantiate_with`].
    pub fn build_with<H: SyscallHandler>(
        self,
        module: &Module,
        handler: H,
    ) -> Result<Runtime<H>, RuntimeError> {
        Runtime::instantiate_with(module, self.cfg, handler)
    }

    /// Construct a runtime with `LinuxLike` and [`SparsePages`] memory.
    /// Equivalent to `Runtime::instantiate_sparse`.
    ///
    /// # Errors
    ///
    /// See [`Runtime::instantiate_sparse_with`].
    #[cfg(all(feature = "linux", feature = "sparse"))]
    pub fn build_sparse(
        self,
        module: &Module,
    ) -> Result<Runtime<LinuxLike, SparsePages>, RuntimeError> {
        Runtime::instantiate_sparse(module, self.cfg)
    }

    /// Construct a runtime with a custom syscall handler and
    /// [`SparsePages`] memory. Equivalent to
    /// [`Runtime::instantiate_sparse_with`].
    ///
    /// # Errors
    ///
    /// See [`Runtime::instantiate_sparse_with`].
    #[cfg(feature = "sparse")]
    pub fn build_sparse_with<H: SyscallHandler>(
        self,
        module: &Module,
        handler: H,
    ) -> Result<Runtime<H, SparsePages>, RuntimeError> {
        Runtime::instantiate_sparse_with(module, self.cfg, handler)
    }
}

/// One guest instance: CPU state, guest memory `M`, syscall handler `H`,
/// cumulative limit counters, and a capability mediator built from
/// [`RuntimeConfig::caps`].
///
/// Construct with [`Runtime::builder`] or the `instantiate*` constructors.
/// Execution methods take `&mut self`; a runtime is driven by one thread at a
/// time. Code caches are shared with the [`Module`] and with other runtimes
/// built from it.
pub struct Runtime<H: SyscallHandler = DefaultHandler, M: LoaderMemory = ContigArena> {
    cpu: Cpu64,
    mem: M,
    /// The syscall handler. Public so embedders can read or adjust
    /// handler state between runs, such as `LinuxLike::captured_stdout`.
    pub syscalls: H,
    pub(crate) cfg: RuntimeConfig,
    tohost_addr: Option<u64>,
    /// Heap, mmap, and stack layout computed at construction and passed to
    /// [`SyscallHandler::configure_layout`]. Modifying it afterwards does not
    /// reconfigure the handler.
    pub layout: HeapLayout,
    /// Cumulative limit counters (retired/syscalls/output_bytes/wall_start).
    /// Persists across `run` / `run_slice` invocations so a budget set on
    /// [`RuntimeConfig::limits`] caps the total work the runtime does over
    /// its lifetime, not per call. Reset via [`Runtime::reset_limits`] or
    /// [`Runtime::reset`].
    limit_state: LimitState,
    /// Capability mediator built from [`RuntimeConfig::caps`] at
    /// instantiation. Consulted for host allocation and guest syscall dispatch.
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
    /// backing JitEntry alive independently of the shared cache.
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

/// Errors from runtime construction and snapshot restore.
#[derive(Debug, Error)]
pub enum RuntimeError {
    /// `mem_base + mem_size` overflows, or (with `linux_stack`) the stack
    /// region `[stack_top - stack_size, stack_top)` underflows or starts
    /// below `mem_base`.
    #[error("invalid runtime memory layout")]
    InvalidLayout,
    /// The memory backend rejected an operation: mapping the brk/mmap
    /// region during construction, or (for `Runtime::reset`) a snapshot
    /// whose arena geometry does not match.
    #[error("memory: {0:?}")]
    Mem(risky_core::MemFault),
    /// The ELF loader failed, for example on a segment outside guest memory
    /// or on `linux_stack` without the `linux` feature
    /// (`LoadError::LinuxDisabled`).
    #[error("load: {0}")]
    Load(#[from] risky_elf::LoadError),
    /// With `linux_stack`, `stack_top` is above `mem_base + mem_size`.
    #[error("stack top {stack_top:#x} above arena end {arena_end:#x}")]
    StackOutOfRange {
        /// Configured `stack_top`.
        stack_top: u64,
        /// `mem_base + mem_size`.
        arena_end: u64,
    },
    /// [`Manifest::validate`] rejected the granted caps. This check runs
    /// first; no memory is allocated and the guest never runs.
    #[error("manifest unsatisfied: {0}")]
    ManifestUnsatisfied(#[from] ManifestError),
}

impl<H: SyscallHandler> Runtime<H, ContigArena> {
    /// Construct a runtime with a custom syscall handler and [`ContigArena`]
    /// guest memory.
    ///
    /// Steps, in order: validate `cfg.manifest` against `cfg.caps`; check
    /// the memory and stack geometry; allocate `cfg.mem_size` bytes; load the
    /// ELF segments (and, with `linux_stack`, the initial stack and an RW
    /// brk/mmap region between the program break and the stack); set the
    /// PC to the ELF entry point, `sp`, and `tp`; and call
    /// [`SyscallHandler::configure_layout`] with the computed
    /// [`HeapLayout`]. Limit counters start at zero and the wall clock starts
    /// now.
    ///
    /// # Errors
    ///
    /// - [`RuntimeError::ManifestUnsatisfied`] if the caps do not cover the
    ///   manifest.
    /// - [`RuntimeError::InvalidLayout`] or [`RuntimeError::StackOutOfRange`]
    ///   for inconsistent memory or stack geometry.
    /// - [`RuntimeError::Load`] if the ELF cannot be loaded into the window,
    ///   or if `linux_stack` is set without the `linux` feature.
    /// - [`RuntimeError::Mem`] if the brk/mmap region cannot be mapped.
    pub fn instantiate_with(
        module: &Module,
        cfg: RuntimeConfig,
        syscalls: H,
    ) -> Result<Self, RuntimeError> {
        cfg.manifest.validate(&cfg.caps)?;
        environment::validate(&cfg)?;
        let mut mem = ContigArena::new(cfg.mem_base, cfg.mem_size);
        let mut syscalls = syscalls;
        let at_random = if cfg.linux_stack { syscalls.at_random() } else { [0; 16] };
        let (loaded, layout) = environment::load_memory(module, &cfg, &mut mem, at_random)?;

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

        // configure the handler's brk/mmap region for EVERY
        // construction path (not just the LinuxLike-default `instantiate`).
        // Without this a custom handler saw `mmap_top = 0` and returned
        // `-4096` from guest `mmap` — which glibc-static uses as a valid
        // pointer, faulting early in startup.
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
    /// Construct a runtime with a custom syscall handler and
    /// [`SparsePages`] guest memory.
    ///
    /// Same steps and errors as [`Runtime::instantiate_with`], except that
    /// no window is allocated up front: host memory is allocated per page as
    /// the loader and heap layout map it. `mem_base` and `mem_size` are still
    /// used for the geometry checks. With `jit`, sparse runtimes use the
    /// module's separate `SparsePages` block cache, which is not persisted
    /// to disk.
    pub fn instantiate_sparse_with(
        module: &Module,
        cfg: RuntimeConfig,
        syscalls: H,
    ) -> Result<Self, RuntimeError> {
        cfg.manifest.validate(&cfg.caps)?;
        environment::validate(&cfg)?;
        let mut mem = SparsePages::new();
        let mut syscalls = syscalls;
        let at_random = if cfg.linux_stack { syscalls.at_random() } else { [0; 16] };
        let (loaded, layout) = environment::load_memory(module, &cfg, &mut mem, at_random)?;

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
            // SparsePages JIT : use the Module's dedicated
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
    /// Allocate `len` bytes of guest memory from the host side and return
    /// the guest address.
    ///
    /// The capability mediator is consulted first (and the decision is
    /// reported to [`Tracer::on_cap_check`]); then the call is forwarded to
    /// [`SyscallHandler::host_alloc`]. `LinuxLike` carves `len` bytes,
    /// rounded up to 4 KiB, from the top of its mmap region, the same way a
    /// guest anonymous `mmap` would. The memory is not zeroed if it was used
    /// before. Free it with [`host_free`](Self::host_free).
    ///
    /// # Errors
    ///
    /// - [`AllocError::Denied`] if no [`Cap::Mem`](crate::Cap::Mem) is
    ///   granted. A `Halt` decision is also reported as `Denied`.
    /// - [`AllocError::Unsupported`] from handlers that do not override
    ///   `host_alloc` (including the deny-all default).
    /// - [`AllocError::OutOfMemory`] from `LinuxLike` when `len` is 0 or the
    ///   mmap region is exhausted. The region is empty unless the runtime
    ///   was built with `linux_stack`.
    pub fn host_alloc(&mut self, len: u64) -> Result<u64, AllocError> {
        let op = CapCheck::MemAlloc { len };
        let decision = self.mediator.check(op);
        if let Some(t) = &self.cfg.tracer {
            t.on_cap_check(&op, &decision);
        }
        match decision {
            CapDecision::Allow => self.syscalls.host_alloc(&mut self.mem, len),
            // Halt degrades to a deny here: host_alloc happens outside a
            // run, so there is nothing to abort.
            CapDecision::Deny(_) | CapDecision::Halt(_) => Err(AllocError::Denied),
        }
    }

    /// Release an allocation made by [`host_alloc`](Self::host_alloc).
    /// Forwards to [`SyscallHandler::host_free`] without a capability check.
    /// `LinuxLike` reclaims address space only when `addr` is the most
    /// recent live allocation, so free in reverse allocation order;
    /// out-of-order frees leak address space for the runtime's lifetime.
    pub fn host_free(&mut self, addr: u64, len: u64) {
        self.syscalls.host_free(&mut self.mem, addr, len);
    }
}

impl<H: SyscallHandler, M: LoaderMemory> Runtime<H, M> {
    /// The guest CPU state: integer and FP registers, PC, CSRs, and
    /// `instret`. `instret` equals the cumulative retired-instruction count
    /// as of the end of the last run.
    pub fn cpu(&self) -> &Cpu64 {
        &self.cpu
    }

    /// Mutable guest CPU state, for example to set registers or the PC
    /// before a run. Writing `instret` has no lasting effect: each run
    /// overwrites it from the limit counters.
    pub fn cpu_mut(&mut self) -> &mut Cpu64 {
        &mut self.cpu
    }

    /// The guest memory backend. Accesses through it are subject to the
    /// backend's own bounds and permission checks but not to capability
    /// checks. Code executed by the predecoded interpreter and the JIT is
    /// decoded from the module's ELF bytes, so writing to code pages here
    /// does not change what those engines execute.
    pub fn mem(&mut self) -> &mut M {
        &mut self.mem
    }

    /// Number of entries into native AOT code, counted on the
    /// module-shared image and therefore summed over every runtime built
    /// from the same module. Zero if no image is installed. Requires
    /// `cranelift` on x86-64.
    #[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
    #[must_use]
    pub fn aot_entries(&self) -> u64 {
        self.aot_image.as_ref().map_or(0, |image| image.entries())
    }

    /// Guest instructions retired inside AOT code, summed over every
    /// runtime built from the same module. Counted only if the
    /// `RISKY_AOT_STATS` environment variable was set when the image was
    /// installed; otherwise 0. Requires `cranelift` on x86-64.
    #[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
    #[must_use]
    pub fn aot_retired(&self) -> u64 {
        self.aot_image.as_ref().map_or(0, |image| image.retired())
    }

    /// Copy `len` bytes of guest memory starting at `addr`.
    ///
    /// # Errors
    ///
    /// Returns [`Trap::LoadFault`] with the current PC and the start
    /// `addr` if any byte is unmapped or not readable.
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

    /// Copy `src` into guest memory starting at `addr`.
    ///
    /// # Errors
    ///
    /// Returns [`Trap::StoreFault`] with the current PC and the start
    /// `addr` if any byte is unmapped or not writable. Bytes before the
    /// faulting address may already have been written.
    pub fn write_guest(&mut self, addr: u64, src: &[u8]) -> Result<(), Trap> {
        self.mem
            .write_bytes(addr, src)
            .map_err(|_| Trap::StoreFault {
                pc: self.cpu.pc,
                addr,
            })
    }

    /// Mutable access to the configured [`Limits`]. Changes apply from the
    /// next checkpoint. The cumulative counters are not reset; use
    /// [`reset_limits`](Self::reset_limits) for that.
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

    /// Cumulative limit counters. Updated when a run returns, not while it
    /// executes.
    pub fn limit_state(&self) -> &LimitState {
        &self.limit_state
    }

    /// Reset the cumulative counters to zero and restart the wall clock,
    /// without touching CPU or memory. After a [`RunOutcome::LimitReached`],
    /// this lets the guest continue from where it stopped on the next run.
    /// `cpu().instret` is also reset by the next run.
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

    /// Consult the capability mediator before a boundary-crossing syscall,
    /// then check the path argument of file syscalls, and fire the
    /// `on_cap_check` audit hook once with the final decision.
    ///
    /// When the mediator allows `openat`, `unlinkat`, or the path form of
    /// `newfstatat`, the guest path must also be covered by one granted
    /// [`Cap::File`](crate::Cap::File) with the operations the call needs
    /// (see [`file_syscall_needs`]); the path is normalized first. The call
    /// is denied if the path cannot be read as a NUL-terminated UTF-8 string
    /// of at most 4095 bytes, or if it is relative to a directory descriptor
    /// other than `AT_FDCWD`, because its target cannot be determined. When
    /// [`RuntimeConfig::halt_on_cap_deny`] is set, a `Deny` from either check
    /// escalates to `Halt`; the audit hook sees the escalated decision.
    fn gate_syscall(&self, nr: u64, args: &[u64; 6]) -> CapDecision {
        let op = CapCheck::Syscall { nr, args: *args };
        let mut decision = self.mediator.check(op);
        if matches!(decision, CapDecision::Allow)
            && let Some((name, path_ptr, ops)) = file_syscall_needs(nr, args)
        {
            const AT_FDCWD: i32 = -100;
            let deny = |detail: String| CapDecision::Deny(DenyReason::OutOfScope { detail });
            match self.read_cstr(path_ptr) {
                None => decision = deny(format!("{name} path is not a readable UTF-8 string")),
                Some(path) if !path.starts_with('/') && args[0] as i32 != AT_FDCWD => {
                    decision =
                        deny(format!("{name} path `{path}` is relative to a directory descriptor"));
                }
                Some(path) if !self.cfg.caps.allows_file(&path, ops) => {
                    decision = deny(format!(
                        "{name} path `{path}` needs {ops:?}, outside the granted Cap::File scope"
                    ));
                }
                Some(_) => {}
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

    /// For `write` (64) or `writev` (66) to standard output or standard
    /// error, the number of bytes the guest asks to write; `None` for every
    /// other call. `writev` lengths are summed from the guest's iovec array;
    /// an unreadable entry counts as 0 bytes, since the handler then fails
    /// the call without writing it.
    fn stdio_write_len(&self, nr: u64, args: &[u64; 6]) -> Option<u64> {
        if args[0] != 1 && args[0] != 2 {
            return None;
        }
        match nr {
            64 => Some(args[2]),
            66 => {
                let count = args[2].min(1024);
                let total = (0..count)
                    .map(|i| {
                        let entry = args[1].wrapping_add(i * 16).wrapping_add(8);
                        self.mem.read_u64(entry).unwrap_or(0)
                    })
                    .fold(0u64, u64::saturating_add);
                Some(total)
            }
            _ => None,
        }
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
                // hard abort: the syscall does not execute; PC stays
                // at the ecall so the halt site is inspectable.
                self.finalize_run_state(state);
                return Some(RunOutcome::Halted(reason));
            }
            CapDecision::Allow => {}
        }
        let output = self.stdio_write_len(nr, &args);
        if let Some(requested) = output {
            let limit = self.cfg.limits.output_byte_limit;
            if limit != 0 && state.output_bytes.saturating_add(requested) > limit {
                // The write would exceed the budget: end the run before the
                // handler copies or captures any of it.
                self.finalize_run_state(state);
                self.trace_limit("output_byte_limit");
                return Some(RunOutcome::LimitReached("output_byte_limit"));
            }
        }
        let ctx = SyscallContext {
            cpu: &mut self.cpu,
            mem: &mut self.mem,
            nr,
            args,
        };
        match self.syscalls.dispatch(ctx) {
            SyscallOutcome::Continue => {
                if output.is_some() {
                    let written = self.cpu.x(10) as i64;
                    if written > 0 {
                        state.output_bytes = state.output_bytes.saturating_add(written as u64);
                    }
                }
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

    /// Run with the predecoded interpreter until an outcome is reached,
    /// regardless of [`RuntimeConfig::engine`].
    ///
    /// Instructions are taken from the slots decoded when the module was
    /// built; PCs outside the predecoded executable segments use the
    /// reference step. Instruction semantics match [`run`](Self::run), but
    /// limits and `tohost` are checked only every 256 retired instructions
    /// and after each `ECALL`, so `instruction_limit` can be exceeded by up
    /// to one batch. Returns every [`RunOutcome`] variant under the same
    /// conditions as `run`.
    pub fn run_fast(&mut self) -> RunOutcome {
        // Batch size for amortizing the outer-loop limit + tohost checks.
        // Tradeoff: larger = less overhead but coarser limit precision.
        // 256 retired insts is well below any realistic per-step deadline
        // budget (~µs at MIPS rates) and adds <1% overhead to small loops.
        const BATCH: u64 = 256;

        let mut state = self.limit_state.clone();
        let pre = self.predecoded.clone();
        let has_tohost = self.tohost_addr.is_some();
        let mut checked_generation = None;
        let mut use_slots = true;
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

            // Pre-decoded slots skip the fetch's permission check. If any
            // pre-decoded code is no longer executable (the guest removed
            // `PROT_EXEC`), fetch through memory like the reference
            // interpreter until it is again. Permissions change only between
            // batches (system calls end a batch).
            let generation = self.mem.perm_generation();
            if checked_generation != Some(generation) {
                checked_generation = Some(generation);
                use_slots = pre.executable_in(&self.mem);
            }

            // Inner batch: run up to BATCH instructions without rechecking
            // limits or tohost.
            let batch_end = state.retired + BATCH;
            let outcome = loop {
                if state.retired >= batch_end {
                    break StepOutcome::Ok;
                }
                let pc = self.cpu.pc;
                let slot = if use_slots { pre.slot(pc) } else { None };
                let (outcome, retired) = if let Some(slot) = slot {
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

    /// Run with the reference interpreter until an outcome is reached,
    /// regardless of [`RuntimeConfig::engine`].
    ///
    /// Limits are checked before every instruction, so `instruction_limit`
    /// is exact. In [`RunMode::TestRunner`], `tohost` is polled after every
    /// instruction. Execution resumes from the current CPU state, so a
    /// runtime that stopped with [`RunOutcome::LimitReached`] continues
    /// after [`reset_limits`](Self::reset_limits) or a limit increase.
    ///
    /// Returns [`RunOutcome::Exited`] when the handler exits,
    /// [`RunOutcome::Trapped`] on an unhandled trap,
    /// [`RunOutcome::LimitReached`] at a limit, [`RunOutcome::Halted`] when
    /// a syscall is halted by the capability gate, and
    /// [`RunOutcome::TestSignal`] in test-runner mode.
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
            RunOutcome::TestSignal { raw } => CallResult::TestSignal { raw },
        }
    }
}

// Engine-selectable run + call. On native-JIT hosts the backend must
// implement `JitBackend` so `Engine::Jit` can reach the backend's JIT
// path or an intentional temporary fallback. The two impls are mutually
// exclusive by `cfg`, so there is no overlap.
#[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
impl<H: SyscallHandler, M: JitBackend> Runtime<H, M> {
    /// Run with the engine selected by [`RuntimeConfig::engine`]:
    /// `Reference` calls [`run`](Self::run), `Fast` calls
    /// [`run_fast`](Self::run_fast), and `Jit` calls the backend's
    /// `run_jit`. Outcomes and limit precision are those of the selected
    /// engine.
    ///
    /// With the `jit` feature on x86-64 or AArch64, this method is
    /// available only for memory backends that implement [`JitBackend`].
    pub fn run_engine(&mut self) -> RunOutcome {
        match self.cfg.engine {
            Engine::Reference => self.run(),
            Engine::Fast => self.run_fast(),
            Engine::Jit => M::run_jit_for(self),
        }
    }

    /// Call a guest function and run it with the configured [`Engine`].
    ///
    /// Resolves `target` to a PC, writes `args[0..8]` to `a0..a7` (extra
    /// arguments are ignored), sets `ra` to [`CALL_RETURN_SENTINEL`], sets
    /// the PC, and runs. When the function returns, the fetch from the
    /// sentinel faults and the call reports [`CallResult::Returned`] with
    /// `a0` and `a1`. No other registers are reset: `sp`, `gp`, `tp`, and
    /// memory are whatever the previous run or construction left. Limit
    /// counters are cumulative across calls.
    ///
    /// Other outcomes map one-to-one to [`CallResult`] variants, including
    /// [`RunOutcome::TestSignal`] to [`CallResult::TestSignal`].
    ///
    /// # Errors
    ///
    /// [`CallError::UnknownSymbol`] if a [`CallTarget::Symbol`] is not in the
    /// module's symbol table. The guest state is unchanged in that case.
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
    /// Run with the engine selected by [`RuntimeConfig::engine`]:
    /// `Reference` calls [`run`](Self::run); `Fast` and `Jit` call
    /// [`run_fast`](Self::run_fast), because this build has no native JIT
    /// (the `jit` feature is off or the host is not x86-64 or AArch64).
    pub fn run_engine(&mut self) -> RunOutcome {
        match self.cfg.engine {
            Engine::Reference => self.run(),
            Engine::Fast | Engine::Jit => self.run_fast(),
        }
    }

    /// Call a guest function and run it with the configured [`Engine`]
    /// (`Engine::Jit` uses the predecoded interpreter in this build).
    ///
    /// Resolves `target` to a PC, writes `args[0..8]` to `a0..a7` (extra
    /// arguments are ignored), sets `ra` to [`CALL_RETURN_SENTINEL`], sets
    /// the PC, and runs. When the function returns, the fetch from the
    /// sentinel faults and the call reports [`CallResult::Returned`] with
    /// `a0` and `a1`. No other registers are reset: `sp`, `gp`, `tp`, and
    /// memory are whatever the previous run or construction left. Limit
    /// counters are cumulative across calls.
    ///
    /// Other outcomes map one-to-one to [`CallResult`] variants, including
    /// [`RunOutcome::TestSignal`] to [`CallResult::TestSignal`].
    ///
    /// # Errors
    ///
    /// [`CallError::UnknownSymbol`] if a [`CallTarget::Symbol`] is not in the
    /// module's symbol table. The guest state is unchanged in that case.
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

/// Entry point for [`Runtime::call`].
#[derive(Debug, Clone)]
pub enum CallTarget<'a> {
    /// Absolute guest PC. Not validated before the run starts.
    Addr(u64),
    /// Name looked up with [`Module::symbol`].
    Symbol(&'a str),
}

/// Return address that [`Runtime::call`] places in `ra`.
///
/// When the guest returns, fetching from this address faults with
/// [`Trap::InstructionFault`], which the call path reports as
/// [`CallResult::Returned`]. The address must not be mapped in guest memory;
/// if a guest maps it, a return to it is not detected.
pub const CALL_RETURN_SENTINEL: u64 = 0xdead_beef_dead_be00;

/// Outcome of [`Runtime::call`].
#[derive(Debug, Clone)]
pub enum CallResult {
    /// The function returned to [`CALL_RETURN_SENTINEL`].
    Returned {
        /// Value of `a0` at return (the first return register).
        a0: u64,
        /// Value of `a1` at return (the second return register).
        a1: u64,
    },
    /// The handler exited before the function returned; see
    /// [`RunOutcome::Exited`].
    Exited(i32),
    /// An unhandled trap other than the return fetch; see
    /// [`RunOutcome::Trapped`].
    Trapped(Trap),
    /// A limit was reached before the function returned; see
    /// [`RunOutcome::LimitReached`].
    LimitReached(&'static str),
    /// A syscall was halted by the capability gate; see
    /// [`RunOutcome::Halted`].
    Halted(DenyReason),
    /// Only in [`RunMode::TestRunner`]: the `tohost` word became non-zero
    /// before the function returned; see [`RunOutcome::TestSignal`].
    TestSignal {
        /// Raw value read from `tohost`.
        raw: u64,
    },
}

/// Errors that prevent [`Runtime::call`] from starting the guest. Outcomes
/// of a started call are reported as [`CallResult`].
#[derive(Debug, thiserror::Error)]
pub enum CallError {
    /// The symbol is not in the module's ELF symbol table.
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
    /// Construct a runtime with [`DefaultHandler`] (deny-all in this build)
    /// and [`ContigArena`] memory.
    ///
    /// # Errors
    ///
    /// See [`Runtime::instantiate_with`].
    pub fn instantiate(module: &Module, cfg: RuntimeConfig) -> Result<Self, RuntimeError> {
        Self::instantiate_with(module, cfg, DefaultHandler::default())
    }

    /// A [`RuntimeBuilder`] with [`RuntimeConfig::default`].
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

/// For a syscall whose path argument is checked against
/// [`Cap::File`](crate::Cap::File), return its name, the guest address of
/// the path, and the file operations it needs. Returns `None` for other
/// syscalls and for `newfstatat` on a descriptor (`AT_EMPTY_PATH`), whose
/// access was checked when the descriptor was opened.
///
/// | Syscall | Operations |
/// | --- | --- |
/// | `openat` with `O_RDONLY` | read |
/// | `openat` with `O_WRONLY` | write |
/// | `openat` with `O_RDWR` | read and write |
/// | `openat` with `O_CREAT`, `O_TRUNC`, or `O_APPEND` | adds write |
/// | `openat` with `O_PATH` | stat |
/// | `unlinkat` | write |
/// | `newfstatat` with a path | stat |
fn file_syscall_needs(nr: u64, args: &[u64; 6]) -> Option<(&'static str, u64, FileOps)> {
    const O_ACCMODE: u64 = 0o3;
    const O_CREAT: u64 = 0o100;
    const O_TRUNC: u64 = 0o1000;
    const O_APPEND: u64 = 0o2000;
    const O_PATH: u64 = 0o10000000;
    const AT_EMPTY_PATH: u64 = 0x1000;
    let none = FileOps { read: false, write: false, stat: false };
    match nr {
        56 => {
            let flags = args[2];
            let ops = if flags & O_PATH != 0 {
                FileOps { stat: true, ..none }
            } else {
                let mode = flags & O_ACCMODE;
                FileOps {
                    read: mode == 0 || mode == 2,
                    write: mode != 0 || flags & (O_CREAT | O_TRUNC | O_APPEND) != 0,
                    stat: false,
                }
            };
            Some(("openat", args[1], ops))
        }
        35 => Some(("unlinkat", args[1], FileOps { write: true, ..none })),
        79 if args[3] & AT_EMPTY_PATH == 0 => {
            Some(("newfstatat", args[1], FileOps { stat: true, ..none }))
        }
        _ => None,
    }
}
