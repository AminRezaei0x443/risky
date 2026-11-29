//! Linux initial process stack: argc, argv, envp, and auxiliary vector.
use crate::load::{LoadError, LoadOptions};
use crate::parse::{Elf64, PT_LOAD, PT_PHDR};
use risky_core::LoaderMemory;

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
            && elf.e_phoff < ph.p_offset.saturating_add(ph.p_filesz)
        {
            // AT_PHDR is a hint for the guest; wrap rather than trust
            // attacker-controlled header arithmetic.
            return ph
                .p_vaddr
                .wrapping_sub(ph.p_offset)
                .wrapping_add(elf.e_phoff);
        }
    }
    0
}

pub(crate) fn setup_linux_stack<M: LoaderMemory>(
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
