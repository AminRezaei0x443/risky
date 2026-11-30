//! Map RISC-V ELF64 segments through the [`LoaderMemory`] contract.

use crate::parse::{Elf64, ElfError, PF_R, PF_W, PF_X, PT_LOAD, PT_TLS};
use risky_core::{LoaderMemory, Perm};
use std::collections::BTreeMap;

/// Layout parameters for [`load_into`].
///
/// The [`Default`] value uses 4 KiB pages, no Linux stack, a 64 KiB stack
/// ending at `0x8000_0000`, `argv = ["program"]`, an empty environment, and
/// [`HWCAP_IMAC`].
#[derive(Clone, Debug)]
pub struct LoadOptions {
    /// Page size in bytes used to round segment and TLS mappings. Must be a
    /// nonzero power of two. Also reported to the guest as `AT_PAGESZ`.
    pub page_size: u64,
    /// Map a read-write stack at `[stack_top - stack_size, stack_top)` and
    /// write the Linux initial process stack (argc, argv, envp, auxv) at its
    /// top. Requires the `linux` feature; without it [`load_into`] returns
    /// [`LoadError::LinuxDisabled`].
    pub setup_linux_stack: bool,
    /// Exclusive upper address of the stack mapping. Used only when
    /// `setup_linux_stack` is `true`.
    pub stack_top: u64,
    /// Size in bytes of the stack mapping. Used only when
    /// `setup_linux_stack` is `true`. The initial stack contents (argv,
    /// envp, and auxv) must fit in it, or [`load_into`] returns
    /// [`LoadError::StackTooSmall`].
    pub stack_size: u64,
    /// Argument strings, without NUL terminators; the loader appends one to
    /// each. Element 0 is conventionally the program name and is also used
    /// for `AT_EXECFN`. A string containing NUL bytes is copied as is, so the
    /// guest sees it truncated at the first NUL.
    pub argv: Vec<Vec<u8>>,
    /// Environment strings such as `b"KEY=VALUE"`, without NUL terminators.
    /// Copied like [`argv`](Self::argv).
    pub envp: Vec<Vec<u8>>,
    /// Value of the `AT_HWCAP` auxiliary-vector entry.
    pub hwcap: u64,
    /// Map every loaded page with these permissions instead of the
    /// segments' `PF_*` flags. Use [`Perm::RWX`] for bare-metal programs such
    /// as riscv-tests' physical-memory environment, which assume all memory
    /// is readable, writable, and executable. `None` uses the segment flags.
    pub uniform_permissions: Option<Perm>,
    /// The 16 bytes written to the initial stack for `AT_RANDOM`, which C
    /// libraries use to seed stack canaries and pointer guards. Used only
    /// when `setup_linux_stack` is `true`.
    pub at_random: [u8; 16],
}

impl Default for LoadOptions {
    fn default() -> Self {
        Self {
            page_size: 0x1000,
            setup_linux_stack: false,
            stack_top: 0x8000_0000,
            stack_size: 64 * 1024,
            argv: vec![b"program".to_vec()],
            envp: Vec::new(),
            hwcap: HWCAP_IMAC,
            uniform_permissions: None,
            at_random: [0; 16],
        }
    }
}

/// `AT_HWCAP` value for RV64IMAC: one bit per extension letter, bit
/// `letter - 'A'` (I, M, A, C).
pub const HWCAP_IMAC: u64 = (1 << 0) | (1 << 2) | (1 << 8) | (1 << 12);
/// `AT_HWCAP` value for RV64IMAFDC: [`HWCAP_IMAC`] plus the F and D bits.
pub const HWCAP_IMAFDC: u64 = (1 << 0) | (1 << 2) | (1 << 3) | (1 << 5) | (1 << 8) | (1 << 12);

/// Initial register values and layout facts produced by [`load_into`].
#[derive(Clone, Debug)]
pub struct LoadedImage {
    /// `e_entry` from the ELF header. Not checked to lie in an executable
    /// segment.
    pub entry: u64,
    /// Initial `sp` (x2): the 16-byte-aligned address of `argc` on the
    /// Linux initial stack, or 0 when
    /// [`LoadOptions::setup_linux_stack`] is `false`.
    pub initial_sp: u64,
    /// Initial `tp` (x4): start of the TLS block, or 0 when there is no
    /// `PT_TLS` segment.
    pub initial_tp: u64,
    /// Symbol name to `st_value`, as returned by [`Elf64::symbols`].
    pub symbols: BTreeMap<String, u64>,
    /// Page-aligned end of the TLS block if one was allocated, otherwise of
    /// the highest `PT_LOAD` mapping (0 if there is none). Suitable as the
    /// initial program break.
    pub program_break: u64,
}

/// Parse `elf_bytes`, map its segments into `mem`, and copy their contents.
///
/// The ELF header is checked by [`Elf64::parse`]. The steps are:
///
/// 1. **Map `PT_LOAD` segments.** Each `PT_LOAD` with nonzero `p_memsz`
///    covers the pages from `p_vaddr` rounded down to `p_vaddr + p_memsz`
///    rounded up to [`LoadOptions::page_size`]. Each page gets the union of
///    the `PF_R`/`PF_W`/`PF_X` flags of the segments that cover it, so only a
///    page shared by two segments combines their permissions. Consecutive
///    pages with equal permissions are mapped with one
///    [`LoaderMemory::map`] call. A segment with no flags is mapped with
///    [`Perm::NONE`].
/// 2. **Copy file bytes.** For each `PT_LOAD` with nonzero `p_filesz`, the
///    `p_filesz` bytes at `p_offset` are written to `p_vaddr` with
///    [`LoaderMemory::write_bytes_unchecked`], which ignores permissions.
///    Bytes from `p_filesz` to `p_memsz` are not written; they are zero only
///    if the backend's memory was zero. A segment with `p_filesz > p_memsz`
///    is rejected with [`LoadError::InvalidLayout`] before any bytes are
///    written.
/// 3. **TLS.** For the first `PT_TLS` segment, a read-write block of
///    `p_memsz` rounded up to 16 bytes, then to the page size, is mapped
///    starting at the end of the highest `PT_LOAD` mapping (not at the
///    segment's `p_vaddr`; at address 0 if there is no `PT_LOAD`). Its `p_filesz` initialization bytes are copied to
///    the start of the block, and `initial_tp` is set to that start (RISC-V
///    TLS variant I).
/// 4. **Stack.** If [`LoadOptions::setup_linux_stack`] is set, the stack is
///    mapped read-write and the Linux initial stack is written at its top
///    (see below).
/// 5. **Symbols** are collected with [`Elf64::symbols`].
///
/// `ET_DYN` images are loaded at their link-time addresses with no load
/// bias. Relocations, `PT_INTERP`, `PT_DYNAMIC`, `PT_GNU_STACK`, and
/// `p_align` are ignored. Segment addresses are not checked against each
/// other or against the stack; the backend's `map` rejects ranges it cannot
/// hold or that overlap existing mappings.
///
/// # Linux initial stack
///
/// With the `linux` feature, the loader writes, from `stack_top` rounded
/// down to 16 bytes towards lower addresses: the 16
/// [`at_random`](LoadOptions::at_random) bytes, the string `"riscv64"`, the environment strings, and the argument
/// strings, each NUL-terminated. Below those, at a 16-byte-aligned
/// `initial_sp`, it writes `argc`, the argv pointers and a null pointer,
/// the envp pointers and a null pointer, and these auxiliary-vector pairs:
/// `AT_PHDR`, `AT_PHENT`, `AT_PHNUM`, `AT_PAGESZ`, `AT_BASE` (0),
/// `AT_FLAGS` (0), `AT_ENTRY`, `AT_UID`/`AT_EUID`/`AT_GID`/`AT_EGID`
/// (1000), `AT_PLATFORM`, `AT_HWCAP`, `AT_HWCAP2` (0), `AT_SECURE` (0),
/// `AT_RANDOM`, `AT_EXECFN` (argv\[0\], or the platform string if argv is
/// empty), and `AT_NULL`. `AT_PHDR` is the `PT_PHDR` address if present,
/// otherwise computed from the `PT_LOAD` segment whose file range contains
/// `e_phoff`, otherwise 0. The loader computes the total size first and
/// writes nothing to the stack if it does not fit in `stack_size`.
///
/// # Errors
///
/// - [`LoadError::Elf`] if the header or a header table is malformed.
/// - [`LoadError::InvalidLayout`] if `page_size` is not a power of two, a
///   rounded segment or TLS end overflows `u64`, a mapping length does not
///   fit in `usize`, or `stack_size > stack_top`.
/// - [`LoadError::SegmentOutOfFile`] if a `PT_LOAD` or `PT_TLS` file range
///   lies outside `elf_bytes`.
/// - [`LoadError::Mem`] if the backend rejects a mapping or a write.
/// - [`LoadError::StackTooSmall`] if the initial stack contents do not fit
///   in `stack_size` (or below `stack_top`).
/// - [`LoadError::LinuxDisabled`] if `setup_linux_stack` is set without the
///   `linux` feature.
///
/// A failure can leave earlier mappings and writes in place; discard `mem`
/// when this function returns an error.
///
/// # Example
///
/// ```
/// use risky_elf::{LoadOptions, load_into};
/// use risky_memory::{ContigArena, GuestMemory, MemFault};
///
/// // A minimal ET_EXEC image: one read-execute PT_LOAD covering the whole
/// // file at 0x10000, with a single `ecall` at the entry point.
/// let mut elf = vec![0u8; 0x7c];
/// elf[..4].copy_from_slice(b"\x7fELF");
/// elf[4] = 2; // ELFCLASS64
/// elf[5] = 1; // little-endian
/// elf[0x10..0x12].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
/// elf[0x12..0x14].copy_from_slice(&243u16.to_le_bytes()); // EM_RISCV
/// elf[0x18..0x20].copy_from_slice(&0x10078u64.to_le_bytes()); // e_entry
/// elf[0x20..0x28].copy_from_slice(&64u64.to_le_bytes()); // e_phoff
/// elf[0x36..0x38].copy_from_slice(&56u16.to_le_bytes()); // e_phentsize
/// elf[0x38..0x3a].copy_from_slice(&1u16.to_le_bytes()); // e_phnum
/// let ph = 64;
/// elf[ph..ph + 4].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
/// elf[ph + 4..ph + 8].copy_from_slice(&5u32.to_le_bytes()); // PF_R | PF_X
/// elf[ph + 0x10..ph + 0x18].copy_from_slice(&0x10000u64.to_le_bytes()); // p_vaddr
/// elf[ph + 0x20..ph + 0x28].copy_from_slice(&0x7cu64.to_le_bytes()); // p_filesz
/// elf[ph + 0x28..ph + 0x30].copy_from_slice(&0x7cu64.to_le_bytes()); // p_memsz
/// elf[0x78..0x7c].copy_from_slice(&0x0000_0073u32.to_le_bytes()); // ecall
///
/// let mut mem = ContigArena::new(0x10000, 0x10000);
/// let image = load_into(&elf, &mut mem, &LoadOptions::default())?;
/// assert_eq!(image.entry, 0x10078);
/// assert_eq!(image.program_break, 0x11000);
/// assert_eq!(mem.fetch_u32(0x10078), Ok(0x0000_0073));
/// // The segment is read-execute, so guest writes are denied.
/// assert!(matches!(
///     mem.write_u32(0x10078, 0),
///     Err(MemFault::PermissionDenied { .. })
/// ));
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub fn load_into<M: LoaderMemory>(
    elf_bytes: &[u8],
    mem: &mut M,
    opts: &LoadOptions,
) -> Result<LoadedImage, LoadError> {
    let elf = Elf64::parse(elf_bytes)?;
    let phdrs = elf.program_headers()?;

    // ---- Coalesce overlapping PT_LOAD page ranges; union perms.
    let page = opts.page_size;
    if !page.is_power_of_two() {
        return Err(LoadError::InvalidLayout);
    }
    let mut ranges: Vec<(u64, u64, Perm)> = Vec::new();
    for ph in &phdrs {
        if ph.p_type != PT_LOAD || ph.p_memsz == 0 {
            continue;
        }
        let perm = opts
            .uniform_permissions
            .unwrap_or_else(|| perm_of(ph.p_flags));
        let seg_start = ph.p_vaddr & !(page - 1);
        let seg_end = aligned_end(ph.p_vaddr, ph.p_memsz, page)?;
        ranges.push((seg_start, seg_end, perm));
    }
    let merged = page_permissions(&ranges);
    let mut highest = 0u64;
    for (start, end, perm) in &merged {
        let len = usize::try_from(end - start).map_err(|_| LoadError::InvalidLayout)?;
        mem.map(*start, len, *perm).map_err(LoadError::Mem)?;
        if *end > highest {
            highest = *end;
        }
    }

    // ---- Populate file bytes (write_bytes_unchecked bypasses perms).
    for ph in &phdrs {
        if ph.p_type != PT_LOAD || ph.p_filesz == 0 {
            continue;
        }
        if ph.p_filesz > ph.p_memsz {
            return Err(LoadError::InvalidLayout);
        }
        let file_off = ph.p_offset as usize;
        let file_end = file_off
            .checked_add(ph.p_filesz as usize)
            .ok_or(LoadError::SegmentOutOfFile)?;
        if file_end > elf_bytes.len() {
            return Err(LoadError::SegmentOutOfFile);
        }
        mem.write_bytes_unchecked(ph.p_vaddr, &elf_bytes[file_off..file_end])
            .map_err(LoadError::Mem)?;
    }

    // ---- TLS: allocate at top of program area, set tp.
    let mut initial_tp = 0u64;
    let mut tls_top = highest;
    if let Some(tls_ph) = phdrs.iter().find(|p| p.p_type == PT_TLS) {
        let tls_size = aligned_end(0, tls_ph.p_memsz, 16)?;
        let tls_region_start = highest;
        let tls_region_end = aligned_end(tls_region_start, tls_size, page)?;
        let tls_len = usize::try_from(tls_region_end - tls_region_start)
            .map_err(|_| LoadError::InvalidLayout)?;
        mem.map(tls_region_start, tls_len, Perm::RW)
            .map_err(LoadError::Mem)?;
        // Copy initialized TLS image (filesz bytes); BSS portion is already 0.
        if tls_ph.p_filesz > 0 {
            let off = tls_ph.p_offset as usize;
            let end = off
                .checked_add(tls_ph.p_filesz as usize)
                .ok_or(LoadError::SegmentOutOfFile)?;
            if end > elf_bytes.len() {
                return Err(LoadError::SegmentOutOfFile);
            }
            mem.write_bytes_unchecked(tls_region_start, &elf_bytes[off..end])
                .map_err(LoadError::Mem)?;
        }
        // psABI TLS Variant I: tp points at the start of the TLS block;
        // statically-allocated TLS data lives at tp + offset.
        initial_tp = tls_region_start;
        tls_top = tls_region_end;
    }
    let program_break = tls_top;

    // ---- Stack: argv / envp / auxv setup.
    #[allow(unused_mut)]
    let mut initial_sp = 0;
    if opts.setup_linux_stack {
        #[cfg(not(feature = "linux"))]
        return Err(LoadError::LinuxDisabled);
        #[cfg(feature = "linux")]
        {
            let stack_base = opts
                .stack_top
                .checked_sub(opts.stack_size)
                .ok_or(LoadError::InvalidLayout)?;
            mem.map(stack_base, opts.stack_size as usize, Perm::RW)
                .map_err(LoadError::Mem)?;
            initial_sp = crate::linux::setup_linux_stack(mem, opts, &elf, initial_tp)?;
        }
    }

    let symbols = elf.symbols()?;

    Ok(LoadedImage {
        entry: elf.e_entry,
        initial_sp,
        initial_tp,
        symbols,
        program_break,
    })
}

fn perm_of(p_flags: u32) -> Perm {
    let mut bits = 0u8;
    if p_flags & PF_R != 0 {
        bits |= Perm::R.0;
    }
    if p_flags & PF_W != 0 {
        bits |= Perm::W.0;
    }
    if p_flags & PF_X != 0 {
        bits |= Perm::X.0;
    }
    Perm(bits)
}

/// Split page-aligned `(start, end, perm)` ranges into disjoint pieces,
/// give each piece the union of the permissions of the ranges covering it,
/// and coalesce adjacent pieces with equal permissions. Gaps stay unmapped.
fn page_permissions(ranges: &[(u64, u64, Perm)]) -> Vec<(u64, u64, Perm)> {
    let mut bounds: Vec<u64> = ranges.iter().flat_map(|r| [r.0, r.1]).collect();
    bounds.sort_unstable();
    bounds.dedup();
    let mut out: Vec<(u64, u64, Perm)> = Vec::new();
    for pair in bounds.windows(2) {
        let (start, end) = (pair[0], pair[1]);
        let covering: Vec<_> = ranges
            .iter()
            .filter(|r| r.0 <= start && end <= r.1)
            .collect();
        if covering.is_empty() {
            continue;
        }
        let perm = Perm(covering.iter().fold(0, |acc, r| acc | r.2.0));
        match out.last_mut() {
            Some(last) if last.1 == start && last.2 == perm => last.1 = end,
            _ => out.push((start, end, perm)),
        }
    }
    out
}

fn aligned_end(start: u64, len: u64, align: u64) -> Result<u64, LoadError> {
    let end = start.checked_add(len).ok_or(LoadError::InvalidLayout)?;
    let padding = end.wrapping_neg() & (align - 1);
    end.checked_add(padding).ok_or(LoadError::InvalidLayout)
}

#[cfg(kani)]
mod verification {
    use super::*;

    #[kani::proof]
    fn aligned_end_matches_wide_arithmetic() {
        let start: u64 = kani::any();
        let len: u64 = kani::any();
        let shift: u32 = kani::any();
        kani::assume(shift < 64);
        let align = 1_u64 << shift;
        let mask = u128::from(align) - 1;
        let expected = (u128::from(start) + u128::from(len) + mask) & !mask;
        let actual = aligned_end(start, len, align);
        if let Ok(expected) = u64::try_from(expected) {
            assert_eq!(actual.ok(), Some(expected));
        } else {
            assert!(matches!(actual, Err(LoadError::InvalidLayout)));
        }
    }
}

/// Reason [`load_into`] failed. See its "Errors" section for when each
/// variant is returned.
#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    /// [`LoadOptions::setup_linux_stack`] was set but the crate was built
    /// without the `linux` feature. Returned after the segments and TLS
    /// block have been mapped.
    #[error("Linux stack support requires the linux feature")]
    LinuxDisabled,
    /// The page size is not a power of two, a rounded segment, TLS, or stack
    /// bound does not fit in `u64`, or a mapping length does not fit in
    /// `usize`.
    #[error("invalid ELF memory layout")]
    InvalidLayout,
    /// The ELF header, program header table, section header table, or symbol
    /// table is malformed.
    #[error(transparent)]
    Elf(#[from] ElfError),
    /// The memory backend rejected a mapping or write, for example a range
    /// outside a `ContigArena` window or one that overlaps an existing
    /// mapping.
    #[error("memory: {0:?}")]
    Mem(risky_core::MemFault),
    /// A `PT_LOAD` or `PT_TLS` segment's `p_offset + p_filesz` overflows or
    /// extends past the end of the input.
    #[error("segment offset/filesz outside file")]
    SegmentOutOfFile,
    /// The Linux initial stack (strings, argv, envp, and auxv) needs
    /// `needed` bytes but the stack mapping has only `available`. `needed`
    /// is `u64::MAX` if the size overflows. Returned after the stack is
    /// mapped and before anything is written to it.
    #[error("initial stack needs {needed} bytes but the stack has {available}")]
    StackTooSmall {
        /// Bytes the initial stack contents need.
        needed: u64,
        /// Size of the stack mapping (at most `stack_top` rounded down to 16).
        available: u64,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    const RX: Perm = Perm(5);
    const RW: Perm = Perm(3);

    /// Exhaustive check over every list of one to three ranges with
    /// endpoints in 0..=4 and every permission set: each address gets
    /// exactly the union of the permissions of the ranges covering it, and
    /// the output pieces are sorted, non-empty, disjoint, and coalesced.
    #[test]
    #[cfg_attr(miri, ignore = "512K cases of pure arithmetic with no unsafe code")]
    fn page_permissions_match_the_per_address_union() {
        let mut singles = Vec::new();
        for start in 0..4u64 {
            for end in start + 1..=4 {
                for perm in 0..8u8 {
                    singles.push((start, end, Perm(perm)));
                }
            }
        }
        let check = |ranges: &[(u64, u64, Perm)]| {
            let pieces = page_permissions(ranges);
            for pair in pieces.windows(2) {
                assert!(pair[0].1 <= pair[1].0, "{ranges:?} -> {pieces:?}");
                assert!(
                    pair[0].1 < pair[1].0 || pair[0].2 != pair[1].2,
                    "not coalesced: {pieces:?}"
                );
            }
            for addr in 0..4u64 {
                let expected = ranges
                    .iter()
                    .filter(|r| r.0 <= addr && addr < r.1)
                    .fold(None, |acc: Option<u8>, r| Some(acc.unwrap_or(0) | r.2.0));
                let actual = pieces
                    .iter()
                    .find(|p| p.0 <= addr && addr < p.1)
                    .map(|p| p.2.0);
                assert_eq!(actual, expected, "{ranges:?} at {addr}");
            }
            assert!(pieces.iter().all(|p| p.0 < p.1));
        };
        for a in &singles {
            check(&[*a]);
            for b in &singles {
                check(&[*a, *b]);
                for c in &singles {
                    check(&[*a, *b, *c]);
                }
            }
        }
    }

    #[test]
    fn touching_segments_keep_their_own_permissions() {
        let pages = page_permissions(&[(0x1000, 0x3000, RX), (0x3000, 0x4000, RW)]);
        assert_eq!(pages, [(0x1000, 0x3000, RX), (0x3000, 0x4000, RW)]);
    }

    #[test]
    fn only_a_shared_page_combines_permissions() {
        let pages = page_permissions(&[(0x1000, 0x3000, RX), (0x2000, 0x4000, RW)]);
        assert_eq!(
            pages,
            [
                (0x1000, 0x2000, RX),
                (0x2000, 0x3000, Perm(7)),
                (0x3000, 0x4000, RW)
            ]
        );
    }

    #[test]
    fn equal_permissions_coalesce_and_gaps_stay_unmapped() {
        let pages = page_permissions(&[
            (0x3000, 0x4000, RW),
            (0x1000, 0x2000, RX),
            (0x4000, 0x5000, RW),
        ]);
        assert_eq!(pages, [(0x1000, 0x2000, RX), (0x3000, 0x5000, RW)]);
    }

    #[test]
    fn file_size_larger_than_memory_size_is_rejected() {
        let mut elf = vec![0u8; 0x1010];
        elf[0..4].copy_from_slice(b"\x7fELF");
        elf[4] = 2;
        elf[5] = 1;
        elf[0x10..0x12].copy_from_slice(&2u16.to_le_bytes());
        elf[0x12..0x14].copy_from_slice(&243u16.to_le_bytes());
        elf[0x20..0x28].copy_from_slice(&0x40u64.to_le_bytes());
        elf[0x36..0x38].copy_from_slice(&56u16.to_le_bytes());
        elf[0x38..0x3a].copy_from_slice(&1u16.to_le_bytes());
        let ph = 0x40;
        elf[ph..ph + 4].copy_from_slice(&PT_LOAD.to_le_bytes());
        elf[ph + 4..ph + 8].copy_from_slice(&(PF_R | PF_W).to_le_bytes());
        elf[ph + 8..ph + 16].copy_from_slice(&0x1000u64.to_le_bytes());
        elf[ph + 0x10..ph + 0x18].copy_from_slice(&0x10000u64.to_le_bytes());
        elf[ph + 0x20..ph + 0x28].copy_from_slice(&16u64.to_le_bytes());
        elf[ph + 0x28..ph + 0x30].copy_from_slice(&8u64.to_le_bytes());
        let mut mem = risky_memory::ContigArena::new(0x10000, 0x10000);
        let opts = LoadOptions {
            setup_linux_stack: false,
            ..LoadOptions::default()
        };
        let err = load_into(&elf, &mut mem, &opts).unwrap_err();
        assert!(matches!(err, LoadError::InvalidLayout), "{err:?}");
        assert!(
            mem.read_bytes_unchecked(0x10008, 8)
                .unwrap()
                .iter()
                .all(|&b| b == 0)
        );
    }
}
