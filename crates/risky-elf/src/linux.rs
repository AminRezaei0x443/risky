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

    // Check that everything fits in the stack mapping before writing.
    let needed = initial_stack_bytes(opts, AUXV_ENTRIES);
    let available = opts.stack_size.min(stack_top & !0xf);
    if needed.is_none_or(|n| n > available) {
        return Err(LoadError::StackTooSmall {
            needed: needed.unwrap_or(u64::MAX),
            available,
        });
    }

    // Strings + AT_RANDOM bytes live at the highest addresses. We bump a
    // pointer down as we write, then place the argc/argv/envp/auxv table
    // below those.
    let mut str_top = stack_top & !0xfu64;

    // Place AT_RANDOM (16 bytes) first.
    str_top -= 16;
    let at_random = str_top;
    mem.write_bytes_unchecked(at_random, &opts.at_random)
        .map_err(LoadError::Mem)?;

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

    debug_assert_eq!(auxv.len(), AUXV_ENTRIES);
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

/// Number of (key, value) pairs in the auxiliary vector, including `AT_NULL`.
const AUXV_ENTRIES: usize = 18;

/// Bytes from `stack_top` rounded down to 16 to the initial `sp`, computed
/// the same way [`setup_linux_stack`] lays them out, or `None` on overflow.
fn initial_stack_bytes(opts: &LoadOptions, auxv_entries: usize) -> Option<u64> {
    let strings = opts
        .envp
        .iter()
        .chain(&opts.argv)
        .try_fold(16 + 8u64, |acc, s| acc.checked_add(s.len() as u64)?.checked_add(1))?; // AT_RANDOM, "riscv64\0"
    let strings = strings.checked_next_multiple_of(16)?;
    let slots = 1 + (opts.argv.len() as u64 + 1) + (opts.envp.len() as u64 + 1) + 2 * auxv_entries as u64;
    let table = slots.checked_mul(8)?.checked_next_multiple_of(16)?;
    strings.checked_add(table)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::load::load_into;
    use risky_memory::ContigArena;

    const TOP: u64 = 0x10_0000;

    /// A static ELF with one empty `PT_LOAD` segment at 0x1000.
    fn elf() -> Vec<u8> {
        let mut o = vec![0u8; 0x78];
        o[0..4].copy_from_slice(b"\x7fELF");
        o[4] = 2;
        o[5] = 1;
        o[6] = 1;
        o[0x10] = 2;
        o[0x12] = 243;
        o[0x14] = 1;
        o[0x18..0x20].copy_from_slice(&0x1000u64.to_le_bytes());
        o[0x20] = 0x40;
        o[0x34] = 64;
        o[0x36] = 56;
        o[0x38] = 1;
        o[0x40] = 1; // PT_LOAD
        o[0x44] = 5;
        o[0x50..0x58].copy_from_slice(&0x1000u64.to_le_bytes());
        o[0x58..0x60].copy_from_slice(&0x1000u64.to_le_bytes());
        o[0x68..0x70].copy_from_slice(&0x1000u64.to_le_bytes()); // p_memsz
        o
    }

    fn opts(argv: &[&[u8]], envp: &[&[u8]], stack_size: u64) -> LoadOptions {
        LoadOptions {
            setup_linux_stack: true,
            stack_top: TOP,
            stack_size,
            argv: argv.iter().map(|a| a.to_vec()).collect(),
            envp: envp.iter().map(|e| e.to_vec()).collect(),
            ..LoadOptions::default()
        }
    }

    /// The precomputed size is exactly what the layout uses, so a stack of
    /// that size fits with `sp` at its base, and one 16 bytes smaller does
    /// not and writes nothing.
    #[test]
    fn initial_stack_size_is_exact() {
        let long = vec![b'x'; 1000];
        const E: &[u8] = b"";
        type Strings<'a> = &'a [&'a [u8]];
        let (nine, three): (Strings, Strings) = (&[E; 9], &[E; 3]);
        let cases: [(Strings, Strings); 5] = [
            (&[], &[]),
            (&[b"prog"], &[]),
            (&[b"prog", b"-v", b"file.txt"], &[b"A=1", b"PATH=/bin"]),
            (&[&long, b"a"], &[&long[..37]]),
            (nine, three),
        ];
        for (argv, envp) in cases {
            let needed = initial_stack_bytes(&opts(argv, envp, 0), AUXV_ENTRIES).unwrap();
            let mut mem = ContigArena::new(0, TOP as usize);
            let image = load_into(&elf(), &mut mem, &opts(argv, envp, needed)).unwrap();
            assert_eq!(image.initial_sp, TOP - needed, "{argv:?} {envp:?}");

            let mut mem = ContigArena::new(0, TOP as usize);
            let err = load_into(&elf(), &mut mem, &opts(argv, envp, needed - 16)).unwrap_err();
            assert!(matches!(err, LoadError::StackTooSmall { needed: n, available } if n == needed && available == needed - 16));
            let stack = mem.read_bytes_unchecked(TOP - needed, needed as usize).unwrap();
            assert!(stack.iter().all(|&b| b == 0), "nothing written");
        }
    }

    #[test]
    fn huge_argument_counts_do_not_overflow() {
        let o = LoadOptions { argv: vec![Vec::new(); 1 << 20], ..opts(&[], &[], 1 << 16) };
        let mut mem = ContigArena::new(0, TOP as usize);
        assert!(matches!(load_into(&elf(), &mut mem, &o), Err(LoadError::StackTooSmall { .. })));
    }
}
