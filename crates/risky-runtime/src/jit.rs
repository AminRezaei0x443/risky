//! Per-Module shared JIT block cache + block-linking patch registry.
//!
//! The cache lives on the [`crate::Module`] (held via `Arc`) and is
//! consulted by `Runtime::dispatch_jit`. Sharing it at the Module level
//! means:
//! - Multiple `Runtime` instances of the same Module share compiled blocks.
//! - Snapshot/reset cycles preserve the JIT cache.
//! - The cache survives any `Runtime` drop as long as the Module is alive.
//!
//! Negative caching: the `Option` slot records "compile attempted, no
//! useful output" so we don't retry on every iteration.
//!
//! ## Block linking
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
use risky_jit::{CompiledBlock, LinkSite};
use risky_memory::ContigArena;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};

const CACHE_MAGIC: &[u8; 8] = b"RSKJITC1";
/// 3: the header records [`risky_jit::helper_fingerprint`], the absolute
/// helper addresses the cached code embeds. It is not part of the file name:
/// it changes with every process under address-space randomization, and a
/// mismatch only means the file is recompiled and rewritten.
/// 4: the header also records [`risky_jit::layout_fingerprint`], which the
/// file name carries too.
const CACHE_FORMAT_VERSION: u32 = 4;
/// Version of the contract between cached machine code and the running
/// process: helper calling conventions and the `Cpu64` layout. Bump it
/// whenever cached code would behave differently in a new build. 3: the
/// floating-point helper takes the rounding mode in its operation tag, so
/// older blocks (with zero there) would round to nearest even. 4: the
/// `ContigArena` fields generated code reads moved. Layout changes are also
/// caught by the layout fingerprint in the header and file name.
const JIT_CACHE_ABI_VERSION: u32 = 4;
const JIT_CACHE_VERSION: &str = concat!("risky-jit/", env!("CARGO_PKG_VERSION"));
static CACHE_STORE_SEQ: AtomicU64 = AtomicU64::new(0);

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
    /// Entry used by a compatible native linked edge. For canonical blocks
    /// this equals `entry`; register-resident x86_64 blocks point past their
    /// save/load prologue.
    pub(crate) linked_entry: usize,
    /// Whether `linked_entry` requires the x86_64 resident-register frame.
    pub(crate) resident_abi: bool,
    /// Owns the executable mapping; dropping it unmaps. Cached blocks
    /// reloaded from disk may share one mapping, so link-pool patching
    /// uses `code_offset + pool_offset`.
    pub(crate) mem: Arc<risky_jit::ExecMem>,
    /// Byte offset of this block inside `mem`.
    code_offset: usize,
    /// Guest PC immediately after the scanned block.
    end_pc: u64,
    /// Linkable pool entries in this block — used at patch time.
    /// Empty for self-loop blocks and Unsupported/Stop tails.
    link_sites: Vec<LinkSite>,
    /// Persisted relative form of `linked_entry`.
    linked_entry_offset: Option<usize>,
    /// Normalized machine-code bytes used for OnDisk persistence. Link-pool
    /// entries are zeroed because the trampoline address is process-local.
    code_bytes: Arc<[u8]>,
    /// Guest instruction count from `CompiledBlock` — number of RISC-V
    /// ops this block retires per invocation (per-iter for self-loop
    /// blocks). Used by `BlockStats` telemetry.
    pub(crate) instr_count: u32,
}

/// Serialized/native block payload accepted by the OnDisk cache loader.
#[derive(Clone)]
pub(crate) struct CachedBlock {
    start_pc: u64,
    end_pc: u64,
    instr_count: u32,
    code_bytes: Arc<[u8]>,
    link_sites: Vec<LinkSite>,
    linked_entry_offset: Option<usize>,
}

/// Versioned persistent native-code cache for one module hash.
pub(crate) struct OnDiskCache {
    path: PathBuf,
    module_hash: [u8; 32],
}

/// Statistics for one compiled block, returned by
/// [`Module::jit_stats`](crate::Module::jit_stats). Requires `jit` on x86-64
/// or AArch64.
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
    /// Number of direct-branch exits that can be patched to jump straight
    /// to their target block once it is compiled.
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
    disk: Option<OnDiskCache>,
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
            disk: None,
        }
    }

    /// Build or reuse a process-local cache backed by an on-disk native-code
    /// cache. The on-disk file remains the cross-process source of truth; the
    /// weak registry avoids repeatedly decoding and rehydrating the same cache
    /// while an equivalent Module is already alive in this process.
    pub(crate) fn from_ondisk(disk: OnDiskCache) -> Arc<Self> {
        let key = disk.path.clone();
        {
            let guard = ondisk_cache_registry()
                .lock()
                .expect("jit cache registry poisoned");
            if let Some(cache) = guard.get(&key).and_then(Weak::upgrade) {
                return cache;
            }
        }

        let blocks = disk.load();
        let cache = Arc::new(Self::with_ondisk(disk, blocks));
        let mut guard = ondisk_cache_registry()
            .lock()
            .expect("jit cache registry poisoned");
        if let Some(existing) = guard.get(&key).and_then(Weak::upgrade) {
            existing
        } else {
            guard.insert(key, Arc::downgrade(&cache));
            cache
        }
    }

    /// Build a cache preloaded from an on-disk native-code cache.
    fn with_ondisk(disk: OnDiskCache, blocks: Vec<CachedBlock>) -> Self {
        let entries = entries_from_cached_blocks(blocks);
        let mut state = JitState {
            blocks: HashMap::with_capacity(entries.len()),
            pending: HashMap::new(),
        };
        preload_entries(&mut state, entries);
        
        Self {
            state: RwLock::new(state),
            disk: Some(disk),
        }
    }

    /// One [`BlockStat`] per successfully compiled block. Negative entries
    /// (compile-failed PCs) are omitted.
    pub(crate) fn stats(&self) -> Vec<BlockStat> {
        let guard = self.state.read().expect("jit cache poisoned");
        guard
            .blocks
            .iter()
            .filter_map(|(pc, slot)| {
                slot.as_ref().map(|entry| BlockStat {
                    start_pc: *pc,
                    instr_count: entry.instr_count,
                    host_bytes: entry.code_bytes.len(),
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
        install_entry(&mut state, pc, entry.clone());
        // Fire the compile hook for the entry we just installed. Note:
        // in a compile race the losing thread returns early above
        // (without firing), so this reports blocks actually installed
        // rather than every codegen invocation.
        if let (Some(t), Some(e)) = (tracer, &entry) {
            t.on_block_compile(pc, e.instr_count as usize);
        }
        let snapshot = if entry.is_some() {
            self.disk.as_ref().map(|_| snapshot_blocks(&state))
        } else {
            None
        };
        drop(state);
        if let (Some(disk), Some(blocks)) = (&self.disk, snapshot) {
            disk.store(&blocks);
        }
        entry
    }
}

fn ondisk_cache_registry() -> &'static Mutex<HashMap<PathBuf, Weak<JitBlockCache>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<PathBuf, Weak<JitBlockCache>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

struct ModuleHashEntry {
    bytes: Weak<[u8]>,
    hash: [u8; 32],
}

fn module_hash_registry() -> &'static Mutex<HashMap<usize, Vec<ModuleHashEntry>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<usize, Vec<ModuleHashEntry>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn install_entry(state: &mut JitState, pc: u64, entry: Option<Arc<JitEntry>>) {
    // Resolve outgoing links from this block first (initialize any pool
    // entry whose target is already in the cache).
    if let Some(ref e) = entry {
        for ls in &e.link_sites {
            if let Some(Some(target)) = state.blocks.get(&ls.target_pc) {
                if let Some(target_entry) = compatible_link_target(e, target) {
                    patch_pool(e, ls.pool_offset, target_entry);
                }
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
    // Resolve incoming links to this block (the new block's start_pc may
    // be the target_pc of pending links from earlier blocks). Patch each
    // source's pool entry to point at us.
    if let Some(ref e) = entry
        && let Some(pending) = state.pending.remove(&pc)
    {
        for link in pending {
            if let Some(target_entry) = compatible_link_target(&link.source, e) {
                patch_pool(&link.source, link.pool_offset, target_entry);
            }
        }
    }
    state.blocks.insert(pc, entry);
}

fn preload_entries(state: &mut JitState, entries: Vec<(u64, JitEntry)>) {
    let mut loaded = Vec::with_capacity(entries.len());
    for (pc, entry) in entries {
        let entry = Arc::new(entry);
        state.blocks.insert(pc, Some(Arc::clone(&entry)));
        loaded.push(entry);
    }
    for entry in loaded {
        for ls in &entry.link_sites {
            if let Some(Some(target)) = state.blocks.get(&ls.target_pc) {
                if let Some(target_entry) = compatible_link_target(&entry, target) {
                    patch_pool(&entry, ls.pool_offset, target_entry);
                }
            } else {
                state
                    .pending
                    .entry(ls.target_pc)
                    .or_default()
                    .push(PendingLink {
                        source: Arc::clone(&entry),
                        pool_offset: ls.pool_offset,
                    });
            }
        }
    }
}

fn compatible_link_target(source: &JitEntry, target: &JitEntry) -> Option<usize> {
    if source.resident_abi {
        target.resident_abi.then_some(target.linked_entry)
    } else {
        Some(target.entry)
    }
}

fn snapshot_blocks(state: &JitState) -> Vec<CachedBlock> {
    let mut blocks: Vec<CachedBlock> = state
        .blocks
        .iter()
        .filter_map(|(pc, slot)| {
            slot.as_ref().map(|entry| CachedBlock {
                start_pc: *pc,
                end_pc: entry.end_pc,
                instr_count: entry.instr_count,
                code_bytes: Arc::clone(&entry.code_bytes),
                link_sites: entry.link_sites.clone(),
                linked_entry_offset: entry.linked_entry_offset,
            })
        })
        .collect();
    blocks.sort_by_key(|b| b.start_pc);
    blocks
}

/// Patch a single block's pool entry to point at `target_entry`.
/// Wrapped here so call sites stay readable.
fn patch_pool(source: &Arc<JitEntry>, pool_offset: usize, target_entry: usize) {
    let target_addr = target_entry as u64;
    let Some(abs_offset) = source.code_offset.checked_add(pool_offset) else {
        return;
    };
    // SAFETY: `pool_offset` came from the block's own `link_sites`
    // and was emitted 8-byte aligned by codegen; the mapping is
    // alive as long as `source` Arc keeps it.
    unsafe {
        source.mem.patch_u64(abs_offset, target_addr);
    }
}

fn compile_one(
    predecoded: &Predecoded,
    pc: u64,
    backend: risky_jit::BackendKind,
) -> Option<JitEntry> {
    let block = risky_jit::compile_block_for(predecoded, pc, backend)?;
    entry_from_compiled_block(block)
}

fn entry_from_compiled_block(block: CompiledBlock) -> Option<JitEntry> {
    let mut exec_bytes = block.bytes.clone();
    let unresolved_target = if block.linked_entry_offset.is_some() {
        0
    } else {
        jit_exit_addr()
    };
    patch_link_pools(&mut exec_bytes, &block.link_sites, unresolved_target)?;
    let mut code_bytes = block.bytes;
    patch_link_pools(&mut code_bytes, &block.link_sites, 0)?;
    entry_from_parts(
        block.end_pc,
        block.instr_count,
        code_bytes.into(),
        block.link_sites,
        block.linked_entry_offset,
        &exec_bytes,
    )
}

fn entry_from_parts(
    end_pc: u64,
    instr_count: u32,
    code_bytes: Arc<[u8]>,
    link_sites: Vec<LinkSite>,
    linked_entry_offset: Option<usize>,
    exec_bytes: &[u8],
) -> Option<JitEntry> {
    let mut mem = risky_jit::ExecMem::alloc(exec_bytes.len()).ok()?;
    mem.write(exec_bytes);
    mem.finalize();
    // SAFETY: codegen emits valid host machine code with the
    // documented two-arg `extern "C"` shape; the entry point is at
    // offset 0.
    // We store the raw address — the dispatch site transmutes to
    // the backend-specific fn pointer type at call time.
    let entry: extern "C" fn(*mut Cpu64, *mut ContigArena) -> u64 = unsafe { mem.as_fn() };
    let entry = entry as usize;
    let linked_entry = entry.checked_add(linked_entry_offset.unwrap_or(0))?;
    let mem = Arc::new(mem);
    Some(JitEntry {
        entry,
        linked_entry,
        resident_abi: linked_entry_offset.is_some(),
        mem,
        code_offset: 0,
        end_pc,
        link_sites,
        linked_entry_offset,
        code_bytes,
        instr_count,
    })
}

fn entries_from_cached_blocks(blocks: Vec<CachedBlock>) -> Vec<(u64, JitEntry)> {
    let mut image = Vec::new();
    let mut layout = Vec::with_capacity(blocks.len());
    for block in blocks {
        let Some(code_offset) = align_up_8(image.len()) else {
            return Vec::new();
        };
        image.resize(code_offset, 0);
        let mut exec_bytes = block.code_bytes.as_ref().to_vec();
        let unresolved_target = if block.linked_entry_offset.is_some() {
            0
        } else {
            jit_exit_addr()
        };
        if patch_link_pools(&mut exec_bytes, &block.link_sites, unresolved_target).is_none() {
            continue;
        }
        image.extend_from_slice(&exec_bytes);
        layout.push((block, code_offset));
    }
    if image.is_empty() {
        return Vec::new();
    }

    let mut mem = match risky_jit::ExecMem::alloc(image.len()) {
        Ok(mem) => mem,
        Err(_) => return Vec::new(),
    };
    mem.write(&image);
    mem.finalize();
    let mem = Arc::new(mem);

    layout
        .into_iter()
        .map(|(block, code_offset)| {
            let entry = unsafe { mem.as_ptr().add(code_offset) } as usize;
            let linked_entry = entry
                .checked_add(block.linked_entry_offset.unwrap_or(0))
                .unwrap_or(entry);
            (
                block.start_pc,
                JitEntry {
                    entry,
                    linked_entry,
                    resident_abi: block.linked_entry_offset.is_some(),
                    mem: Arc::clone(&mem),
                    code_offset,
                    end_pc: block.end_pc,
                    link_sites: block.link_sites,
                    linked_entry_offset: block.linked_entry_offset,
                    code_bytes: block.code_bytes,
                    instr_count: block.instr_count,
                },
            )
        })
        .collect()
}

fn align_up_8(value: usize) -> Option<usize> {
    value.checked_add(7).map(|v| v & !7)
}

fn patch_link_pools(bytes: &mut [u8], links: &[LinkSite], value: u64) -> Option<()> {
    for link in links {
        let end = link.pool_offset.checked_add(8)?;
        let slot = bytes.get_mut(link.pool_offset..end)?;
        slot.copy_from_slice(&value.to_le_bytes());
    }
    Some(())
}

fn jit_exit_addr() -> u64 {
    risky_jit::jit_exit_to_runtime as *const () as usize as u64
}

impl OnDiskCache {
    /// Create an on-disk cache handle for `module_bytes` under `dir`. The
    /// `backend` is part of the key: ContigArena and SparsePages emit
    /// different machine code (inline fast path vs always-helper), so their
    /// caches must never cross-load. Encoding it in the filename makes a
    /// cross-backend hit structurally impossible — the lookup for one backend
    /// never finds the other backend's file.
    pub(crate) fn new(
        dir: &Path,
        module_bytes: &Arc<[u8]>,
        backend: risky_jit::BackendKind,
    ) -> Self {
        let module_hash = module_sha256(module_bytes);
        let name = format!(
            "risky-jit-v{CACHE_FORMAT_VERSION}-{}-{}-{}-abi{JIT_CACHE_ABI_VERSION}-l{:016x}-{}.rjc",
            host_arch(),
            std::env::consts::OS,
            backend_tag(backend),
            risky_jit::layout_fingerprint(),
            hex32(&module_hash),
        );
        Self {
            path: dir.join(name),
            module_hash,
        }
    }

    /// Load all valid cached blocks. Invalid, stale, or unreadable cache
    /// files are treated as misses.
    pub(crate) fn load(&self) -> Vec<CachedBlock> {
        self.load_inner().unwrap_or_default()
    }

    /// Persist the current positive block cache. Write failures are
    /// intentionally best-effort; the in-memory cache remains authoritative.
    pub(crate) fn store(&self, blocks: &[CachedBlock]) {
        let _ = self.store_inner(blocks);
    }

    fn load_inner(&self) -> io::Result<Vec<CachedBlock>> {
        let bytes = fs::read(&self.path)?;
        decode_cache_file(&bytes, &self.module_hash)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid jit cache"))
    }

    fn store_inner(&self, blocks: &[CachedBlock]) -> io::Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let bytes = encode_cache_file(&self.module_hash, blocks);
        let seq = CACHE_STORE_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = self
            .path
            .with_extension(format!("{}.{}.tmp", std::process::id(), seq));
        {
            let mut file = fs::File::create(&tmp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
        }
        fs::rename(&tmp, &self.path).inspect_err(|_| {
            let _ = fs::remove_file(&tmp);
        })
    }
}

fn module_sha256(bytes: &Arc<[u8]>) -> [u8; 32] {
    let len = bytes.len();
    {
        let mut guard = module_hash_registry()
            .lock()
            .expect("module hash registry poisoned");
        if let Some(entries) = guard.get_mut(&len) {
            let mut idx = 0;
            while idx < entries.len() {
                if let Some(existing) = entries[idx].bytes.upgrade() {
                    if existing.as_ptr() == bytes.as_ptr() || existing.as_ref() == bytes.as_ref() {
                        return entries[idx].hash;
                    }
                    idx += 1;
                } else {
                    entries.swap_remove(idx);
                }
            }
        }
    }

    let digest = Sha256::digest(bytes.as_ref());
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    module_hash_registry()
        .lock()
        .expect("module hash registry poisoned")
        .entry(len)
        .or_default()
        .push(ModuleHashEntry {
            bytes: Arc::downgrade(bytes),
            hash: out,
        });
    out
}

fn encode_cache_file(module_hash: &[u8; 32], blocks: &[CachedBlock]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(CACHE_MAGIC);
    put_u32(&mut out, CACHE_FORMAT_VERSION);
    put_u32(&mut out, JIT_CACHE_ABI_VERSION);
    put_u64(&mut out, risky_jit::helper_fingerprint());
    put_u64(&mut out, risky_jit::layout_fingerprint());
    put_str(&mut out, host_arch());
    put_str(&mut out, std::env::consts::OS);
    put_str(&mut out, JIT_CACHE_VERSION);
    out.extend_from_slice(module_hash);
    put_u32(&mut out, blocks.len() as u32);
    for block in blocks {
        put_u64(&mut out, block.start_pc);
        put_u64(&mut out, block.end_pc);
        put_u32(&mut out, block.instr_count);
        put_u64(
            &mut out,
            block
                .linked_entry_offset
                .map_or(u64::MAX, |offset| offset as u64),
        );
        put_u32(&mut out, block.code_bytes.len() as u32);
        put_u32(&mut out, block.link_sites.len() as u32);
        out.extend_from_slice(&block.code_bytes);
        for link in &block.link_sites {
            put_u64(&mut out, link.pool_offset as u64);
            put_u64(&mut out, link.target_pc);
        }
    }
    out
}

fn decode_cache_file(bytes: &[u8], module_hash: &[u8; 32]) -> Option<Vec<CachedBlock>> {
    let mut cur = Cursor::new(bytes);
    if cur.take(CACHE_MAGIC.len())? != CACHE_MAGIC {
        return None;
    }
    if cur.u32()? != CACHE_FORMAT_VERSION {
        return None;
    }
    if cur.u32()? != JIT_CACHE_ABI_VERSION {
        return None;
    }
    // Cached code calls helpers through absolute addresses: reuse it only
    // where every one of them is still correct.
    if cur.u64()? != risky_jit::helper_fingerprint() {
        return None;
    }
    if cur.u64()? != risky_jit::layout_fingerprint() {
        return None;
    }
    if cur.string()? != host_arch() {
        return None;
    }
    if cur.string()? != std::env::consts::OS {
        return None;
    }
    if cur.string()? != JIT_CACHE_VERSION {
        return None;
    }
    if cur.take(32)? != module_hash {
        return None;
    }
    let count = cur.u32()? as usize;
    // The counts come from the file: never reserve more entries than the
    // remaining bytes could hold (each block header is 36 bytes, each link
    // site 16), so a corrupt count cannot force a huge allocation.
    let mut blocks = Vec::with_capacity(count.min(cur.remaining() / 36));
    for _ in 0..count {
        let start_pc = cur.u64()?;
        let end_pc = cur.u64()?;
        let instr_count = cur.u32()?;
        let raw_linked_entry = cur.u64()?;
        let linked_entry_offset = if raw_linked_entry == u64::MAX {
            None
        } else {
            Some(usize::try_from(raw_linked_entry).ok()?)
        };
        let code_len = cur.u32()? as usize;
        if linked_entry_offset.is_some_and(|offset| offset >= code_len) {
            return None;
        }
        let link_count = cur.u32()? as usize;
        let code_bytes: Arc<[u8]> = cur.take(code_len)?.to_vec().into();
        let mut link_sites = Vec::with_capacity(link_count.min(cur.remaining() / 16));
        for _ in 0..link_count {
            let pool_offset = usize::try_from(cur.u64()?).ok()?;
            let target_pc = cur.u64()?;
            if pool_offset.checked_add(8)? > code_bytes.len() {
                return None;
            }
            link_sites.push(LinkSite {
                pool_offset,
                target_pc,
            });
        }
        blocks.push(CachedBlock {
            start_pc,
            end_pc,
            instr_count,
            code_bytes,
            link_sites,
            linked_entry_offset,
        });
    }
    if !cur.is_empty() {
        return None;
    }
    Some(blocks)
}

struct Cursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(len)?;
        let out = self.bytes.get(self.pos..end)?;
        self.pos = end;
        Some(out)
    }

    fn u16(&mut self) -> Option<u16> {
        let mut raw = [0u8; 2];
        raw.copy_from_slice(self.take(2)?);
        Some(u16::from_le_bytes(raw))
    }

    fn u32(&mut self) -> Option<u32> {
        let mut raw = [0u8; 4];
        raw.copy_from_slice(self.take(4)?);
        Some(u32::from_le_bytes(raw))
    }

    fn u64(&mut self) -> Option<u64> {
        let mut raw = [0u8; 8];
        raw.copy_from_slice(self.take(8)?);
        Some(u64::from_le_bytes(raw))
    }

    fn string(&mut self) -> Option<&'a str> {
        let len = self.u16()? as usize;
        std::str::from_utf8(self.take(len)?).ok()
    }

    fn is_empty(&self) -> bool {
        self.pos == self.bytes.len()
    }

    fn remaining(&self) -> usize {
        self.bytes.len() - self.pos
    }
}

fn put_u16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_str(out: &mut Vec<u8>, value: &str) {
    put_u16(out, value.len() as u16);
    out.extend_from_slice(value.as_bytes());
}

fn hex32(bytes: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn host_arch() -> &'static str {
    #[cfg(target_arch = "aarch64")]
    {
        "aarch64"
    }
    #[cfg(target_arch = "x86_64")]
    {
        "x86_64"
    }
}

fn backend_tag(backend: risky_jit::BackendKind) -> &'static str {
    match backend {
        risky_jit::BackendKind::ContigArena => "contig",
        risky_jit::BackendKind::SparsePages => "sparse",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block() -> CachedBlock {
        CachedBlock {
            start_pc: 0x1000,
            end_pc: 0x1008,
            instr_count: 2,
            code_bytes: Arc::from(&[0xc3u8][..]),
            link_sites: Vec::new(),
            linked_entry_offset: None,
        }
    }

    #[test]
    fn cache_files_round_trip() {
        let hash = [7u8; 32];
        let bytes = encode_cache_file(&hash, &[block()]);
        let blocks = decode_cache_file(&bytes, &hash).expect("current header decodes");
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].start_pc, 0x1000);
    }

    /// Caches written with an older ABI (2: before the floating-point
    /// helper took the rounding mode; 3: before the arena fields moved) are
    /// rejected, so their blocks are recompiled.
    #[test]
    fn cache_files_with_an_older_abi_are_rejected() {
        let hash = [7u8; 32];
        for old in [2u32, 3] {
            let mut bytes = encode_cache_file(&hash, &[block()]);
            let abi = CACHE_MAGIC.len() + 4;
            assert_eq!(bytes[abi..abi + 4], JIT_CACHE_ABI_VERSION.to_le_bytes());
            bytes[abi..abi + 4].copy_from_slice(&old.to_le_bytes());
            assert!(decode_cache_file(&bytes, &hash).is_none(), "ABI {old}");
        }
    }

    /// A cache compiled against another data layout is rejected even with
    /// the current ABI number, and is looked for under another name.
    #[test]
    fn cache_files_from_another_layout_are_rejected() {
        let hash = [7u8; 32];
        let mut bytes = encode_cache_file(&hash, &[block()]);
        let fp = CACHE_MAGIC.len() + 16;
        assert_eq!(bytes[fp..fp + 8], risky_jit::layout_fingerprint().to_le_bytes());
        bytes[fp] ^= 1;
        assert!(decode_cache_file(&bytes, &hash).is_none());
        // Older formats (2: no fingerprint; 3: helper fingerprint only) are
        // rejected as well.
        for format in [2u32, 3] {
            let mut old = encode_cache_file(&hash, &[block()]);
            old[CACHE_MAGIC.len()..CACHE_MAGIC.len() + 4].copy_from_slice(&format.to_le_bytes());
            assert!(decode_cache_file(&old, &hash).is_none(), "format {format}");
        }
    }

    #[test]
    fn cache_file_names_carry_the_abi() {
        let dir = std::env::temp_dir();
        let cache = OnDiskCache::new(&dir, &Arc::from(&b"module"[..]), risky_jit::BackendKind::ContigArena);
        let name = cache.path.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.contains(&format!("-abi{JIT_CACHE_ABI_VERSION}-")), "{name}");
        assert!(name.contains(&format!("-l{:016x}-", risky_jit::layout_fingerprint())), "{name}");
    }

    /// The fuzzing hook accepts a file written by another process (another
    /// helper fingerprint), so corpora stay valid from run to run, and hands
    /// back exactly its input.
    #[test]
    fn fuzzing_round_trip_ignores_the_writers_helper_addresses() {
        let hash = [7u8; 32];
        let mut bytes = encode_cache_file(&hash, &[block()]);
        assert_eq!(fuzzing::cache_round_trip(&bytes, &hash).as_deref(), Some(&bytes[..]));
        bytes[CACHE_MAGIC.len() + 8] ^= 1;
        assert!(decode_cache_file(&bytes, &hash).is_none());
        assert_eq!(fuzzing::cache_round_trip(&bytes, &hash).as_deref(), Some(&bytes[..]));
        assert!(fuzzing::cache_round_trip(&bytes[..10], &hash).is_none());
        assert_eq!(fuzzing::module_hash(b"module"), module_sha256(&Arc::from(&b"module"[..])));
    }

    /// A cache written where the helpers had other addresses (another
    /// process, under address-space randomization, or another build) is
    /// rejected, and so is the older format without the fingerprint.
    #[test]
    fn cache_files_with_other_helper_addresses_are_rejected() {
        let hash = [7u8; 32];
        let mut bytes = encode_cache_file(&hash, &[block()]);
        let fp = CACHE_MAGIC.len() + 8;
        assert_eq!(bytes[fp..fp + 8], risky_jit::helper_fingerprint().to_le_bytes());
        bytes[fp] ^= 1;
        assert!(decode_cache_file(&bytes, &hash).is_none());
        let mut old = encode_cache_file(&hash, &[block()]);
        old[CACHE_MAGIC.len()..CACHE_MAGIC.len() + 4].copy_from_slice(&2u32.to_le_bytes());
        assert!(decode_cache_file(&old, &hash).is_none());
    }
}

/// Entry points for the fuzz targets in `fuzz/`. Not part of the public API.
#[doc(hidden)]
pub mod fuzzing {
    use std::sync::Arc;

    /// Where the header stores [`risky_jit::helper_fingerprint`]: after the
    /// magic and the two `u32` versions.
    const HELPER_FINGERPRINT: std::ops::Range<usize> = super::CACHE_MAGIC.len() + 8..super::CACHE_MAGIC.len() + 16;

    /// Decode `bytes` as a JIT cache file for `module_hash`. If it decodes,
    /// re-encode the blocks and return the encoding, which must equal
    /// `bytes`; return `None` if the file is rejected.
    ///
    /// The helper fingerprint differs between processes under address-space
    /// randomization, so a file written by another process (a corpus entry)
    /// would always be rejected before its blocks are read. The header's
    /// helper fingerprint is therefore taken to be this process's, and the
    /// returned encoding carries the input's fingerprint bytes back.
    #[must_use]
    pub fn cache_round_trip(bytes: &[u8], module_hash: &[u8; 32]) -> Option<Vec<u8>> {
        let mut file = bytes.to_vec();
        let original = file.get(HELPER_FINGERPRINT)?.to_vec();
        file[HELPER_FINGERPRINT].copy_from_slice(&risky_jit::helper_fingerprint().to_le_bytes());
        let blocks = super::decode_cache_file(&file, module_hash)?;
        let mut encoded = super::encode_cache_file(module_hash, &blocks);
        encoded[HELPER_FINGERPRINT].copy_from_slice(&original);
        Some(encoded)
    }

    /// The module hash a cache file is checked against, for a module built
    /// from the ELF `module_bytes`.
    #[must_use]
    pub fn module_hash(module_bytes: &[u8]) -> [u8; 32] {
        super::module_sha256(&Arc::from(module_bytes))
    }

    /// A valid cache file for `module_hash` holding one block per entry of
    /// `blocks`, given as `(start_pc, code, link pool offsets)`. Used to seed
    /// the fuzz corpus.
    #[must_use]
    pub fn cache_file(module_hash: &[u8; 32], blocks: &[(u64, Vec<u8>, Vec<usize>)]) -> Vec<u8> {
        let blocks: Vec<_> = blocks
            .iter()
            .map(|(pc, code, links)| super::CachedBlock {
                start_pc: *pc,
                end_pc: pc + 4,
                instr_count: 1,
                code_bytes: code.clone().into(),
                link_sites: links.iter().map(|&pool_offset| super::LinkSite { pool_offset, target_pc: pc + 8 }).collect(),
                linked_entry_offset: (!code.is_empty()).then_some(0),
            })
            .collect();
        super::encode_cache_file(module_hash, &blocks)
    }
}
