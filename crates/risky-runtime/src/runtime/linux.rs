//! Optional Linux adapter constructors and state snapshots.
use super::*;
#[cfg(feature = "snapshot")]
use risky_memory::ArenaSnapshot;
#[cfg(feature = "snapshot")]
use risky_syscall::LinuxLikeSnapshot;

#[cfg(feature = "linux")]
#[cfg(feature = "sparse")]
impl Runtime<LinuxLike, SparsePages> {
    /// Construct a runtime with a fresh `LinuxLike` handler and
    /// [`SparsePages`] memory.
    ///
    /// # Errors
    ///
    /// See [`Runtime::instantiate_sparse_with`].
    pub fn instantiate_sparse(module: &Module, cfg: RuntimeConfig) -> Result<Self, RuntimeError> {
        Self::instantiate_sparse_with(module, cfg, LinuxLike::new())
    }

    /// Create a runtime whose guest memory shares `template`'s pages
    /// copy-on-write ([`SparsePages::cow_clone`]). No page is copied and
    /// the ELF is not reloaded; the first write to a shared 4 KiB page
    /// copies that page.
    ///
    /// Copied from the template: CPU state, heap layout, the full
    /// [`RuntimeConfig`] (caps, limits, engine, tracer, mode), the
    /// capability mediator, and the `LinuxLike` state captured by
    /// [`LinuxLikeSnapshot`] (brk and mmap cursors, captured stdout and
    /// stderr, `passthrough_io`). Not copied: the virtual filesystem (the
    /// new handler has an empty one) and the limit counters (they start at
    /// zero with a fresh wall clock).
    ///
    /// `module` must be the module the template was built from (or a
    /// clone); it supplies the predecoded code and JIT caches. Passing a
    /// different module is not detected and makes the engines execute that
    /// module's code against the template's memory.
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
    /// A [`RuntimeBuilder`] with [`RuntimeConfig::default`].
    #[must_use]
    pub fn builder() -> RuntimeBuilder {
        RuntimeBuilder::new()
    }

    /// Construct a runtime with a fresh `LinuxLike` handler and
    /// [`ContigArena`] memory. `LinuxLike::new` has an empty virtual
    /// filesystem and forwards guest stdout and stderr to the host
    /// (`passthrough_io`); use [`Runtime::instantiate_with`] to supply a
    /// configured handler.
    ///
    /// # Errors
    ///
    /// See [`Runtime::instantiate_with`].
    pub fn instantiate(module: &Module, cfg: RuntimeConfig) -> Result<Self, RuntimeError> {
        Self::instantiate_with(module, cfg, LinuxLike::new())
    }

    /// Construct a runtime directly from a snapshot, without loading the
    /// ELF.
    ///
    /// The snapshot supplies CPU state, guest memory, the `LinuxLike` state,
    /// the `tohost` address, and the heap layout. Everything else comes from
    /// [`RuntimeConfig::default`]: **empty caps, default limits,
    /// [`Engine::best`], no tracer, and no manifest**, regardless of the
    /// configuration of the runtime that took the snapshot. The handler's
    /// virtual filesystem is empty. Adjust limits afterwards with
    /// [`Runtime::limits_mut`]; caps cannot be changed after construction.
    ///
    /// `module` must be the module the snapshot was taken from; a mismatch
    /// is not detected.
    ///
    /// # Errors
    ///
    /// Currently always returns `Ok`.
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

    /// Capture CPU state, a full copy of guest memory, the `LinuxLike`
    /// state in [`LinuxLikeSnapshot`], the `tohost` address, and the heap
    /// layout.
    ///
    /// Not captured: the module, the [`RuntimeConfig`] (caps, limits,
    /// engine, tracer), the limit counters, and the handler's virtual
    /// filesystem, including open file descriptors' VFS state.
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

    /// Restore CPU state, guest memory, `LinuxLike` state, the `tohost`
    /// address, and the heap layout from `snap`, and reset the limit
    /// counters and wall clock. The configuration (caps, limits, engine,
    /// tracer) and the handler's virtual filesystem are kept.
    ///
    /// `snap` should come from a runtime of the same module; only the arena
    /// geometry is checked.
    ///
    /// # Errors
    ///
    /// [`RuntimeError::Mem`] if the snapshot's base address, size, or region
    /// table does not match this runtime's arena. Nothing is modified in
    /// that case.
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

/// Guest state captured by [`Runtime::snapshot`] and restored by
/// [`Runtime::reset`] or [`Runtime::instantiate_from`]. Requires the
/// `snapshot` feature.
///
/// A snapshot holds a full copy of the guest memory window and does not
/// include the runtime configuration or the virtual filesystem.
#[derive(Clone, Debug)]
#[cfg(feature = "snapshot")]
pub struct Snapshot {
    /// CPU state at the snapshot point.
    pub cpu: Cpu64,
    /// Guest memory bytes and mapped regions.
    pub arena: ArenaSnapshot,
    /// `LinuxLike` state: brk and mmap cursors, captured output,
    /// `passthrough_io`, and unknown-syscall counts.
    pub syscalls: LinuxLikeSnapshot,
    /// Configured `tohost` poll address, if any.
    pub tohost_addr: Option<u64>,
    /// Heap, mmap, and stack layout.
    pub layout: HeapLayout,
}
