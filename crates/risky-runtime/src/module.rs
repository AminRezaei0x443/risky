//! Immutable executable image and shared decoding state.
//!
//! A [`Module`] owns ELF bytes, symbols, and predecoded instructions. Instances
//! share this immutable state and, when enabled, native code caches. Guest memory
//! and registers belong to each runtime.

use risky_core::{Predecoded, PredecodedRegion};
use risky_elf::Elf64;
use std::collections::BTreeMap;
#[cfg(feature = "jit")]
use std::path::{Path, PathBuf};
use std::sync::Arc;
use thiserror::Error;

/// Options for building a [`Module`].
///
/// [`ModuleConfig::new`] and [`ModuleConfig::default`] are equivalent: a
/// `page_size` of 0 is treated as 4 KiB.
#[derive(Clone, Debug, Default)]
pub struct ModuleConfig {
    /// Page size passed to the ELF loader for segment alignment. 0 means
    /// 4 KiB, the RISC-V Linux page size. The runtime's heap layout always
    /// uses 4 KiB pages.
    pub page_size: u64,
    /// Directory for the persistent baseline-JIT code cache. Requires the
    /// `jit` feature and has an effect only on x86-64 and AArch64.
    ///
    /// When set, `ContigArena` blocks are loaded from and written to a file
    /// in this directory keyed by the SHA-256 of the ELF bytes, the host
    /// architecture and OS, the backend, and the cache format version.
    /// Unreadable, stale, or invalid files are treated as misses and write
    /// errors are ignored. `SparsePages` blocks are never persisted.
    ///
    /// Cached code calls the runtime's helpers through absolute addresses,
    /// so a file is used only by a process whose helpers have the same
    /// addresses as the writer's. Under address-space layout randomization
    /// that is normally only the writing process itself; other processes
    /// recompile and rewrite the file.
    ///
    /// The cache holds native code that is executed after loading. Its
    /// checks detect corruption and mismatches, not tampering: only use a
    /// directory that untrusted parties cannot write.
    #[cfg(feature = "jit")]
    pub code_cache_dir: Option<PathBuf>,
    /// Hybrid Cranelift AOT artifact to install for this ELF. Requires the
    /// `cranelift` feature on x86-64.
    ///
    /// The artifact is read, checked against the exact ELF bytes and the
    /// current AOT ABI, and installed when the module is built; any failure
    /// makes [`Module::from_elf`] return [`ModuleError::Aot`]. As with
    /// `code_cache_dir`, the checks do not authenticate the artifact.
    #[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
    pub aot_image_path: Option<PathBuf>,
    /// Install only AOT functions with at least this many static guest
    /// instructions; smaller functions stay on the baseline JIT. Default: 0.
    #[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
    pub aot_min_guest_instructions: u64,
}

impl ModuleConfig {
    /// A configuration with a 4 KiB page size and no code cache or AOT
    /// image.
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

    /// Set [`code_cache_dir`](Self::code_cache_dir).
    #[must_use]
    #[cfg(feature = "jit")]
    pub fn with_ondisk_cache_dir(mut self, dir: impl AsRef<Path>) -> Self {
        self.code_cache_dir = Some(dir.as_ref().to_path_buf());
        self
    }

    /// Set [`aot_image_path`](Self::aot_image_path). The artifact is
    /// installed into W^X executable memory shared by every runtime built
    /// from the module.
    #[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
    #[must_use]
    pub fn with_aot_image(mut self, path: impl AsRef<Path>) -> Self {
        self.aot_image_path = Some(path.as_ref().to_path_buf());
        self
    }

    /// Set [`aot_min_guest_instructions`](Self::aot_min_guest_instructions).
    #[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
    #[must_use]
    pub fn with_aot_min_guest_instructions(mut self, minimum: u64) -> Self {
        self.aot_min_guest_instructions = minimum;
        self
    }
}

/// An immutable, parsed RV64 ELF image.
///
/// A module holds the ELF bytes, entry point, symbol table, and the
/// instructions of every executable `PT_LOAD` segment decoded ahead of time.
/// With `jit`, it also owns the native block caches. Guest memory and
/// registers belong to each [`Runtime`](crate::Runtime); every runtime
/// construction loads the segments into fresh memory (except the snapshot
/// constructors).
///
/// `Module` is `Send + Sync`. Clones are cheap and share all of the above,
/// including the JIT caches.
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
    /// fast path), so it needs its own cache. Shared by every SparsePages
    /// instance of the module. In-memory only; it is never persisted.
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
    /// The ELF header, program headers, or symbol table is malformed, or an
    /// executable segment lies outside the file.
    #[error("elf parse: {0}")]
    Elf(#[from] risky_elf::ElfError),
    /// A `.risky` image has the wrong magic or format version, fails to
    /// deserialize, or describes an executable segment outside its ELF
    /// bytes.
    #[error("invalid .risky image")]
    RiskyFormat,
    /// The configured hybrid AOT artifact could not be read, does not match
    /// this ELF or the current AOT ABI, or could not be installed into W^X
    /// executable memory.
    #[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
    #[error("AOT image: {0}")]
    Aot(#[from] crate::aot::AotError),
}

/// `.risky` magic + format version. Bump the trailing version when the
/// `RiskyImage` layout changes; older blobs then fail to load (a miss).
#[cfg(feature = "image-cache")]
const RISKY_MAGIC: &[u8; 8] = b"RISKYv01";

/// Serialized module metadata: entry, symbols, page size, and executable
/// segment ranges, plus the raw ELF bytes that `Runtime::instantiate` still
/// loads from. `from_risky` skips ELF header and symbol-table parsing but
/// re-runs the predecode pass.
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

/// `(vaddr, offset, filesz)` of every executable `PT_LOAD` segment with file
/// contents, in program-header order; empty if the ELF cannot be parsed.
#[cfg(feature = "image-cache")]
fn elf_exec_segments(bytes: &[u8]) -> Vec<(u64, u64, u64)> {
    const PT_LOAD: u32 = 1;
    const PF_X: u32 = 1;
    let Ok(elf) = Elf64::parse(bytes) else {
        return Vec::new();
    };
    let Ok(phdrs) = elf.program_headers() else {
        return Vec::new();
    };
    phdrs
        .iter()
        .filter(|ph| ph.p_type == PT_LOAD && (ph.p_flags & PF_X) != 0 && ph.p_filesz != 0)
        .map(|ph| (ph.p_vaddr, ph.p_offset, ph.p_filesz))
        .collect()
}

fn executable_bytes(bytes: &[u8], vaddr: u64, offset: u64, size: u64) -> Option<&[u8]> {
    vaddr.checked_add(size)?;
    let start = usize::try_from(offset).ok()?;
    let end = usize::try_from(offset.checked_add(size)?).ok()?;
    bytes.get(start..end)
}

impl Module {
    /// Parse an RV64 ELF, read its symbol table, and decode every
    /// executable `PT_LOAD` segment.
    ///
    /// Segment placement is not checked here; a segment that does not fit
    /// the runtime's memory window fails later, at runtime construction. With
    /// `jit` and a `code_cache_dir`, previously cached native blocks are
    /// loaded eagerly.
    ///
    /// # Errors
    ///
    /// - [`ModuleError::Elf`] for a malformed ELF header, program header
    ///   table, or symbol table, or an executable segment outside the file.
    /// - `ModuleError::Aot` (with `cranelift` on x86-64) if the configured
    ///   AOT artifact cannot be read, validated, or installed.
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
            let segment = executable_bytes(&bytes, ph.p_vaddr, ph.p_offset, ph.p_filesz)
                .ok_or(risky_elf::ElfError::BadPhdr)?;
            predecoded.push_region(PredecodedRegion::from_bytes(ph.p_vaddr, segment));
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

    /// Serialize the module as a `.risky` image: a version tag, the entry
    /// point, symbol table, page size, executable segment ranges, and the
    /// ELF bytes. Decoded instructions and native code are not included.
    ///
    /// [`Module::from_risky`] rebuilds the module without parsing the ELF
    /// headers or symbol table; it still decodes the executable segments.
    #[must_use]
    #[cfg(feature = "image-cache")]
    pub fn to_risky(&self) -> Vec<u8> {
        // Record the executable segment ranges for fast re-predecode on load.
        let exec_segments = elf_exec_segments(&self.bytes);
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

    /// Rebuild a module from a `.risky` image written by
    /// [`Module::to_risky`]. `cfg` is applied as in [`Module::from_elf`]; its
    /// `page_size` replaces the stored one.
    ///
    /// The executable segment ranges must be exactly the embedded ELF's
    /// executable `PT_LOAD` segments, so the decoded code is the code the
    /// loader maps; only the program headers are parsed for this. The entry
    /// point and symbol table are taken from the image as-is: they decide
    /// where the guest starts and what [`Module::symbol`] returns, so load
    /// images only from a trusted [`Module::to_risky`].
    ///
    /// # Errors
    ///
    /// - [`ModuleError::RiskyFormat`] for a wrong magic or version, a payload
    ///   that fails to deserialize, segment ranges that differ from the
    ///   ELF's, or a segment range outside the ELF bytes.
    /// - `ModuleError::Aot` as for [`Module::from_elf`].
    #[cfg(feature = "image-cache")]
    pub fn from_risky(data: &[u8], cfg: &ModuleConfig) -> Result<Self, ModuleError> {
        let body = data
            .strip_prefix(RISKY_MAGIC)
            .ok_or(ModuleError::RiskyFormat)?;
        let img: RiskyImage = postcard::from_bytes(body).map_err(|_| ModuleError::RiskyFormat)?;
        if img.exec_segments != elf_exec_segments(&img.bytes) {
            return Err(ModuleError::RiskyFormat);
        }
        // Re-predecode the executable segments (fast native decode; cheaper
        // than deserializing the ~16x-larger slot table), skipping the ELF
        // parse entirely.
        let mut predecoded = Predecoded::new();
        for &(vaddr, off, filesz) in &img.exec_segments {
            let segment = executable_bytes(&img.bytes, vaddr, off, filesz)
                .ok_or(ModuleError::RiskyFormat)?;
            predecoded.push_region(PredecodedRegion::from_bytes(vaddr, segment));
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

    /// The ELF header's entry point (`e_entry`). Runtime construction sets
    /// the PC to it, or to the loader's entry if it is 0.
    #[must_use]
    pub fn entry(&self) -> u64 {
        self.entry
    }

    /// Address of the named entry in the ELF `SHT_SYMTAB` symbol tables, of
    /// any symbol type or binding. `None` if absent, including for stripped
    /// binaries. When several entries share a name, the last one read wins.
    #[must_use]
    pub fn symbol(&self, name: &str) -> Option<u64> {
        self.symbols.get(name).copied()
    }

    /// One [`BlockStat`](crate::BlockStat) per successfully compiled block
    /// in the `ContigArena` JIT cache, including blocks loaded from the
    /// on-disk cache. The `SparsePages` cache is not included. Requires `jit`
    /// on x86-64 or AArch64.
    #[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
    pub fn jit_stats(&self) -> Vec<crate::BlockStat> {
        self.jit_cache.stats()
    }

    /// Number of guest block-entry PCs backed by the installed hybrid AOT
    /// image, or 0 when none is configured. Requires `cranelift` on x86-64.
    #[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
    #[must_use]
    pub fn aot_mapped_pcs(&self) -> usize {
        self.aot_image
            .as_ref()
            .map_or(0, |image| image.mapped_pcs())
    }
}
