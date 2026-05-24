//! Per-Module shared JIT block cache.
//!
//! The cache lives on the [`crate::Module`] (held via `Arc`) and is
//! consulted by `Runtime::dispatch_jit`. Sharing it at the Module level
//! means:
//! - Multiple `Runtime` instances of the same Module share compiled blocks.
//! - Snapshot/reset cycles preserve the JIT cache (was per-Runtime before).
//! - The cache survives any `Runtime` drop as long as the Module is alive.
//!
//! Negative caching: the `Option` slot records "compile attempted, no
//! useful output" so we don't retry on every iteration (e.g. memcpy's
//! inner loop terminator was the original offender).
//!
//! Gating: this module is only compiled on aarch64 (the inclusion site
//! in `lib.rs` is cfg-gated), so we don't need an inner `#![cfg]`.

use risky_core::{Cpu64, Predecoded};
use risky_memory::ContigArena;
use std::collections::HashMap;
use std::sync::{Arc, RwLock};

/// Function pointer + backing executable mapping for one compiled block.
/// Held in the cache via `Arc<JitEntry>` so multiple Runtimes (and
/// post-snapshot replays) can dispatch the same block.
pub(crate) struct JitEntry {
    /// Pointer to the start of native code. Stable for the lifetime of
    /// `mem` (we never relocate after writing).
    pub(crate) entry: extern "C" fn(*mut Cpu64, *mut ContigArena) -> u64,
    /// Owns the executable mapping; dropping it unmaps.
    #[allow(dead_code)]
    mem: risky_jit::ExecMem,
}

/// Shared block cache keyed by guest start-PC. `None` records a
/// negative result (compile attempted, produced nothing useful).
pub(crate) struct JitBlockCache {
    map: RwLock<HashMap<u64, Option<Arc<JitEntry>>>>,
}

impl Default for JitBlockCache {
    fn default() -> Self {
        Self::new()
    }
}

impl JitBlockCache {
    pub(crate) fn new() -> Self {
        Self { map: RwLock::new(HashMap::new()) }
    }

    /// Hot path lookup with read lock, falling through to compile +
    /// write lock on miss. The compile happens *without* the lock held,
    /// then re-inserts under a write lock; if two threads race to
    /// compile the same PC, both succeed but only one entry wins (the
    /// other is dropped).
    pub(crate) fn get_or_compile(
        &self,
        predecoded: &Predecoded,
        pc: u64,
    ) -> Option<Arc<JitEntry>> {
        if let Some(slot) = self.map.read().expect("jit cache poisoned").get(&pc) {
            return slot.clone();
        }
        let entry = compile_one(predecoded, pc).map(Arc::new);
        let mut guard = self.map.write().expect("jit cache poisoned");
        guard.entry(pc).or_insert(entry).clone()
    }
}

fn compile_one(predecoded: &Predecoded, pc: u64) -> Option<JitEntry> {
    let block = risky_jit::compile_block(predecoded, pc)?;
    let mut mem = risky_jit::ExecMem::alloc(block.bytes.len()).ok()?;
    mem.write(&block.bytes);
    mem.finalize();
    // SAFETY: codegen emits valid AArch64 ending in `ret` with the
    // documented two-arg `extern "C"` shape.
    let entry: extern "C" fn(*mut Cpu64, *mut ContigArena) -> u64 =
        unsafe { mem.as_fn() };
    Some(JitEntry { entry, mem })
}
