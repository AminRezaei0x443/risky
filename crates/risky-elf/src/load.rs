//! Map an ELF64 RISC-V program into a [`ContigArena`].

use crate::parse::{Elf64, ElfError, PF_R, PF_W, PF_X, PT_LOAD};
use risky_core::Perm;
use risky_memory::ContigArena;
use std::collections::BTreeMap;

#[derive(Clone, Debug)]
pub struct LoadOptions {
    /// Page size used to round segments. RISC-V psABI default is 4 KiB.
    pub page_size: u64,
    /// If `true`, set up a Linux-like stack with argc/argv/envp/auxv at
    /// the top of memory. v0 stub: argc=1, argv[0]="program", no env, no aux.
    /// Test-mode loaders set this to `false`.
    pub setup_linux_stack: bool,
    /// Top of the stack region (exclusive). Stack grows down from here.
    pub stack_top: u64,
    /// Total stack region size in bytes.
    pub stack_size: u64,
}

impl Default for LoadOptions {
    fn default() -> Self {
        Self {
            page_size: 0x1000,
            setup_linux_stack: false,
            stack_top: 0x8000_0000,
            stack_size: 64 * 1024,
        }
    }
}

#[derive(Clone, Debug)]
pub struct LoadedImage {
    pub entry: u64,
    /// Initial stack pointer (only meaningful if `setup_linux_stack`).
    pub initial_sp: u64,
    /// All symbols from `.symtab` (if present), name -> guest address.
    pub symbols: BTreeMap<String, u64>,
    /// Highest mapped guest address + 1 (useful for picking `brk` base).
    pub program_break: u64,
}

/// Parse `elf_bytes` and map its `PT_LOAD` segments into `mem`.
pub fn load_into(
    elf_bytes: &[u8],
    mem: &mut ContigArena,
    opts: &LoadOptions,
) -> Result<LoadedImage, LoadError> {
    let elf = Elf64::parse(elf_bytes)?;
    let phdrs = elf.program_headers()?;

    let mut highest = 0u64;
    for ph in &phdrs {
        if ph.p_type != PT_LOAD || ph.p_memsz == 0 {
            continue;
        }
        let perm = perm_of(ph.p_flags);
        let page = opts.page_size;
        let seg_start = ph.p_vaddr & !(page - 1);
        let seg_end = round_up(ph.p_vaddr + ph.p_memsz, page);
        let seg_len = (seg_end - seg_start) as usize;

        // Map RW initially so we can populate the segment, then re-protect.
        mem.map(seg_start, seg_len, Perm::RW)
            .map_err(LoadError::Mem)?;

        // Copy file bytes.
        let file_off = ph.p_offset as usize;
        let file_end = file_off
            .checked_add(ph.p_filesz as usize)
            .ok_or(LoadError::SegmentOutOfFile)?;
        if file_end > elf_bytes.len() {
            return Err(LoadError::SegmentOutOfFile);
        }
        let src = &elf_bytes[file_off..file_end];
        mem.write_bytes_unchecked(ph.p_vaddr, src)
            .map_err(LoadError::Mem)?;

        // BSS (p_memsz > p_filesz) is already zero from the arena init.

        // Apply real permissions.
        mem.protect(seg_start, seg_len, perm).map_err(LoadError::Mem)?;

        if seg_end > highest {
            highest = seg_end;
        }
    }

    let mut initial_sp = 0;
    if opts.setup_linux_stack {
        let stack_base = opts.stack_top - opts.stack_size;
        mem.map(stack_base, opts.stack_size as usize, Perm::RW)
            .map_err(LoadError::Mem)?;
        initial_sp = setup_stub_stack(mem, opts.stack_top)?;
    }

    let symbols = elf.symbols()?;

    Ok(LoadedImage {
        entry: elf.e_entry,
        initial_sp,
        symbols,
        program_break: round_up(highest, opts.page_size),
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

fn round_up(v: u64, align: u64) -> u64 {
    (v + align - 1) & !(align - 1)
}

/// Minimal Linux-style stack: argc=1, argv[0]="program", envp=NULL, auxv=NULL.
/// Real auxv/TLS lands in M1.
fn setup_stub_stack(mem: &mut ContigArena, stack_top: u64) -> Result<u64, LoadError> {
    let progname = b"program\0";
    // Place the string at the very top.
    let str_addr = (stack_top - progname.len() as u64) & !0xfu64;
    mem.write_bytes_unchecked(str_addr, progname)
        .map_err(LoadError::Mem)?;

    // Stack layout (top -> bottom, 8-byte slots):
    //   string area (already written)
    //   ... pad to 16 ...
    //   auxv terminator: 0, 0
    //   envp terminator: 0
    //   argv[0] = str_addr
    //   argv terminator: 0
    //   argc = 1
    // sp points at argc.
    let slots: [u64; 6] = [
        1,           // argc
        str_addr,    // argv[0]
        0,           // argv[1] = NULL
        0,           // envp[0] = NULL
        0,           // auxv key terminator
        0,           // auxv val terminator
    ];
    let area_bytes = (slots.len() * 8) as u64;
    let sp = (str_addr - area_bytes) & !0xfu64;

    for (i, val) in slots.iter().enumerate() {
        let a = sp + (i as u64) * 8;
        mem.write_bytes_unchecked(a, &val.to_le_bytes())
            .map_err(LoadError::Mem)?;
    }
    Ok(sp)
}

#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    #[error(transparent)]
    Elf(#[from] ElfError),
    #[error("memory: {0:?}")]
    Mem(risky_core::MemFault),
    #[error("segment offset/filesz outside file")]
    SegmentOutOfFile,
}
