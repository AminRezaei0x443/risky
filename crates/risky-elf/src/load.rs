//! Map RISC-V ELF64 segments through the [`LoaderMemory`] contract.

use crate::parse::{Elf64, ElfError, PF_R, PF_W, PF_X, PT_LOAD, PT_TLS};
use risky_core::{LoaderMemory, Perm};
use std::collections::BTreeMap;

/// Layout parameters for loading a guest image.
#[derive(Clone, Debug)]
pub struct LoadOptions {
    /// Guest page size, which must be a power of two.
    pub page_size: u64,
    /// If `true`, set up a Linux-like stack with argv/envp/auxv at the top
    /// of the configured stack region.
    pub setup_linux_stack: bool,
    /// Exclusive upper address of the optional initial stack.
    pub stack_top: u64,
    /// Size in bytes of the optional initial stack mapping.
    pub stack_size: u64,
    /// argv passed to the guest. The first element is the program name.
    pub argv: Vec<Vec<u8>>,
    /// envp passed to the guest as "KEY=VAL" byte strings.
    pub envp: Vec<Vec<u8>>,
    /// HWCAP bits advertised via AT_HWCAP. Defaults to RV64IMAC.
    pub hwcap: u64,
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
        }
    }
}

/// Linux hardware-capability bits for RV64IMAC.
pub const HWCAP_IMAC: u64 = (1 << 0) | (1 << 2) | (1 << 8) | (1 << 12);
/// Linux hardware-capability bits for RV64IMAFDC.
pub const HWCAP_IMAFDC: u64 = (1 << 0) | (1 << 2) | (1 << 3) | (1 << 5) | (1 << 8) | (1 << 12);

/// Entry point and initial process state after loading an ELF image.
#[derive(Clone, Debug)]
pub struct LoadedImage {
    /// Guest virtual address of the first instruction.
    pub entry: u64,
    /// Initial stack pointer. Meaningful when `setup_linux_stack` is true.
    pub initial_sp: u64,
    /// Initial value of `tp` (x4). 0 if no TLS.
    pub initial_tp: u64,
    pub symbols: BTreeMap<String, u64>,
    pub program_break: u64,
}

/// Map and initialize an image in guest memory.
///
/// Overlapping segment pages are mapped with the union of their permissions.
/// The optional Linux initial stack is built after the segments are loaded.
///
/// # Errors
///
/// Returns an error for malformed headers, unrepresentable layouts, failed
/// memory operations, or a Linux stack request without the `linux` feature.
/// The caller should discard the destination on error because earlier
/// segments may already have been mapped.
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
        let perm = perm_of(ph.p_flags);
        let seg_start = ph.p_vaddr & !(page - 1);
        let seg_end = aligned_end(ph.p_vaddr, ph.p_memsz, page)?;
        ranges.push((seg_start, seg_end, perm));
    }
    ranges.sort_by_key(|r| r.0);
    let mut merged: Vec<(u64, u64, Perm)> = Vec::new();
    for (start, end, perm) in ranges {
        if let Some(last) = merged.last_mut()
            && start <= last.1
        {
            last.1 = last.1.max(end);
            last.2 = Perm(last.2.0 | perm.0);
        } else {
            merged.push((start, end, perm));
        }
    }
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


#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    #[error("Linux stack support requires the linux feature")]
    LinuxDisabled,
    #[error("invalid ELF memory layout")]
    InvalidLayout,
    #[error(transparent)]
    Elf(#[from] ElfError),
    #[error("memory: {0:?}")]
    Mem(risky_core::MemFault),
    #[error("segment offset/filesz outside file")]
    SegmentOutOfFile,
}
