//! ELF loading and optional process layout, independent of execution engines.
use super::{Module, RunMode, RuntimeConfig, RuntimeError};
use risky_core::{LoaderMemory, Perm};
use risky_elf::{LoadOptions, LoadedImage, load_into};

/// Guest heap, mmap, and stack layout computed at construction.
///
/// With `linux_stack`, the free space between the page-aligned program break
/// and `stack_base` is mapped RW: the first quarter is the `brk` heap and the
/// rest is the mmap region, which `LinuxLike` allocates downward from
/// `mmap_top`. Without `linux_stack`, `program_break == brk_max` and every
/// other field is 0, so `brk` cannot grow and `mmap`/`host_alloc` fail.
#[derive(Clone, Copy, Debug)]
pub struct HeapLayout {
    /// Initial program break. Page-aligned with `linux_stack`; otherwise
    /// the loader's unaligned end of the highest segment.
    pub program_break: u64,
    /// Upper bound for `brk` growth.
    pub brk_max: u64,
    /// Lowest address of the mmap region (equal to `brk_max`).
    pub mmap_floor: u64,
    /// Highest address of the mmap region; allocations are carved
    /// downward from here.
    pub mmap_top: u64,
    /// Lowest address of the stack region (`stack_top - stack_size`).
    pub stack_base: u64,
    /// Top of the stack region. The initial `sp` set by the loader is
    /// below this, after argv, envp, and auxv.
    pub stack_top: u64,
}

pub(super) fn validate(cfg: &RuntimeConfig) -> Result<(), RuntimeError> {
    let end = cfg
        .mem_base
        .checked_add(cfg.mem_size as u64)
        .ok_or(RuntimeError::InvalidLayout)?;
    if cfg.linux_stack {
        if !cfg!(feature = "linux") {
            return Err(RuntimeError::Load(risky_elf::LoadError::LinuxDisabled));
        }
        if cfg.stack_top > end {
            return Err(RuntimeError::StackOutOfRange {
                stack_top: cfg.stack_top,
                arena_end: end,
            });
        }
        let base = cfg
            .stack_top
            .checked_sub(cfg.stack_size)
            .ok_or(RuntimeError::InvalidLayout)?;
        if base < cfg.mem_base {
            return Err(RuntimeError::InvalidLayout);
        }
    }
    Ok(())
}

pub(super) fn load_memory<M: LoaderMemory>(
    module: &Module,
    cfg: &RuntimeConfig,
    mem: &mut M,
    at_random: [u8; 16],
) -> Result<(LoadedImage, HeapLayout), RuntimeError> {
    let opts = LoadOptions {
        page_size: module.page_size,
        setup_linux_stack: cfg.linux_stack,
        stack_top: cfg.stack_top,
        stack_size: cfg.stack_size,
        argv: cfg.argv.clone(),
        envp: cfg.envp.clone(),
        hwcap: cfg.hwcap,
        // riscv-tests' physical-memory environment assumes flat RWX memory
        // (tests copy code into data pages and store into text).
        uniform_permissions: matches!(cfg.mode, RunMode::TestRunner { .. }).then_some(Perm::RWX),
        at_random,
    };
    let loaded = load_into(&module.bytes, mem, &opts)?;

    // Lay out heap + mmap between .bss and the stack. Pre-map as RW.
    let layout = if cfg.linux_stack {
        let page = 0x1000u64;
        let program_break = (loaded.program_break + page - 1) & !(page - 1);
        let stack_base = cfg.stack_top - cfg.stack_size;
        let free = stack_base.saturating_sub(program_break);
        // Split: first 1/4 for brk heap, remainder for mmap.
        let brk_extent = (free / 4) & !(page - 1);
        let brk_max = program_break + brk_extent;
        let mmap_floor = brk_max;
        let mmap_top = stack_base & !(page - 1);
        if program_break < stack_base {
            // One big RW mapping for [program_break, stack_base).
            let len = (stack_base - program_break) as usize;
            if len > 0 {
                mem.map(program_break, len, Perm::RW)
                    .map_err(RuntimeError::Mem)?;
            }
        }
        HeapLayout {
            program_break,
            brk_max,
            mmap_floor,
            mmap_top,
            stack_base,
            stack_top: cfg.stack_top,
        }
    } else {
        HeapLayout {
            program_break: loaded.program_break,
            brk_max: loaded.program_break,
            mmap_floor: 0,
            mmap_top: 0,
            stack_base: 0,
            stack_top: 0,
        }
    };

    Ok((loaded, layout))
}
