//! Optional Linux adapter constructors and state snapshots.
use super::*;
#[cfg(feature = "snapshot")]
use risky_memory::ArenaSnapshot;
#[cfg(feature = "snapshot")]
use risky_syscall::LinuxLikeSnapshot;

#[cfg(feature = "linux")]
#[cfg(feature = "sparse")]
impl Runtime<LinuxLike, SparsePages> {
    /// SparsePages flavour of [`Runtime::instantiate`] (LinuxLike default).
    pub fn instantiate_sparse(module: &Module, cfg: RuntimeConfig) -> Result<Self, RuntimeError> {
        Self::instantiate_sparse_with(module, cfg, LinuxLike::new())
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
    #[cfg(feature = "snapshot")]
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
            #[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
            jit_cache: module.jit_cache_sparse.clone(),
            #[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
            jit_local: std::collections::HashMap::new(),
            #[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
            aot_image: None,
        }
    }
}

#[cfg(feature = "linux")]
impl Runtime<LinuxLike> {
    /// Start a fluent [`RuntimeBuilder`]. The recommended entry point
    /// for constructing a Runtime.
    #[must_use]
    pub fn builder() -> RuntimeBuilder {
        RuntimeBuilder::new()
    }

    /// Default instantiation with the LinuxLike handler.
    pub fn instantiate(module: &Module, cfg: RuntimeConfig) -> Result<Self, RuntimeError> {
        Self::instantiate_with(module, cfg, LinuxLike::new())
    }

    /// Instantiate a fresh Runtime starting at a previously captured
    /// snapshot. The Module supplies the predecoded code + ELF bytes
    /// (shared via Arc); the snapshot supplies CPU + memory + handler
    /// state.
    ///
    /// Faster than `instantiate(); reset()` because the arena is sized
    /// to match the snapshot up-front and skips the ELF re-load pass.
    #[cfg(feature = "snapshot")]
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
            #[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
            jit_cache: module.jit_cache.clone(),
            #[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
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
    #[cfg(feature = "snapshot")]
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
    #[cfg(feature = "snapshot")]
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
#[cfg(feature = "snapshot")]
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
