//! Map an ELF64 RISC-V program into a [`ContigArena`].

use crate::parse::{Elf64, ElfError, PF_R, PF_W, PF_X, PT_LOAD, PT_PHDR, PT_TLS};
use risky_core::{LoaderMemory, Perm};
use std::collections::BTreeMap;

#[derive(Clone, Debug)]
pub struct LoadOptions {
    pub page_size: u64,
    /// If `true`, set up a Linux-like stack with argv/envp/auxv at the top
    /// of the configured stack region.
    pub setup_linux_stack: bool,
    pub stack_top: u64,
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

/// RV64I + M + A + C (no F/D yet).
pub const HWCAP_IMAC: u64 = (1 << 0) | (1 << 2) | (1 << 8) | (1 << 12);
pub const HWCAP_IMAFDC: u64 =
    (1 << 0) | (1 << 2) | (1 << 3) | (1 << 5) | (1 << 8) | (1 << 12);

#[derive(Clone, Debug)]
pub struct LoadedImage {
    pub entry: u64,
    /// Initial stack pointer. Meaningful when `setup_linux_stack` is true.
    pub initial_sp: u64,
    /// Initial value of `tp` (x4). 0 if no TLS.
    pub initial_tp: u64,
    pub symbols: BTreeMap<String, u64>,
    pub program_break: u64,
}

pub fn load_into<M: LoaderMemory>(
    elf_bytes: &[u8],
    mem: &mut M,
    opts: &LoadOptions,
) -> Result<LoadedImage, LoadError> {
    let elf = Elf64::parse(elf_bytes)?;
    let phdrs = elf.program_headers()?;

    // ---- Coalesce overlapping PT_LOAD page ranges; union perms.
    let page = opts.page_size;
    let mut ranges: Vec<(u64, u64, Perm)> = Vec::new();
    for ph in &phdrs {
        if ph.p_type != PT_LOAD || ph.p_memsz == 0 {
            continue;
        }
        let perm = perm_of(ph.p_flags);
        let seg_start = ph.p_vaddr & !(page - 1);
        let seg_end = round_up(ph.p_vaddr + ph.p_memsz, page);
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
        let len = (end - start) as usize;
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
        let tls_size = round_up(tls_ph.p_memsz, 16); // 16-byte align
        let tls_region_start = highest;
        let tls_region_end = round_up(tls_region_start + tls_size, page);
        let tls_len = (tls_region_end - tls_region_start) as usize;
        mem.map(tls_region_start, tls_len, Perm::RW).map_err(LoadError::Mem)?;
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
    let program_break = round_up(tls_top, page);

    // ---- Stack: argv / envp / auxv setup.
    let mut initial_sp = 0;
    if opts.setup_linux_stack {
        let stack_base = opts.stack_top - opts.stack_size;
        mem.map(stack_base, opts.stack_size as usize, Perm::RW)
            .map_err(LoadError::Mem)?;
        initial_sp = setup_linux_stack(mem, opts, &elf, initial_tp)?;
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
    if p_flags & PF_R != 0 { bits |= Perm::R.0; }
    if p_flags & PF_W != 0 { bits |= Perm::W.0; }
    if p_flags & PF_X != 0 { bits |= Perm::X.0; }
    Perm(bits)
}

fn round_up(v: u64, align: u64) -> u64 {
    (v + align - 1) & !(align - 1)
}

// Linux auxv keys we provide.
const AT_NULL: u64 = 0;
const AT_PHDR: u64 = 3;
const AT_PHENT: u64 = 4;
const AT_PHNUM: u64 = 5;
const AT_PAGESZ: u64 = 6;
const AT_BASE: u64 = 7;
const AT_FLAGS: u64 = 8;
const AT_ENTRY: u64 = 9;
const AT_UID: u64 = 11;
const AT_EUID: u64 = 12;
const AT_GID: u64 = 13;
const AT_EGID: u64 = 14;
const AT_PLATFORM: u64 = 15;
const AT_HWCAP: u64 = 16;
const AT_SECURE: u64 = 23;
const AT_RANDOM: u64 = 25;
const AT_HWCAP2: u64 = 26;
const AT_EXECFN: u64 = 31;

fn phdr_vaddr(elf: &Elf64<'_>, phdrs: &[crate::parse::ProgramHeader]) -> u64 {
    // 1. If a PT_PHDR exists, use its vaddr.
    if let Some(ph) = phdrs.iter().find(|p| p.p_type == PT_PHDR) {
        return ph.p_vaddr;
    }
    // 2. Otherwise compute from the first PT_LOAD whose file range covers
    //    e_phoff: vaddr = first_load.vaddr - first_load.offset + e_phoff.
    for ph in phdrs {
        if ph.p_type == PT_LOAD
            && ph.p_offset <= elf.e_phoff
            && elf.e_phoff < ph.p_offset + ph.p_filesz
        {
            return ph.p_vaddr - ph.p_offset + elf.e_phoff;
        }
    }
    0
}

fn setup_linux_stack<M: LoaderMemory>(
    mem: &mut M,
    opts: &LoadOptions,
    elf: &Elf64<'_>,
    _initial_tp: u64,
) -> Result<u64, LoadError> {
    let stack_top = opts.stack_top;
    let phdrs = elf.program_headers()?;
    let at_phdr = phdr_vaddr(elf, &phdrs);

    // Strings + AT_RANDOM bytes live at the highest addresses. We bump a
    // pointer down as we write, then place the argc/argv/envp/auxv table
    // below those.
    let mut str_top = stack_top & !0xfu64;

    // Place AT_RANDOM (16 bytes) first.
    str_top -= 16;
    let at_random = str_top;
    for i in 0..16 {
        mem.write_bytes_unchecked(at_random + i, &[0u8])
            .map_err(LoadError::Mem)?;
    }

    // Platform string.
    let platform_addr = push_cstr(mem, &mut str_top, b"riscv64")?;

    // envp strings.
    let mut envp_addrs = Vec::with_capacity(opts.envp.len());
    for env in opts.envp.iter().rev() {
        let a = push_cstr(mem, &mut str_top, env)?;
        envp_addrs.push(a);
    }
    envp_addrs.reverse();

    // argv strings.
    let mut argv_addrs = Vec::with_capacity(opts.argv.len());
    for arg in opts.argv.iter().rev() {
        let a = push_cstr(mem, &mut str_top, arg)?;
        argv_addrs.push(a);
    }
    argv_addrs.reverse();
    let execfn = *argv_addrs.first().unwrap_or(&platform_addr);

    // Round down for the integer/pointer area to 16 bytes.
    str_top &= !0xfu64;

    // Auxv (key, val) pairs.
    let auxv: &[(u64, u64)] = &[
        (AT_PHDR, at_phdr),
        (AT_PHENT, u64::from(elf.e_phentsize)),
        (AT_PHNUM, u64::from(elf.e_phnum)),
        (AT_PAGESZ, opts.page_size),
        (AT_BASE, 0),
        (AT_FLAGS, 0),
        (AT_ENTRY, elf.e_entry),
        (AT_UID, 1000),
        (AT_EUID, 1000),
        (AT_GID, 1000),
        (AT_EGID, 1000),
        (AT_PLATFORM, platform_addr),
        (AT_HWCAP, opts.hwcap),
        (AT_HWCAP2, 0),
        (AT_SECURE, 0),
        (AT_RANDOM, at_random),
        (AT_EXECFN, execfn),
        (AT_NULL, 0),
    ];

    // Compute total slots: argc(1) + argv+NULL + envp+NULL + auxv*2
    let argc_slots = 1;
    let argv_slots = opts.argv.len() + 1;
    let envp_slots = opts.envp.len() + 1;
    let auxv_slots = auxv.len() * 2;
    let total_slots = argc_slots + argv_slots + envp_slots + auxv_slots;
    let area_bytes = (total_slots * 8) as u64;
    let mut sp = (str_top - area_bytes) & !0xfu64;
    let base_sp = sp;

    // argc
    write_u64(mem, sp, opts.argv.len() as u64)?;
    sp += 8;
    // argv
    for &addr in &argv_addrs {
        write_u64(mem, sp, addr)?;
        sp += 8;
    }
    write_u64(mem, sp, 0)?;
    sp += 8;
    // envp
    for &addr in &envp_addrs {
        write_u64(mem, sp, addr)?;
        sp += 8;
    }
    write_u64(mem, sp, 0)?;
    sp += 8;
    // auxv
    for (k, v) in auxv {
        write_u64(mem, sp, *k)?;
        sp += 8;
        write_u64(mem, sp, *v)?;
        sp += 8;
    }

    Ok(base_sp)
}

fn push_cstr<M: LoaderMemory>(mem: &mut M, top: &mut u64, s: &[u8]) -> Result<u64, LoadError> {
    *top -= (s.len() + 1) as u64;
    let addr = *top;
    mem.write_bytes_unchecked(addr, s).map_err(LoadError::Mem)?;
    mem.write_bytes_unchecked(addr + s.len() as u64, &[0u8])
        .map_err(LoadError::Mem)?;
    Ok(addr)
}

fn write_u64<M: LoaderMemory>(mem: &mut M, addr: u64, v: u64) -> Result<(), LoadError> {
    mem.write_bytes_unchecked(addr, &v.to_le_bytes())
        .map_err(LoadError::Mem)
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
