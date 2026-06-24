//! Per-Module shared JIT block cache + block-linking patch registry.
//!
//! The cache lives on the [`crate::Module`] (held via `Arc`) and is
//! consulted by `Runtime::dispatch_jit`. Sharing it at the Module level
//! means:
//! - Multiple `Runtime` instances of the same Module share compiled blocks.
//! - Snapshot/reset cycles preserve the JIT cache (was per-Runtime before).
//! - The cache survives any `Runtime` drop as long as the Module is alive.
//!
//! Negative caching: the `Option` slot records "compile attempted, no
//! useful output" so we don't retry on every iteration.
//!
//! ## Block linking (M7)
//!
//! When the JIT compiles a block whose terminator targets a constant
//! PC, codegen emits a tail-call sequence with an 8-byte pool entry
//! living at the end of the block. The pool entry initially points to
//! [`risky_jit::jit_exit_to_runtime`] — a tiny trampoline that returns
//! `STOP_NEXT_BLOCK` to the runtime.
//!
//! Once the target block compiles, the cache patches the pool entry
//! in place to point at the target's entry function. The patch is an
//! 8-byte store. Platforms with finalized RX mappings temporarily flip
//! the page writable through `ExecMem`; Apple Silicon also uses its
//! per-thread W^X toggle and `dsb ish` as part of that path.
//!
//! Gating: this module is compiled on native-JIT hosts (the inclusion
//! site in `lib.rs` is cfg-gated).

use risky_core::{Cpu64, Predecoded};
use risky_jit::LinkSite;
use risky_memory::ContigArena;
use std::collections::HashMap;
use std::sync::{Arc, RwLock};

/// Function pointer + backing executable mapping for one compiled block.
/// Held in the cache via `Arc<JitEntry>` so multiple Runtimes (and
/// post-snapshot replays) can dispatch the same block.
pub(crate) struct JitEntry {
    /// Raw entry-point address. Stored as `usize` so the same cache
    /// works for any memory-backend type — the dispatch site
    /// transmutes to `extern "C" fn(*mut Cpu64, *mut M) -> u64`
    /// for the active backend. Calling-convention is identical
    /// across backends (the 2nd arg is just a pointer), so the
    /// transmute is sound.
    pub(crate) entry: usize,
    /// Owns the executable mapping; dropping it unmaps. Also the
    /// patching surface for block-linking pool entries.
    pub(crate) mem: risky_jit::ExecMem,
    /// Linkable pool entries in this block — used at patch time.
    /// Empty for self-loop blocks and Unsupported/Stop tails.
    link_sites: Vec<LinkSite>,
    /// Guest instruction count from `CompiledBlock` — number of RISC-V
    /// ops this block retires per invocation (per-iter for self-loop
    /// blocks). Used by `BlockStats` telemetry.
    pub(crate) instr_count: u32,
}

/// One row of the per-Module JIT block cache stats — describes a
/// compiled block for diagnostic dumps (used by the M8 profiling
/// spike to inspect host-ops-per-guest-op ratios). Retrieve a list
/// of these via [`Module::jit_stats`](crate::Module::jit_stats).
#[derive(Clone, Debug)]
pub struct BlockStat {
    /// Guest start PC.
    pub start_pc: u64,
    /// Guest instructions retired per block invocation (per-iter
    /// for self-loop blocks).
    pub instr_count: u32,
    /// Host machine code size in bytes, including any link-pool
    /// entries at the end.
    pub host_bytes: usize,
    /// Number of patchable link sites in the block — direct
    /// indicator of how many cross-block transfers can become
    /// `br`-tail-calls once their targets compile.
    pub link_sites: usize,
}

/// Mutable cache state — block table + pending-link registry. Wrapped
/// in a single RwLock so dispatch lookups can be reader-parallel; the
/// patching happens only under the writer side.
struct JitState {
    blocks: HashMap<u64, Option<Arc<JitEntry>>>,
    /// Pending block-link patches, keyed by target_pc. When a block
    /// with that start_pc gets inserted, each entry's pool gets
    /// patched to point at the new block's entry.
    pending: HashMap<u64, Vec<PendingLink>>,
}

struct PendingLink {
    /// Source block whose pool entry we'll patch. Keepalive: ensures
    /// the executable mapping is still around when we patch.
    source: Arc<JitEntry>,
    /// Byte offset of the pool entry within the source's executable
    /// memory.
    pool_offset: usize,
}

/// Shared block cache keyed by guest start-PC. `None` records a
/// negative result (compile attempted, produced nothing useful).
pub(crate) struct JitBlockCache {
    state: RwLock<JitState>,
}

impl Default for JitBlockCache {
    fn default() -> Self {
        Self::new()
    }
}

impl JitBlockCache {
    pub(crate) fn new() -> Self {
        Self {
            state: RwLock::new(JitState {
                blocks: HashMap::new(),
                pending: HashMap::new(),
            }),
        }
    }

    /// Snapshot the cache as a list of [`BlockStat`] rows. Diagnostic
    /// surface for the M8 profiling spike — useful for understanding
    /// per-block host-bytes / guest-ops ratios and link-site counts.
    /// Negative entries (compile-failed PCs) are omitted.
    pub(crate) fn stats(&self) -> Vec<BlockStat> {
        let guard = self.state.read().expect("jit cache poisoned");
        guard
            .blocks
            .iter()
            .filter_map(|(pc, slot)| {
                slot.as_ref().map(|entry| BlockStat {
                    start_pc: *pc,
                    instr_count: entry.instr_count,
                    host_bytes: entry.mem.len(),
                    link_sites: entry.link_sites.len(),
                })
            })
            .collect()
    }

    /// Hot path lookup with read lock, falling through to compile +
    /// write lock on miss. The compile happens *without* the lock held,
    /// then re-inserts under a write lock; if two threads race to
    /// compile the same PC, both succeed but only one entry wins (the
    /// other is dropped).
    ///
    /// Insertion under the write lock also resolves block-link
    /// patches in both directions:
    /// 1. Every link in the new block targets some PC — if that PC's
    ///    block is already in the cache, patch the pool entry to it
    ///    immediately; else record a pending link.
    /// 2. The new block itself may be the target of pending links from
    ///    earlier blocks — patch each of those pools to point at this
    ///    block's entry, then drop the pending list.
    pub(crate) fn get_or_compile(
        &self,
        predecoded: &Predecoded,
        pc: u64,
        backend: risky_jit::BackendKind,
        tracer: Option<&dyn crate::Tracer>,
    ) -> Option<Arc<JitEntry>> {
        // Fast path: read lock + lookup.
        if let Some(slot) = self
            .state
            .read()
            .expect("jit cache poisoned")
            .blocks
            .get(&pc)
        {
            return slot.clone();
        }
        // Slow path: compile outside the lock, then insert + patch
        // links under the writer side.
        let entry = compile_one(predecoded, pc, backend).map(Arc::new);
        let mut state = self.state.write().expect("jit cache poisoned");
        // Race-safe insert: another thread may have inserted already.
        if let Some(existing) = state.blocks.get(&pc) {
            return existing.clone();
        }
        // Resolve outgoing links from this block first (initialize any
        // pool entry whose target is already in the cache).
        if let Some(ref e) = entry {
            for ls in &e.link_sites {
                if let Some(Some(target)) = state.blocks.get(&ls.target_pc) {
                    patch_pool(e, ls.pool_offset, target.entry);
                } else {
                    state
                        .pending
                        .entry(ls.target_pc)
                        .or_default()
                        .push(PendingLink {
                            source: Arc::clone(e),
                            pool_offset: ls.pool_offset,
                        });
                }
            }
        }
        // Resolve incoming links to this block (the new block's
        // start_pc may be the target_pc of pending links from earlier
        // blocks). Patch each source's pool entry to point at us.
        if let Some(ref e) = entry
            && let Some(pending) = state.pending.remove(&pc)
        {
            for link in pending {
                patch_pool(&link.source, link.pool_offset, e.entry);
            }
        }
        state.blocks.insert(pc, entry.clone());
        // Fire the compile hook for the entry we just installed. Note:
        // in a compile race the losing thread returns early above
        // (without firing), so this reports blocks actually installed
        // rather than every codegen invocation.
        if let (Some(t), Some(e)) = (tracer, &entry) {
            t.on_block_compile(pc, e.instr_count as usize);
        }
        entry
    }
}

/// Patch a single block's pool entry to point at `target_entry`.
/// Wrapped here so call sites stay readable.
fn patch_pool(source: &Arc<JitEntry>, pool_offset: usize, target_entry: usize) {
    let target_addr = target_entry as u64;
    // SAFETY: `pool_offset` came from the block's own `link_sites`
    // and was emitted 8-byte aligned by codegen; the mapping is
    // alive as long as `source` Arc keeps it.
    unsafe {
        source.mem.patch_u64(pool_offset, target_addr);
    }
}

fn compile_one(
    predecoded: &Predecoded,
    pc: u64,
    backend: risky_jit::BackendKind,
) -> Option<JitEntry> {
    let block = risky_jit::compile_block_for(predecoded, pc, backend)?;
    let mut mem = risky_jit::ExecMem::alloc(block.bytes.len()).ok()?;
    mem.write(&block.bytes);
    mem.finalize();
    // SAFETY: codegen emits valid host machine code with the
    // documented two-arg `extern "C"` shape; the entry point is at
    // offset 0.
    // We store the raw address — the dispatch site transmutes to
    // the backend-specific fn pointer type at call time.
    let entry: extern "C" fn(*mut Cpu64, *mut ContigArena) -> u64 = unsafe { mem.as_fn() };
    Some(JitEntry {
        entry: entry as usize,
        mem,
        link_sites: block.link_sites,
        instr_count: block.instr_count,
    })
}
