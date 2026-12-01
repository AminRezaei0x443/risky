//! Experimental hybrid ahead-of-time (AOT) compilation with Cranelift.
//! Requires the `cranelift` feature on x86-64.
//!
//! [`compile_module`] compiles the functions named by an ELF's `STT_FUNC`
//! symbols into an [`AotArtifact`], which can be written to disk and loaded
//! back with [`ModuleConfig::with_aot_image`](crate::ModuleConfig::with_aot_image).
//! Functions it cannot compile, and stripped binaries, are left to the
//! baseline JIT. [`audit_module`] reports static coverage without compiling.
//!
//! An artifact contains native code that runs in the host process. The
//! checksum, ABI string, and module hash checked by [`AotArtifact::from_bytes`]
//! detect corruption and mismatched inputs; they do not authenticate the
//! artifact. Only load artifacts written by trusted code. See `SECURITY.md`
//! for known limitations of the Cranelift paths.

use crate::Module;
use risky_core::{Cpu64, Instr};
use risky_elf::{Elf64, ElfSymbol};
use risky_jit::ExecMem;
use risky_jit::ir::Cond;
use risky_jit::trace::{AotBlock, AotFunction, AotTerm, compile_aot_function};
use risky_memory::ContigArena;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;
use thiserror::Error;

const AOT_MAGIC: &[u8; 8] = b"RSKAOT01";
/// The ABI an artifact must record to load: a version (3: the
/// `ContigArena` fields generated code reads moved) and the layout
/// fingerprint of the data compiled code accesses, so an image compiled
/// against another layout is rejected.
fn aot_abi() -> String {
    format!("risky-aot-x86_64-v3-cranelift-0.116-layout-{:016x}", risky_jit::layout_fingerprint())
}
const MAX_AOT_ARTIFACT_BYTES: usize = 512 * 1024 * 1024;
const MAX_AOT_PC_SPAN_BYTES: u64 = 64 * 1024 * 1024;
const MISSING_FUNCTION: u32 = u32::MAX;

/// One unsupported instruction class found during an AOT coverage audit.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnsupportedClass {
    /// Stable instruction variant name, without operands.
    pub instruction: String,
    /// Static occurrences across unique function ranges.
    pub occurrences: u64,
    /// Number of unique functions containing at least one occurrence.
    pub functions: u64,
}

/// Static coverage report from [`audit_module`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AotAudit {
    /// Bytes in executable `PT_LOAD` segments.
    pub executable_bytes: u64,
    /// Defined, non-empty `STT_FUNC` symbol rows, including aliases.
    pub function_symbols: u64,
    /// Unique `(address, size)` function ranges.
    pub unique_functions: u64,
    /// Union of executable bytes covered by unique function ranges.
    pub function_bytes: u64,
    /// Functions whose complete declared range decoded into valid slots.
    pub decoded_functions: u64,
    /// Functions containing only operations accepted by the current hybrid
    /// AOT body lowering or explicit side-exit terminators.
    pub supported_functions: u64,
    /// Guest instructions represented by the scanned function ranges.
    pub instructions: u64,
    /// Guest instructions accepted by the hybrid AOT lowering.
    pub supported_instructions: u64,
    /// Static conditional branch instructions.
    pub conditional_branches: u64,
    /// Static direct jumps/calls.
    pub direct_jumps: u64,
    /// Static indirect jumps/calls/returns.
    pub indirect_jumps: u64,
    /// Explicit environment/breakpoint exits.
    pub environment_exits: u64,
    /// Unsupported instruction histogram, most frequent first.
    pub unsupported: Vec<UnsupportedClass>,
}

/// Limits for [`compile_module`]. The default allows functions of up to
/// 256 KiB and 16,384 blocks and skips functions under 2 instructions.
#[derive(Clone, Debug)]
pub struct AotCompileConfig {
    /// Reject functions larger than this many declared guest bytes.
    pub max_function_bytes: u64,
    /// Reject functions with more than this many basic blocks.
    pub max_function_blocks: usize,
    /// Skip functions smaller than this many guest instructions.
    pub min_function_instructions: u64,
}

impl Default for AotCompileConfig {
    fn default() -> Self {
        Self {
            max_function_bytes: 256 * 1024,
            max_function_blocks: 16_384,
            min_function_instructions: 2,
        }
    }
}

/// One relocation-free native function stored in a hybrid AOT artifact.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AotFunctionBlob {
    /// Diagnostic ELF symbol name.
    pub name: String,
    /// Declared guest function start.
    pub start_pc: u64,
    /// Declared exclusive end.
    pub end_pc: u64,
    /// Every guest block PC accepted by the generated multi-entry dispatcher.
    pub entry_pcs: Vec<u64>,
    /// Static guest instructions represented by the function.
    pub guest_instructions: u64,
    /// Relocation-free native machine code.
    pub code: Vec<u8>,
}

/// Native code for one exact ELF image, tagged with the AOT ABI version and
/// the SHA-256 of the ELF bytes.
#[derive(Clone, Debug, Serialize)]
pub struct AotArtifact {
    abi: String,
    module_hash: [u8; 32],
    /// Successfully compiled function units.
    pub functions: Vec<AotFunctionBlob>,
}

#[derive(Deserialize)]
struct SerializedAotArtifact {
    abi: String,
    module_hash: [u8; 32],
    functions: Vec<AotFunctionBlob>,
}

impl<'de> Deserialize<'de> for AotArtifact {
    fn deserialize<Deserializer>(deserializer: Deserializer) -> Result<Self, Deserializer::Error>
    where
        Deserializer: serde::Deserializer<'de>,
    {
        // Keep untrusted bytes in a data-only type. The resulting artifact is
        // still inert: `from_bytes` validates its checksum, ABI, exact module
        // hash, ranges, entries, and code sizes before `install` can create an
        // executable mapping.
        let serialized = SerializedAotArtifact::deserialize(deserializer)?;
        Ok(Self {
            abi: serialized.abi,
            module_hash: serialized.module_hash,
            functions: serialized.functions,
        })
    }
}

/// Statistics from [`compile_module`].
#[derive(Clone, Debug, Default)]
pub struct AotCompileReport {
    /// Unique symbol ranges considered.
    pub considered_functions: u64,
    /// Functions rejected before Cranelift due to unsupported operations.
    pub unsupported_functions: u64,
    /// Functions rejected by configured size/profitability limits.
    pub policy_rejections: u64,
    /// Functions rejected by CFG construction or Cranelift.
    pub compile_failures: u64,
    /// Native functions written to the artifact.
    pub compiled_functions: u64,
    /// Guest block-entry PCs mapped by the artifact.
    pub entry_pcs: u64,
    /// Guest instructions covered statically.
    pub guest_instructions: u64,
    /// Total native bytes.
    pub native_bytes: u64,
    /// Wall time spent in discovery and Cranelift.
    pub compile_ms: f64,
}

/// Errors from compiling, serializing, loading, or installing an AOT
/// artifact.
#[derive(Debug, Error)]
pub enum AotError {
    /// ELF parsing failed.
    #[error("ELF: {0}")]
    Elf(#[from] risky_elf::ElfError),
    /// Artifact serialization failed.
    #[error("artifact serialization")]
    Serialize,
    /// The artifact's framing, checksum, ABI string, module hash, or
    /// function table is invalid, or its entry PCs span more than 64 MiB.
    #[error("invalid or incompatible AOT artifact")]
    InvalidArtifact,
    /// Filesystem operation failed.
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),
    /// A native executable mapping could not be allocated.
    #[error("native executable memory: {0}")]
    Exec(#[from] risky_jit::ExecError),
}

type AotFn = unsafe extern "C" fn(*mut Cpu64, *mut ContigArena, u64) -> u64;

struct InstalledFunction {
    entry: AotFn,
}

/// An artifact copied into W^X executable memory, indexed by guest PC.
///
/// Created by [`AotArtifact::install`] or by a module configured with an AOT
/// image, and shared by every `ContigArena` runtime of that module. Native
/// code returns to the runtime's dispatcher when it reaches a PC outside the
/// image, a syscall, the end of its instruction fuel, or a memory access the
/// inline fast path cannot handle.
pub struct InstalledAotImage {
    base_pc: u64,
    by_halfword: Box<[u32]>,
    functions: Vec<InstalledFunction>,
    #[allow(dead_code)]
    executable: Option<Arc<ExecMem>>,
    mapped_pcs: usize,
    telemetry: bool,
    entries: AtomicU64,
    retired: AtomicU64,
}

impl std::fmt::Debug for InstalledAotImage {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("InstalledAotImage")
            .field("base_pc", &self.base_pc)
            .field("table_slots", &self.by_halfword.len())
            .field("installed_functions", &self.functions.len())
            .field("has_executable_mapping", &self.executable.is_some())
            .field("mapped_pcs", &self.mapped_pcs)
            .field("telemetry", &self.telemetry)
            .field("entries", &self.entries.load(Ordering::Relaxed))
            .field("retired", &self.retired.load(Ordering::Relaxed))
            .finish()
    }
}

impl InstalledAotImage {
    /// Number of guest block-entry PCs backed by native AOT code.
    #[must_use]
    pub fn mapped_pcs(&self) -> usize {
        self.mapped_pcs
    }

    /// Number of entries into AOT code, over all runtimes using the image.
    #[must_use]
    pub fn entries(&self) -> u64 {
        self.entries.load(Ordering::Relaxed)
    }

    /// Guest instructions retired inside AOT code, over all runtimes using
    /// the image. Counted only if the `RISKY_AOT_STATS` environment variable
    /// was set when the image was installed; otherwise 0.
    #[must_use]
    pub fn retired(&self) -> u64 {
        self.retired.load(Ordering::Relaxed)
    }

    /// Dispatch `pc` if it is covered by the image.
    ///
    /// # Safety
    ///
    /// `cpu` and `memory` must remain exclusively borrowed for the complete
    /// native call. The installed code is validated against the exact module
    /// bytes and the current AOT ABI before this method can be reached.
    pub(crate) unsafe fn dispatch(
        &self,
        pc: u64,
        cpu: *mut Cpu64,
        memory: *mut ContigArena,
        fuel: u64,
    ) -> Option<u64> {
        let offset = pc.checked_sub(self.base_pc)?;
        if offset & 1 != 0 {
            return None;
        }
        let slot = *self.by_halfword.get(usize::try_from(offset >> 1).ok()?)?;
        if slot == MISSING_FUNCTION {
            return None;
        }
        let function = self.functions.get(slot as usize)?;
        let before = self.telemetry.then(|| unsafe { (*cpu).instret });
        if self.telemetry {
            self.entries.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: guaranteed by this method's contract. `self.executable`
        // keeps the shared W^X mapping alive for the duration of the call.
        let result = unsafe { (function.entry)(cpu, memory, fuel) };
        if let Some(before) = before {
            // SAFETY: the native call returned, so the exclusive CPU pointer
            // is valid again. Wrapping matches architectural instret.
            let retired = unsafe { (*cpu).instret.wrapping_sub(before) };
            self.retired.fetch_add(retired, Ordering::Relaxed);
        }
        Some(result)
    }
}

struct DiscoveredFunction {
    name: String,
    function: AotFunction,
    guest_instructions: u64,
}

impl AotAudit {
    /// Fraction of executable segment bytes covered by function symbols.
    #[must_use]
    pub fn function_byte_coverage(&self) -> f64 {
        ratio(self.function_bytes, self.executable_bytes)
    }

    /// Fraction of scanned guest instructions accepted by current lowering.
    #[must_use]
    pub fn instruction_coverage(&self) -> f64 {
        ratio(self.supported_instructions, self.instructions)
    }

    /// Fraction of unique functions accepted in full.
    #[must_use]
    pub fn function_coverage(&self) -> f64 {
        ratio(self.supported_functions, self.unique_functions)
    }
}

fn ratio(part: u64, whole: u64) -> f64 {
    if whole == 0 {
        0.0
    } else {
        part as f64 / whole as f64
    }
}

/// Report how much of `module` the current AOT lowering could cover,
/// without compiling.
///
/// This is static coverage, not a performance claim: an accepted function
/// may still be unprofitable, and indirect jumps may leave AOT code through
/// the baseline dispatcher.
///
/// # Errors
///
/// [`risky_elf::ElfError`] if the program headers or symbol table cannot be
/// parsed.
pub fn audit_module(module: &Module) -> Result<AotAudit, risky_elf::ElfError> {
    let elf = Elf64::parse(&module.bytes)?;
    let functions = elf.function_symbols()?;
    let executable_bytes = elf
        .program_headers()?
        .into_iter()
        .filter(|header| header.p_type == 1 && header.p_flags & 1 != 0)
        .map(|header| header.p_filesz)
        .sum();
    Ok(audit_functions(module, executable_bytes, &functions))
}

/// Compile every eligible `STT_FUNC` function of `module` into an
/// [`AotArtifact`].
///
/// Functions that are unsupported, outside `config`'s limits, fail to
/// compile, or share an entry PC with an already compiled function are
/// skipped and counted in the report; at run time their PCs use the
/// baseline JIT.
///
/// # Errors
///
/// [`AotError::Elf`] if the ELF headers or symbol table cannot be parsed.
pub fn compile_module(
    module: &Module,
    config: &AotCompileConfig,
) -> Result<(AotArtifact, AotCompileReport), AotError> {
    let started = Instant::now();
    let elf = Elf64::parse(&module.bytes)?;
    let symbols = elf.function_symbols()?;
    let code_pointers = static_code_pointers(&elf, &symbols)?;
    let unique: BTreeMap<_, _> = symbols
        .iter()
        .map(|symbol| ((symbol.value, symbol.size), symbol.name.clone()))
        .collect();
    let mut report = AotCompileReport {
        considered_functions: unique.len() as u64,
        ..AotCompileReport::default()
    };
    let mut functions = Vec::new();
    let mut claimed_entries = BTreeSet::new();

    for ((start, size), name) in unique {
        if size > config.max_function_bytes {
            report.policy_rejections += 1;
            continue;
        }
        let extra_leaders = code_pointers.get(&start).map_or(&[][..], Vec::as_slice);
        let Some(discovered) = discover_function(module, name, start, size, extra_leaders) else {
            report.unsupported_functions += 1;
            continue;
        };
        if discovered.function.blocks.len() > config.max_function_blocks
            || discovered.guest_instructions < config.min_function_instructions
        {
            report.policy_rejections += 1;
            continue;
        }
        let Some(compiled) = compile_aot_function(&discovered.function) else {
            report.compile_failures += 1;
            continue;
        };
        let entry_pcs: Vec<_> = discovered
            .function
            .blocks
            .iter()
            .map(|block| block.start_pc)
            .collect();
        if entry_pcs.iter().any(|pc| claimed_entries.contains(pc)) {
            report.policy_rejections += 1;
            continue;
        }
        claimed_entries.extend(entry_pcs.iter().copied());
        report.compiled_functions += 1;
        report.entry_pcs += entry_pcs.len() as u64;
        report.guest_instructions += discovered.guest_instructions;
        report.native_bytes += compiled.bytes.len() as u64;
        functions.push(AotFunctionBlob {
            name: discovered.name,
            start_pc: discovered.function.start_pc,
            end_pc: discovered.function.end_pc,
            entry_pcs,
            guest_instructions: discovered.guest_instructions,
            code: compiled.bytes,
        });
    }
    report.compile_ms = started.elapsed().as_secs_f64() * 1_000.0;
    Ok((
        AotArtifact {
            abi: aot_abi(),
            module_hash: module_hash(&module.bytes),
            functions,
        },
        report,
    ))
}

impl AotArtifact {
    /// Serialize as a magic number, payload length, SHA-256 checksum of the
    /// payload, and the payload.
    ///
    /// # Errors
    ///
    /// [`AotError::Serialize`] if encoding fails or the payload exceeds
    /// 512 MiB.
    pub fn to_bytes(&self) -> Result<Vec<u8>, AotError> {
        let payload = postcard::to_allocvec(self).map_err(|_| AotError::Serialize)?;
        if payload.len() > MAX_AOT_ARTIFACT_BYTES {
            return Err(AotError::Serialize);
        }
        let mut output = Vec::with_capacity(8 + 8 + 32 + payload.len());
        output.extend_from_slice(AOT_MAGIC);
        output.extend_from_slice(&(payload.len() as u64).to_le_bytes());
        output.extend_from_slice(&Sha256::digest(&payload));
        output.extend_from_slice(&payload);
        Ok(output)
    }

    /// Decode `bytes` and check them against `module_bytes`: framing and
    /// checksum, the AOT ABI string, the SHA-256 of `module_bytes`, and the
    /// function table's ranges, entry PCs, and code sizes. The checksum is
    /// not a signature; see the module docs.
    ///
    /// # Errors
    ///
    /// [`AotError::InvalidArtifact`] if any check fails.
    pub fn from_bytes(bytes: &[u8], module_bytes: &[u8]) -> Result<Self, AotError> {
        if bytes.len() < 48 || &bytes[..8] != AOT_MAGIC {
            return Err(AotError::InvalidArtifact);
        }
        let payload_len = u64::from_le_bytes(
            bytes[8..16]
                .try_into()
                .map_err(|_| AotError::InvalidArtifact)?,
        ) as usize;
        if payload_len > MAX_AOT_ARTIFACT_BYTES || bytes.len() != 48 + payload_len {
            return Err(AotError::InvalidArtifact);
        }
        let expected = &bytes[16..48];
        let payload = &bytes[48..];
        if Sha256::digest(payload).as_slice() != expected {
            return Err(AotError::InvalidArtifact);
        }
        let artifact: Self =
            postcard::from_bytes(payload).map_err(|_| AotError::InvalidArtifact)?;
        if artifact.module_hash != module_hash(module_bytes) {
            return Err(AotError::InvalidArtifact);
        }
        validate_artifact(&artifact)?;
        Ok(artifact)
    }

    /// Write the serialized artifact to a temporary file next to `path`
    /// and rename it over `path`, creating parent directories. The file is
    /// not fsynced.
    ///
    /// # Errors
    ///
    /// [`AotError::Serialize`] or [`AotError::Io`].
    pub fn write(&self, path: impl AsRef<std::path::Path>) -> Result<(), AotError> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let temporary = path.with_extension(format!(
            "tmp-{}-{}",
            std::process::id(),
            artifact_sequence()
        ));
        let bytes = self.to_bytes()?;
        std::fs::write(&temporary, bytes)?;
        std::fs::rename(&temporary, path)?;
        Ok(())
    }

    /// Read `path` and decode it with [`from_bytes`](Self::from_bytes).
    ///
    /// # Errors
    ///
    /// [`AotError::Io`] if the file cannot be read, otherwise as for
    /// `from_bytes`.
    pub fn read(path: impl AsRef<std::path::Path>, module_bytes: &[u8]) -> Result<Self, AotError> {
        Self::from_bytes(&std::fs::read(path)?, module_bytes)
    }

    /// Copy every function into a W^X executable mapping and build the
    /// guest-PC dispatch table. Same as
    /// [`install_with_min_guest_instructions(0)`](Self::install_with_min_guest_instructions).
    ///
    /// # Errors
    ///
    /// As for `install_with_min_guest_instructions`.
    pub fn install(&self) -> Result<InstalledAotImage, AotError> {
        self.install_with_min_guest_instructions(0)
    }

    /// Install only functions with at least `minimum` static guest
    /// instructions, leaving smaller ones to the baseline JIT, where they can
    /// be cheaper than an AOT function entry.
    ///
    /// # Errors
    ///
    /// [`AotError::InvalidArtifact`] if the artifact's ABI is not the current
    /// one, the function table is invalid, or the installed entry PCs span
    /// more than 64 MiB; [`AotError::Exec`] if
    /// executable memory cannot be allocated.
    pub fn install_with_min_guest_instructions(
        &self,
        minimum: u64,
    ) -> Result<InstalledAotImage, AotError> {
        validate_artifact(self)?;
        let min_pc = self
            .functions
            .iter()
            .filter(|function| function.guest_instructions >= minimum)
            .flat_map(|function| function.entry_pcs.iter().copied())
            .min()
            .unwrap_or(0);
        let max_pc = self
            .functions
            .iter()
            .filter(|function| function.guest_instructions >= minimum)
            .flat_map(|function| function.entry_pcs.iter().copied())
            .max()
            .unwrap_or(min_pc);
        let span = max_pc.saturating_sub(min_pc);
        if span > MAX_AOT_PC_SPAN_BYTES {
            return Err(AotError::InvalidArtifact);
        }
        let installed_count = self
            .functions
            .iter()
            .filter(|function| function.guest_instructions >= minimum)
            .count();
        let slot_count = if installed_count == 0 {
            0
        } else {
            usize::try_from((span >> 1) + 1).map_err(|_| AotError::InvalidArtifact)?
        };
        let mut by_halfword = vec![MISSING_FUNCTION; slot_count].into_boxed_slice();
        let mut functions = Vec::with_capacity(installed_count);
        let mut mapped_pcs = 0usize;
        let selected: Vec<_> = self
            .functions
            .iter()
            .filter(|function| function.guest_instructions >= minimum)
            .collect();
        let mut offsets = Vec::with_capacity(selected.len());
        let mut native_len = 0usize;
        for function in &selected {
            native_len = native_len
                .checked_add(15)
                .map(|length| length & !15)
                .and_then(|length| length.checked_add(function.code.len()))
                .ok_or(AotError::InvalidArtifact)?;
            offsets.push(native_len - function.code.len());
        }
        let executable = if selected.is_empty() {
            None
        } else {
            let mut mapping = ExecMem::alloc(native_len)?;
            let mut written = 0usize;
            const PADDING: [u8; 16] = [0; 16];
            for (function, &offset) in selected.iter().zip(&offsets) {
                if offset > written {
                    mapping.write(&PADDING[..offset - written]);
                }
                mapping.write(&function.code);
                written = offset + function.code.len();
            }
            mapping.finalize();
            Some(Arc::new(mapping))
        };

        for (function, &offset) in selected.iter().zip(&offsets) {
            let mapping = executable.as_ref().expect("selected image has mapping");
            // SAFETY: each offset points at the first byte of code emitted by
            // `compile_aot_function`, whose ABI is exactly `AotFn`.
            let entry = unsafe {
                let pointer = mapping.as_ptr().add(offset);
                std::mem::transmute::<*const u8, AotFn>(pointer)
            };
            let function_index =
                u32::try_from(functions.len()).map_err(|_| AotError::InvalidArtifact)?;
            functions.push(InstalledFunction { entry });
            for &pc in &function.entry_pcs {
                let index =
                    usize::try_from((pc - min_pc) >> 1).map_err(|_| AotError::InvalidArtifact)?;
                let Some(slot) = by_halfword.get_mut(index) else {
                    return Err(AotError::InvalidArtifact);
                };
                if *slot != MISSING_FUNCTION {
                    return Err(AotError::InvalidArtifact);
                }
                *slot = function_index;
                mapped_pcs += 1;
            }
        }
        Ok(InstalledAotImage {
            base_pc: min_pc,
            by_halfword,
            functions,
            executable,
            mapped_pcs,
            telemetry: std::env::var_os("RISKY_AOT_STATS").is_some(),
            entries: AtomicU64::new(0),
            retired: AtomicU64::new(0),
        })
    }
}

fn artifact_sequence() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    SEQUENCE.fetch_add(1, Ordering::Relaxed)
}

/// Checks shared by [`AotArtifact::from_bytes`] and installation, so an
/// artifact restored any other way (it implements `Deserialize`) is held to
/// the same rules: the current ABI, which covers the data layout compiled
/// code accesses, and a well-formed function table.
fn validate_artifact(artifact: &AotArtifact) -> Result<(), AotError> {
    if artifact.abi != aot_abi() {
        return Err(AotError::InvalidArtifact);
    }
    let mut entries = BTreeSet::new();
    for function in &artifact.functions {
        if function.start_pc >= function.end_pc
            || function.code.is_empty()
            || function.entry_pcs.is_empty()
            || function.code.len() > 16 * 1024 * 1024
        {
            return Err(AotError::InvalidArtifact);
        }
        for &pc in &function.entry_pcs {
            if pc < function.start_pc || pc >= function.end_pc || pc & 1 != 0 || !entries.insert(pc)
            {
                return Err(AotError::InvalidArtifact);
            }
        }
    }
    Ok(())
}

fn module_hash(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn static_code_pointers(
    elf: &Elf64<'_>,
    symbols: &[ElfSymbol],
) -> Result<BTreeMap<u64, Vec<u64>>, risky_elf::ElfError> {
    let ranges: BTreeMap<_, _> = symbols
        .iter()
        .map(|symbol| (symbol.value, symbol.value.saturating_add(symbol.size)))
        .collect();
    let mut pointers: BTreeMap<u64, BTreeSet<u64>> = BTreeMap::new();
    for header in elf
        .program_headers()?
        .into_iter()
        .filter(|header| header.p_type == 1 && header.p_flags & 1 == 0)
    {
        let start = header.p_offset as usize;
        let end = start.saturating_add(header.p_filesz as usize);
        let Some(bytes) = elf.bytes.get(start..end) else {
            continue;
        };
        for chunk in bytes.chunks_exact(8) {
            let target = u64::from_le_bytes(chunk.try_into().expect("eight-byte chunk"));
            let Some((&function_start, &function_end)) = ranges.range(..=target).next_back() else {
                continue;
            };
            if target < function_end && target & 1 == 0 {
                pointers.entry(function_start).or_default().insert(target);
            }
        }
    }
    Ok(pointers
        .into_iter()
        .map(|(start, targets)| (start, targets.into_iter().collect()))
        .collect())
}

fn discover_function(
    module: &Module,
    name: String,
    start: u64,
    size: u64,
    extra_leaders: &[u64],
) -> Option<DiscoveredFunction> {
    let end = start.checked_add(size)?;
    let mut leaders = BTreeSet::from([start]);
    leaders.extend(
        extra_leaders
            .iter()
            .copied()
            .filter(|pc| *pc >= start && *pc < end && module.predecoded.slot(*pc).is_some()),
    );
    let mut guest_instructions = 0u64;
    let mut pc = start;
    while pc < end {
        let slot = module.predecoded.slot(pc)?;
        if !hybrid_supported(&slot.instr) {
            return None;
        }
        let length = u64::from(slot.length);
        let next = pc.checked_add(length)?;
        if next > end {
            return None;
        }
        guest_instructions += if slot.length == 8 { 2 } else { 1 };
        match slot.instr {
            Instr::Beq { imm, .. }
            | Instr::Bne { imm, .. }
            | Instr::Blt { imm, .. }
            | Instr::Bge { imm, .. }
            | Instr::Bltu { imm, .. }
            | Instr::Bgeu { imm, .. } => {
                insert_internal(&mut leaders, pc.wrapping_add(imm as u64), start, end);
                insert_internal(&mut leaders, next, start, end);
            }
            Instr::Jal { rd, imm } => {
                insert_internal(&mut leaders, pc.wrapping_add(imm as u64), start, end);
                if rd != 0 {
                    insert_internal(&mut leaders, next, start, end);
                }
            }
            Instr::FusedAuipcJalr { rd, imm } => {
                insert_internal(&mut leaders, pc.wrapping_add(imm as u64), start, end);
                if rd != 0 {
                    insert_internal(&mut leaders, next, start, end);
                }
            }
            Instr::Jalr { rd, .. } => {
                if rd != 0 {
                    insert_internal(&mut leaders, next, start, end);
                }
            }
            Instr::Ecall | Instr::Ebreak => {
                insert_internal(&mut leaders, next, start, end);
            }
            _ => {}
        }
        pc = next;
    }
    if pc != end {
        return None;
    }

    // Every sequential location immediately following a terminator is a
    // valid re-entry candidate. Add it even after an unconditional jump:
    // another direct/data-table edge may reach the bytes.
    pc = start;
    while pc < end {
        let slot = module.predecoded.slot(pc)?;
        let next = pc.checked_add(u64::from(slot.length))?;
        if is_terminator(&slot.instr) {
            insert_internal(&mut leaders, next, start, end);
        }
        pc = next;
    }

    let leader_list: Vec<_> = leaders.into_iter().collect();
    let mut blocks = Vec::with_capacity(leader_list.len());
    for &block_start in &leader_list {
        let mut body = Vec::new();
        let mut block_pc = block_start;
        let mut retired = 0u32;
        let term = loop {
            if block_pc >= end {
                break AotTerm::Fallthrough { next_pc: end };
            }
            let slot = module.predecoded.slot(block_pc)?;
            let length = u64::from(slot.length);
            let next = block_pc.checked_add(length)?;
            let guest_ops = if slot.length == 8 { 2 } else { 1 };
            if let Some(term) = aot_term(&slot.instr, block_pc, next) {
                if !matches!(term, AotTerm::RuntimeExit { .. }) {
                    retired = retired.checked_add(guest_ops)?;
                }
                break term;
            }
            body.push((block_pc, slot.instr, length));
            retired = retired.checked_add(guest_ops)?;
            block_pc = next;
            if leader_list.binary_search(&block_pc).is_ok() {
                break AotTerm::Fallthrough { next_pc: block_pc };
            }
            if block_pc > end {
                return None;
            }
        };
        blocks.push(AotBlock {
            start_pc: block_start,
            body,
            instr_count: retired,
            term,
        });
    }
    Some(DiscoveredFunction {
        name,
        function: AotFunction {
            start_pc: start,
            end_pc: end,
            blocks,
        },
        guest_instructions,
    })
}

fn insert_internal(leaders: &mut BTreeSet<u64>, pc: u64, start: u64, end: u64) {
    if pc >= start && pc < end && pc & 1 == 0 {
        leaders.insert(pc);
    }
}

fn is_terminator(instruction: &Instr) -> bool {
    matches!(
        instruction,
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
    )
}

fn aot_term(instruction: &Instr, pc: u64, next: u64) -> Option<AotTerm> {
    Some(match *instruction {
        Instr::Beq { rs1, rs2, imm } => branch_term(Cond::EQ, rs1, rs2, pc, next, imm),
        Instr::Bne { rs1, rs2, imm } => branch_term(Cond::NE, rs1, rs2, pc, next, imm),
        Instr::Blt { rs1, rs2, imm } => branch_term(Cond::LT, rs1, rs2, pc, next, imm),
        Instr::Bge { rs1, rs2, imm } => branch_term(Cond::GE, rs1, rs2, pc, next, imm),
        Instr::Bltu { rs1, rs2, imm } => branch_term(Cond::LO, rs1, rs2, pc, next, imm),
        Instr::Bgeu { rs1, rs2, imm } => branch_term(Cond::HS, rs1, rs2, pc, next, imm),
        Instr::Jal { rd, imm } | Instr::FusedAuipcJalr { rd, imm } => AotTerm::Jump {
            target_pc: pc.wrapping_add(imm as u64),
            link_reg: rd,
            link_pc: next,
        },
        Instr::Jalr { rd, rs1, imm } => AotTerm::Indirect {
            rs1,
            imm,
            link_reg: rd,
            link_pc: next,
        },
        Instr::Ecall | Instr::Ebreak => AotTerm::RuntimeExit { pc },
        _ => return None,
    })
}

fn branch_term(cond: Cond, rs1: u8, rs2: u8, pc: u64, next: u64, imm: i64) -> AotTerm {
    AotTerm::Branch {
        cond,
        rs1,
        rs2,
        taken_pc: pc.wrapping_add(imm as u64),
        fall_pc: next,
    }
}

fn audit_functions(module: &Module, executable_bytes: u64, symbols: &[ElfSymbol]) -> AotAudit {
    let unique: BTreeMap<_, _> = symbols
        .iter()
        .map(|symbol| ((symbol.value, symbol.size), symbol))
        .collect();
    let ranges: Vec<_> = unique
        .keys()
        .map(|&(start, size)| (start, start.saturating_add(size)))
        .collect();
    let function_bytes = merged_len(&ranges);
    let mut audit = AotAudit {
        executable_bytes,
        function_symbols: symbols.len() as u64,
        unique_functions: unique.len() as u64,
        function_bytes,
        ..AotAudit::default()
    };
    let mut unsupported_occurrences: BTreeMap<String, u64> = BTreeMap::new();
    let mut unsupported_functions: BTreeMap<String, u64> = BTreeMap::new();

    for &(start, size) in unique.keys() {
        let end = start.saturating_add(size);
        let mut pc = start;
        let mut decoded = true;
        let mut supported = true;
        let mut function_unsupported = BTreeSet::new();
        while pc < end {
            let Some(slot) = module.predecoded.slot(pc) else {
                decoded = false;
                supported = false;
                break;
            };
            let guest_ops = if slot.length == 8 { 2 } else { 1 };
            audit.instructions += guest_ops;
            classify_control(&slot.instr, &mut audit);
            if hybrid_supported(&slot.instr) {
                audit.supported_instructions += guest_ops;
            } else {
                supported = false;
                let name = instruction_name(&slot.instr);
                *unsupported_occurrences.entry(name.clone()).or_default() += guest_ops;
                function_unsupported.insert(name);
            }
            let next = pc.saturating_add(u64::from(slot.length));
            if next <= pc || next > end {
                decoded = false;
                supported = false;
                break;
            }
            pc = next;
        }
        if decoded && pc == end {
            audit.decoded_functions += 1;
        }
        if decoded && supported && pc == end {
            audit.supported_functions += 1;
        }
        for name in function_unsupported {
            *unsupported_functions.entry(name).or_default() += 1;
        }
    }

    audit.unsupported = unsupported_occurrences
        .into_iter()
        .map(|(instruction, occurrences)| UnsupportedClass {
            functions: unsupported_functions[&instruction],
            instruction,
            occurrences,
        })
        .collect();
    audit.unsupported.sort_by(|left, right| {
        right
            .occurrences
            .cmp(&left.occurrences)
            .then_with(|| left.instruction.cmp(&right.instruction))
    });
    audit
}

fn merged_len(ranges: &[(u64, u64)]) -> u64 {
    let mut ranges = ranges.to_vec();
    ranges.sort_unstable();
    let mut total = 0u64;
    let mut current: Option<(u64, u64)> = None;
    for (start, end) in ranges {
        if start >= end {
            continue;
        }
        current = match current {
            None => Some((start, end)),
            Some((base, limit)) if start <= limit => Some((base, limit.max(end))),
            Some((base, limit)) => {
                total = total.saturating_add(limit - base);
                Some((start, end))
            }
        };
    }
    if let Some((base, limit)) = current {
        total = total.saturating_add(limit - base);
    }
    total
}

#[cfg(test)]
mod coverage_tests {
    use super::*;
    use risky_jit::STOP_NEXT_BLOCK;

    #[test]
    fn artifact_roundtrip_is_module_keyed_and_checksum_protected() {
        let module = b"exact guest bytes";
        let artifact = AotArtifact {
            abi: aot_abi(),
            module_hash: module_hash(module),
            functions: Vec::new(),
        };
        let encoded = artifact.to_bytes().unwrap();
        let decoded = AotArtifact::from_bytes(&encoded, module).unwrap();
        assert!(decoded.functions.is_empty());
        assert!(matches!(
            AotArtifact::from_bytes(&encoded, b"different guest"),
            Err(AotError::InvalidArtifact)
        ));

        let mut corrupt = encoded;
        *corrupt.last_mut().unwrap() ^= 1;
        assert!(matches!(
            AotArtifact::from_bytes(&corrupt, module),
            Err(AotError::InvalidArtifact)
        ));
    }

    /// Images from an older ABI, or compiled against another data layout,
    /// are rejected, whether loaded with `from_bytes` or restored otherwise
    /// and installed directly.
    #[test]
    fn artifacts_with_another_abi_or_layout_are_rejected() {
        let module = b"exact guest bytes";
        let other_layout = aot_abi().replace(&format!("{:016x}", risky_jit::layout_fingerprint()), "0000000000000000");
        for abi in ["risky-aot-x86_64-v2-cranelift-0.116".to_string(), other_layout] {
            let artifact = AotArtifact { abi: abi.clone(), module_hash: module_hash(module), functions: Vec::new() };
            let encoded = artifact.to_bytes().unwrap();
            assert!(matches!(AotArtifact::from_bytes(&encoded, module), Err(AotError::InvalidArtifact)), "{abi}");
            assert!(matches!(artifact.install(), Err(AotError::InvalidArtifact)), "install: {abi}");
        }
    }

    #[test]
    fn installed_image_dispatches_secondary_pc_with_exact_fuel() {
        let function = AotFunction {
            start_pc: 0x1000,
            end_pc: 0x1020,
            blocks: vec![AotBlock {
                start_pc: 0x1010,
                body: vec![(
                    0x1010,
                    Instr::Addi {
                        rd: 10,
                        rs1: 10,
                        imm: 9,
                    },
                    4,
                )],
                instr_count: 1,
                term: AotTerm::Fallthrough { next_pc: 0x2000 },
            }],
        };
        // The compiler requires the declared symbol start to be an entry.
        let mut function = function;
        function.start_pc = 0x1010;
        let compiled = compile_aot_function(&function).unwrap();
        let artifact = AotArtifact {
            abi: aot_abi(),
            module_hash: module_hash(b"guest"),
            functions: vec![AotFunctionBlob {
                name: "secondary".to_string(),
                start_pc: 0x1010,
                end_pc: 0x1020,
                entry_pcs: vec![0x1010],
                guest_instructions: 1,
                code: compiled.bytes,
            }],
        };
        let installed = artifact.install().unwrap();
        let mut cpu = Cpu64::new();
        cpu.pc = 0x1010;
        let mut memory = ContigArena::new(0, 0x4000);
        let code = unsafe {
            installed
                .dispatch(cpu.pc, &raw mut cpu, &raw mut memory, 1)
                .unwrap()
        };
        assert_eq!(code, STOP_NEXT_BLOCK);
        assert_eq!(cpu.xregs[10], 9);
        assert_eq!(cpu.instret, 1);
        assert_eq!(cpu.pc, 0x2000);
        assert_eq!(installed.entries(), 0, "telemetry is off by default");
        assert_eq!(installed.retired(), 0, "telemetry is off by default");
        assert_eq!(installed.mapped_pcs(), 1);
    }
}

fn hybrid_supported(instruction: &Instr) -> bool {
    risky_jit::trace::body_supported(instruction)
        || matches!(
            instruction,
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
        )
}

fn classify_control(instruction: &Instr, audit: &mut AotAudit) {
    match instruction {
        Instr::Beq { .. }
        | Instr::Bne { .. }
        | Instr::Blt { .. }
        | Instr::Bge { .. }
        | Instr::Bltu { .. }
        | Instr::Bgeu { .. } => audit.conditional_branches += 1,
        Instr::Jal { .. } | Instr::FusedAuipcJalr { .. } => audit.direct_jumps += 1,
        Instr::Jalr { .. } => audit.indirect_jumps += 1,
        Instr::Ecall | Instr::Ebreak => audit.environment_exits += 1,
        _ => {}
    }
}

fn instruction_name(instruction: &Instr) -> String {
    let debug = format!("{instruction:?}");
    debug
        .split([' ', '{'])
        .next()
        .unwrap_or("Unknown")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::merged_len;

    #[test]
    fn overlapping_symbol_aliases_count_once() {
        assert_eq!(merged_len(&[(10, 20), (10, 20), (15, 30), (40, 44)]), 24);
    }
}
