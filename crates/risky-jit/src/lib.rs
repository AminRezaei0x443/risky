//! Baseline native compilation of RV64 guest code for x86-64 and AArch64
//! hosts.
//!
//! [`compile_block`] and [`compile_block_for`] translate one guest basic
//! block, read from a [`risky_core::Predecoded`] table, into host machine code
//! returned as a [`CompiledBlock`]. [`ExecMem`] holds that code in an
//! executable mapping. `risky-runtime` owns the block cache, block linking,
//! dispatch, fault handling, and fallback to the interpreter; this crate
//! produces code and the helpers that code calls.
//!
//! # Host support
//!
//! | Item | x86-64 | AArch64 | other |
//! |------|--------|---------|-------|
//! | [`execmem`], [`helpers`], [`HostIsa`] | yes | yes | yes |
//! | `compile_block`, `CompiledBlock`, `STOP_*`, `ir`, `lower`, `cse`, `dce` | yes | yes | no |
//! | `x86_64` module, `STOP_FUEL` | yes | no | no |
//! | `aarch64` and `codegen` modules | no | yes | no |
//! | `cranelift_backend` and `trace` modules (`cranelift` feature) | yes | no | no |
//!
//! The crate builds only on Unix hosts, because [`execmem`] uses `mmap`,
//! `mprotect`, and `sysconf`.
//!
//! # Native block ABI
//!
//! A compiled block is entered at byte offset 0 as
//! `extern "C" fn(cpu: *mut Cpu64, mem: *mut M) -> u64`, where `M` is
//! [`risky_memory::ContigArena`] or [`risky_memory::SparsePages`] as selected
//! by the [`BackendKind`] passed to [`compile_block_for`]. On x86-64 the
//! arguments arrive in `rdi` and `rsi` (System V); on AArch64 in `x0` and
//! `x1` (AAPCS64). The return value is one of the `STOP_*` codes. On return,
//! `cpu.xregs`, `cpu.pc`, and `cpu.instret` hold the guest state at the stop
//! point. For [`STOP_FAULT`], `cpu.pending_trap` holds the trap and its PC;
//! see the backend's `STOP_FAULT` for which other fields are exact.
//!
//! Exits that end in a direct branch or jump load an 8-byte target address
//! from a literal pool inside the block (see [`LinkSite`]) and jump to it,
//! so one native call may run a chain of linked blocks before it returns.
//! `cpu.jit_link_budget` bounds the number of linked transfers; when it is
//! exhausted the block returns [`STOP_NEXT_BLOCK`] instead.
//!
//! # Safety obligations for running compiled code
//!
//! Native code performs no validation of its inputs. Whoever calls a block
//! entry, directly or through [`ExecMem::as_fn`], must guarantee for the
//! whole call, including every linked block it reaches:
//!
//! - `cpu` and `mem` are valid and aligned, and no other code accesses
//!   `*cpu` or `*mem` during the call. (Native code passes these same
//!   pointers to the functions in [`helpers`].)
//! - `*mem` has the memory type the block was compiled for. Helpers cast the
//!   pointer to that concrete type.
//! - The public `jit_*` fields of `*mem` hold the values its own methods
//!   maintain. Inline fast paths access host memory at addresses derived
//!   from those fields with no further check.
//! - `cpu.jit_fault` is 0 on entry.
//! - `cpu.jit_reservation_granule` satisfies its documented invariant (set
//!   reservations through `Cpu64::set_reservation`). Inline stores skip the
//!   reservation check when it says no reservation covers their granule.
//! - Every link-pool word holds either the value the compiler emitted or the
//!   entry address of a live block compiled for the same backend and entry
//!   ABI (canonical entry at offset 0, or `linked_entry_offset` for
//!   register-resident x86-64 blocks).
//! - Every row of `cpu.ibc` and `cpu.resident_ibc` whose `target_pc` can match
//!   a guest jump target holds the entry address of a live block with the
//!   ABI that table is used for.
//! - The [`ExecMem`] of every block that can be reached stays mapped.
//!
//! # Optional `cranelift` feature
//!
//! The `cranelift` feature is experimental and has effect only on x86-64. It
//! adds an optimizing path through Cranelift for qualifying blocks (module
//! `cranelift_backend`) and the loop, region, and function compiler in module
//! `trace`, whose compiled code uses a different, three-argument entry ABI
//! documented there. `SECURITY.md` records a known exact-fuel overshoot failure
//! in background-region compilation. The feature also adds Cranelift to the
//! trusted code base.
//!
//! # Example
//!
//! Compile and run `addi a0, a0, 1` followed by `ecall`, which the baseline
//! compiler does not handle, so the block stops in front of it:
//!
//! ```
//! # #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
//! # fn main() -> Result<(), risky_jit::ExecError> {
//! use risky_core::{Cpu64, Predecoded, PredecodedRegion};
//! use risky_jit::{ExecMem, STOP_UNSUPPORTED, compile_block};
//! use risky_memory::ContigArena;
//!
//! // addi a0, a0, 1 ; ecall
//! let code = [0x13, 0x05, 0x15, 0x00, 0x73, 0x00, 0x00, 0x00];
//! let mut predecoded = Predecoded::new();
//! predecoded.push_region(PredecodedRegion::from_bytes(0x1000, &code));
//!
//! let block = compile_block(&predecoded, 0x1000).expect("addi compiles");
//! assert_eq!(block.instr_count, 1);
//!
//! let mut mem = ExecMem::alloc(block.bytes.len())?;
//! mem.write(&block.bytes);
//! mem.finalize();
//! // SAFETY: offset 0 is the block entry with this signature, and the
//! // mapping outlives the call.
//! let entry: extern "C" fn(*mut Cpu64, *mut ContigArena) -> u64 =
//!     unsafe { mem.as_fn() };
//!
//! let mut cpu = Cpu64::new();
//! cpu.xregs[10] = 41;
//! let mut arena = ContigArena::new(0, 4096);
//! // The block makes no linked exits and no memory accesses; both pointers
//! // are valid and exclusive for the call.
//! let stop = entry(&mut cpu, &mut arena);
//!
//! assert_eq!(stop, STOP_UNSUPPORTED);
//! assert_eq!(cpu.xregs[10], 42);
//! assert_eq!(cpu.pc, 0x1004);
//! assert_eq!(cpu.instret, 1);
//! # Ok(())
//! # }
//! # #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
//! # fn main() {}
//! ```

#![warn(missing_docs)]

#[cfg(target_arch = "aarch64")]
pub mod aarch64;
#[cfg(target_arch = "aarch64")]
pub mod codegen;
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
pub mod cse;
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
pub mod dce;
pub mod execmem;
pub mod helpers;
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
pub mod ir;
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
pub mod lower;
#[cfg(target_arch = "x86_64")]
pub mod x86_64;
#[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
pub mod cranelift_backend;
#[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
pub mod trace;

pub use execmem::{ExecError, ExecMem};

/// A fingerprint of the helper addresses in this process.
///
/// Generated code calls the functions in [`helpers`] through absolute
/// addresses embedded in the machine code. Those addresses change from one
/// process to the next under address-space layout randomization, and from
/// one build to the next. Persisted native code records this fingerprint and
/// is rejected when it differs, so code is reused only where every embedded
/// helper address is still correct.
#[must_use]
pub fn helper_fingerprint() -> u64 {
    // FNV-1a over the little-endian addresses.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for a in helpers::all_addresses() {
        for b in (a as u64).to_le_bytes() {
            h = (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    h
}

/// A fingerprint of the data layout that compiled code depends on.
///
/// Generated code reads and writes `Cpu64`, `IbcEntry`, `ContigArena`, and
/// `SparsePages` fields at offsets fixed when it is compiled. The
/// fingerprint hashes those types' sizes and the offsets of every field the
/// code generators use. Persisted native code (the runtime's on-disk block
/// cache and AOT images) records it and is rejected when it differs, so code
/// compiled against another layout is never run, whatever the version
/// numbers say.
#[must_use]
pub fn layout_fingerprint() -> u64 {
    use core::mem::{offset_of, size_of};
    use risky_core::Cpu64;
    use risky_core::cpu::IbcEntry;
    use risky_memory::{ContigArena, SparsePages};
    let parts = [
        size_of::<Cpu64>(),
        offset_of!(Cpu64, xregs),
        offset_of!(Cpu64, fregs),
        offset_of!(Cpu64, pc),
        offset_of!(Cpu64, instret),
        offset_of!(Cpu64, jit_fault),
        offset_of!(Cpu64, jit_reservation_granule),
        offset_of!(Cpu64, jit_link_budget),
        offset_of!(Cpu64, ibc),
        offset_of!(Cpu64, resident_ibc),
        offset_of!(Cpu64, jit_ibc_hits),
        offset_of!(Cpu64, jit_ibc_misses),
        offset_of!(Cpu64, jit_ibc_budget_exits),
        offset_of!(Cpu64, jit_edge_from),
        offset_of!(Cpu64, jit_edge_to),
        offset_of!(Cpu64, jit_edge_seq),
        size_of::<IbcEntry>(),
        offset_of!(IbcEntry, target_pc),
        offset_of!(IbcEntry, entry),
        risky_core::cpu::IBC_SIZE,
        size_of::<ContigArena>(),
        offset_of!(ContigArena, jit_fast_base),
        offset_of!(ContigArena, jit_fast_size),
        offset_of!(ContigArena, jit_fast_host_ptr),
        offset_of!(ContigArena, jit_load_base),
        offset_of!(ContigArena, jit_load_size),
        offset_of!(ContigArena, jit_load_host_ptr),
        size_of::<SparsePages>(),
        offset_of!(SparsePages, jit_page_num),
        offset_of!(SparsePages, jit_page_host),
        offset_of!(SparsePages, jit_page_perm),
    ];
    // FNV-1a over the little-endian values.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for p in parts {
        for b in (p as u64).to_le_bytes() {
            h = (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    h
}

/// Host instruction set this crate was built for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HostIsa {
    /// AArch64 host. The `codegen` backend is available.
    Aarch64,
    /// x86-64 host. The `x86_64` backend is available.
    X86_64,
    /// Any other host. No native backend is built; only [`ExecMem`] and the
    /// [`helpers`] are available.
    Unsupported,
}

impl HostIsa {
    /// Host instruction set selected by `cfg(target_arch)` when this crate was
    /// compiled. No runtime CPU detection is performed.
    pub const fn current() -> Self {
        #[cfg(target_arch = "aarch64")]
        {
            Self::Aarch64
        }
        #[cfg(target_arch = "x86_64")]
        {
            Self::X86_64
        }
        #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
        {
            Self::Unsupported
        }
    }
}

#[cfg(target_arch = "aarch64")]
pub use codegen::{
    BackendKind, CompiledBlock, LinkSite, STOP_FAULT, STOP_NEXT_BLOCK, STOP_UNSUPPORTED,
    compile_block, compile_block_for, jit_exit_to_runtime,
};

#[cfg(target_arch = "x86_64")]
pub use x86_64::{
    BackendKind, CompiledBlock, LinkSite, STOP_FAULT, STOP_FUEL, STOP_NEXT_BLOCK, STOP_UNSUPPORTED,
    compile_block, compile_block_for, jit_exit_to_runtime,
};
