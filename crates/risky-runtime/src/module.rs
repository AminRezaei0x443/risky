//! Immutable, parsed program. M0 stores the ELF bytes and metadata; future
//! milestones add predecoded ops, basic-block tables, and code caches.

use risky_core::{Predecoded, PredecodedRegion};
use risky_elf::Elf64;
use std::collections::BTreeMap;
#[cfg(feature = "jit")]
use std::path::{Path, PathBuf};
use std::sync::Arc;
use thiserror::Error;

/// Options for parsing an ELF into a [`Module`].
#[derive(Clone, Debug, Default)]
pub struct ModuleConfig {
    /// 4 KiB on RISC-V psABI.
    pub page_size: u64,
    /// Optional persistent native-code cache directory. When set on a
    /// native-JIT host, compiled ContigArena blocks are saved under a
    /// versioned module hash key and reloaded by later `Module::from_elf`
    /// calls in the same or a future process.
    #[cfg(feature = "jit")]
    pub code_cache_dir: Option<PathBuf>,
    /// Optional hybrid Cranelift AOT artifact for this exact ELF image.
    ///
    /// Available only on x86_64 builds with the `cranelift` feature. An
    /// explicitly configured artifact is validated and installed eagerly;
    /// a mismatch or corruption fails module construction.
    #[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
    pub aot_image_path: Option<PathBuf>,
    /// Minimum static guest instructions required to install an AOT
    /// function. Tiny functions remain on the baseline JIT.
    #[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
    pub aot_min_guest_instructions: u64,
}

impl ModuleConfig {
    /// Defaults: 4 KiB page size.
    #[must_use]
    pub fn new() -> Self {
        Self {
            page_size: 0x1000,
            #[cfg(feature = "jit")]
            code_cache_dir: None,
            #[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
            aot_image_path: None,
            #[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
            aot_min_guest_instructions: 0,
        }
    }

    /// Enable the persistent native-code cache under `dir`.
    #[must_use]
    #[cfg(feature = "jit")]
    pub fn with_ondisk_cache_dir(mut self, dir: impl AsRef<Path>) -> Self {
        self.code_cache_dir = Some(dir.as_ref().to_path_buf());
        self
    }

    /// Load a module-keyed hybrid Cranelift AOT image from `path`.
    ///
    /// The image is checked against the exact ELF bytes and current native
    /// AOT ABI, then copied into W^X mappings shared by all module instances.
    #[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
    #[must_use]
    pub fn with_aot_image(mut self, path: impl AsRef<Path>) -> Self {
        self.aot_image_path = Some(path.as_ref().to_path_buf());
        self
    }

    /// Leave smaller AOT functions on the baseline JIT.
    #[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
    #[must_use]
    pub fn with_aot_min_guest_instructions(mut self, minimum: u64) -> Self {
        self.aot_min_guest_instructions = minimum;
        self
    }
}

/// Immutable, parsed program. **Acts as the in-memory code cache per
/// DESIGN-v1**: ELF bytes and predecoded `Instr` slots are stored in
/// `Arc`s, so `Module::clone` and `Runtime::instantiate(&module)` are
/// cheap and never re-parse / re-predecode. One parse, N runtimes.
///
/// For per-instance memory sharing (text/rodata pages across multiple
/// SparsePages-backed Runtimes), see the `instantiate_sparse_from`
/// path — currently each instance gets its own page copies; a COW-page
/// optimization is tracked as M4+ follow-up.
#[derive(Clone)]
pub struct Module {
    pub(crate) bytes: Arc<[u8]>,
    pub(crate) entry: u64,
    pub(crate) symbols: BTreeMap<String, u64>,
    pub(crate) page_size: u64,
    /// Predecoded executable regions — slot per 2-byte half-word.
    /// Shared via Arc across Runtime instances of the same Module.
    pub(crate) predecoded: Arc<Predecoded>,
    /// Per-Module shared JIT block cache. Multiple Runtime instances of
    /// the same Module hit the same cache; snapshot/reset cycles also
    /// preserve it. `Arc` because it's read concurrently by Runtimes
    /// running on different threads.
    #[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
    pub(crate) jit_cache: Arc<crate::jit::JitBlockCache>,
    /// Per-Module shared JIT cache for the SparsePages backend. SparsePages
    /// emits different machine code than ContigArena (always-helper, no inline
    /// fast path), so it needs its own cache. Holding it on the Module (it was
    /// previously a private per-Runtime cache that recompiled for every
    /// instance) lets multiple SparsePages instances share compiled blocks.
    /// In-memory only for now — on-disk persistence waits on cross-process
    /// helper relocation (M11.9 notes).
    #[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
    #[cfg(feature = "sparse")]
    pub(crate) jit_cache_sparse: Arc<crate::jit::JitBlockCache>,
    /// Module-shared hybrid AOT code. Missing PCs fall through to the
    /// ordinary baseline JIT.
    #[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
    pub(crate) aot_image: Option<Arc<crate::aot::InstalledAotImage>>,
}

impl std::fmt::Debug for Module {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Module")
            .field("entry", &format_args!("{:#x}", self.entry))
            .field("page_size", &self.page_size)
            .field("symbols", &self.symbols.len())
            .finish_non_exhaustive()
    }
}

/// Why building a [`Module`] failed.
#[derive(Debug, Error)]
pub enum ModuleError {
    /// The ELF image failed to parse (bad header, unsupported layout).
    #[error("elf parse: {0}")]
    Elf(#[from] risky_elf::ElfError),
    /// The `.risky` blob did not start with the expected magic, used an
    /// unknown format version, or failed to deserialize (M14).
    #[error("invalid .risky image")]
    RiskyFormat,
    /// The requested hybrid AOT image could not be read, validated, or
    /// installed into W^X executable memory.
    #[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
    #[error("AOT image: {0}")]
    Aot(#[from] crate::aot::AotError),
}

/// M14 `.risky` magic + format version. Bump the trailing version when the
/// `RiskyImage` layout changes; older blobs then fail to load (a miss).
#[cfg(feature = "image-cache")]
const RISKY_MAGIC: &[u8; 8] = b"RISKYv01";

/// Pre-laid-out program image (M14). Holds everything `Module::from_elf`
/// computes — entry, symbols, page size, and the *predecoded* slot tables —
/// so `from_risky` skips both ELF parsing and the predecode pass. The raw ELF
/// `bytes` are kept too because `Runtime::instantiate` still streams the
/// PT_LOAD segments into guest memory from them.
#[cfg(feature = "image-cache")]
#[derive(serde::Serialize, serde::Deserialize)]
struct RiskyImage {
    entry: u64,
    page_size: u64,
    symbols: BTreeMap<String, u64>,
    /// Executable PT_LOAD segments as `(vaddr, file_offset, file_size)`. Enough
    /// to re-predecode on load *without* re-parsing the ELF. We do NOT store
    /// the predecoded slot table: it is ~16x the code size (measured: 10-11x
    /// the whole ELF for code-heavy binaries), so serializing it always loses
    /// to re-running the fast native predecode. The win here is skipping the
    /// ELF parse (program headers + symbol table), not the predecode.
    exec_segments: Vec<(u64, u64, u64)>,
    bytes: Vec<u8>,
}

impl Module {
    /// Parse an ELF into a Module — the immutable code cache that
    /// every [`Runtime`](crate::Runtime) instantiates from.
    pub fn from_elf(bytes: impl Into<Arc<[u8]>>, cfg: &ModuleConfig) -> Result<Self, ModuleError> {
        let bytes: Arc<[u8]> = bytes.into();
        let elf = Elf64::parse(&bytes)?;
        let entry = elf.e_entry;
        let symbols = elf.symbols()?;
        let page_size = if cfg.page_size == 0 {
            0x1000
        } else {
            cfg.page_size
        };

        // Eager-predecode every executable PT_LOAD into a slot table.
        // Lookup is O(1) within a region given a PC.
        let mut predecoded = Predecoded::new();
        for ph in elf.program_headers()? {
            const PT_LOAD: u32 = 1;
            const PF_X: u32 = 1;
            if ph.p_type != PT_LOAD || (ph.p_flags & PF_X) == 0 || ph.p_filesz == 0 {
                continue;
            }
            let off = ph.p_offset as usize;
            let end = off + ph.p_filesz as usize;
            if end > bytes.len() {
                continue;
            }
            // Round filesz down to even so the predecoder sees whole half-words.
            let even_end = end & !1;
            predecoded.push_region(PredecodedRegion::from_bytes(
                ph.p_vaddr,
                &bytes[off..even_end],
            ));
        }

        #[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
        let jit_cache = if let Some(dir) = &cfg.code_cache_dir {
            let disk =
                crate::jit::OnDiskCache::new(dir, &bytes, risky_jit::BackendKind::ContigArena);
            crate::jit::JitBlockCache::from_ondisk(disk)
        } else {
            Arc::new(crate::jit::JitBlockCache::new())
        };
        // SparsePages gets a Module-shared in-memory cache so its instances
        // reuse compiled blocks instead of recompiling per instance.
        #[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
        #[cfg(feature = "sparse")]
        let jit_cache_sparse = Arc::new(crate::jit::JitBlockCache::new());
        #[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
        let aot_image = cfg
            .aot_image_path
            .as_ref()
            .map(|path| {
                crate::aot::AotArtifact::read(path, &bytes)?
                    .install_with_min_guest_instructions(cfg.aot_min_guest_instructions)
            })
            .transpose()?
            .map(Arc::new);

        Ok(Self {
            bytes,
            entry,
            symbols,
            page_size,
            predecoded: Arc::new(predecoded),
            #[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
            jit_cache,
            #[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
            #[cfg(feature = "sparse")]
            jit_cache_sparse,
            #[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
            aot_image,
        })
    }

    /// M14: serialize this Module into a pre-laid-out `.risky` blob — entry,
    /// symbols, page size, the *predecoded* slot tables, and the ELF bytes —
    /// so a later [`Module::from_risky`] skips ELF parsing and the predecode
    /// pass. Version-tagged; this is what a `risky-compile` step would emit.
    #[must_use]
    #[cfg(feature = "image-cache")]
    pub fn to_risky(&self) -> Vec<u8> {
        // Re-parse the ELF (this is the offline compile step) to record the
        // executable segment ranges for fast re-predecode on load.
        let mut exec_segments = Vec::new();
        if let Ok(elf) = Elf64::parse(&self.bytes) {
            if let Ok(phdrs) = elf.program_headers() {
                const PT_LOAD: u32 = 1;
                const PF_X: u32 = 1;
                for ph in phdrs {
                    if ph.p_type == PT_LOAD && (ph.p_flags & PF_X) != 0 && ph.p_filesz != 0 {
                        exec_segments.push((ph.p_vaddr, ph.p_offset, ph.p_filesz));
                    }
                }
            }
        }
        let img = RiskyImage {
            entry: self.entry,
            page_size: self.page_size,
            symbols: self.symbols.clone(),
            exec_segments,
            bytes: self.bytes.to_vec(),
        };
        let mut out = RISKY_MAGIC.to_vec();
        out.extend_from_slice(&postcard::to_allocvec(&img).expect("serialize .risky"));
        out
    }

    /// M14: reconstruct a Module from a `.risky` blob, skipping the ELF parse
    /// and the predecode pass. Honors `cfg` for the page-size override and the
    /// OnDisk JIT cache directory, exactly like [`Module::from_elf`]. Returns
    /// [`ModuleError::RiskyFormat`] on a bad magic / version / payload.
    #[cfg(feature = "image-cache")]
    pub fn from_risky(data: &[u8], cfg: &ModuleConfig) -> Result<Self, ModuleError> {
        let body = data
            .strip_prefix(RISKY_MAGIC)
            .ok_or(ModuleError::RiskyFormat)?;
        let img: RiskyImage = postcard::from_bytes(body).map_err(|_| ModuleError::RiskyFormat)?;
        // Re-predecode the executable segments (fast native decode; cheaper
        // than deserializing the ~16x-larger slot table), skipping the ELF
        // parse entirely.
        let mut predecoded = Predecoded::new();
        for &(vaddr, off, filesz) in &img.exec_segments {
            let off = off as usize;
            let end = off.saturating_add(filesz as usize);
            if end > img.bytes.len() {
                continue;
            }
            let even_end = end & !1;
            predecoded.push_region(PredecodedRegion::from_bytes(
                vaddr,
                &img.bytes[off..even_end],
            ));
        }
        let bytes: Arc<[u8]> = img.bytes.into();
        let page_size = if cfg.page_size == 0 {
            0x1000
        } else {
            cfg.page_size
        };

        #[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
        let jit_cache = if let Some(dir) = &cfg.code_cache_dir {
            let disk =
                crate::jit::OnDiskCache::new(dir, &bytes, risky_jit::BackendKind::ContigArena);
            crate::jit::JitBlockCache::from_ondisk(disk)
        } else {
            Arc::new(crate::jit::JitBlockCache::new())
        };
        #[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
        #[cfg(feature = "sparse")]
        let jit_cache_sparse = Arc::new(crate::jit::JitBlockCache::new());
        #[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
        let aot_image = cfg
            .aot_image_path
            .as_ref()
            .map(|path| {
                crate::aot::AotArtifact::read(path, &bytes)?
                    .install_with_min_guest_instructions(cfg.aot_min_guest_instructions)
            })
            .transpose()?
            .map(Arc::new);

        Ok(Self {
            bytes,
            entry: img.entry,
            symbols: img.symbols,
            page_size,
            predecoded: Arc::new(predecoded),
            #[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
            jit_cache,
            #[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
            #[cfg(feature = "sparse")]
            jit_cache_sparse,
            #[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
            aot_image,
        })
    }

    /// Address of the ELF entry point (the guest `_start`).
    #[must_use]
    pub fn entry(&self) -> u64 {
        self.entry
    }

    /// Resolve an exported symbol by name to its guest address.
    /// Returns `None` if the symbol isn't in the table.
    #[must_use]
    pub fn symbol(&self, name: &str) -> Option<u64> {
        self.symbols.get(name).copied()
    }

    /// Snapshot of the per-Module JIT cache for diagnostic use —
    /// returns one [`crate::BlockStat`] per compiled block. Empty
    /// on hosts without a native JIT backend.
    #[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
    pub fn jit_stats(&self) -> Vec<crate::BlockStat> {
        self.jit_cache.stats()
    }

    /// Number of guest block-entry PCs backed by the installed hybrid AOT
    /// image, or zero when no image was configured.
    #[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
    #[must_use]
    pub fn aot_mapped_pcs(&self) -> usize {
        self.aot_image
            .as_ref()
            .map_or(0, |image| image.mapped_pcs())
    }
}
