//! Mutable instance state and the M0 run loop.

use crate::limits::{LimitState, Limits};
use crate::module::Module;
use risky_core::{Cpu64, ExitReason, GuestMemory, Perm, Predecoded, StepOutcome, Trap, step, step_with_instr};
use std::sync::Arc;
use risky_elf::{LoadOptions, load_into};
use risky_memory::ContigArena;
use risky_syscall::{LinuxLike, SyscallContext, SyscallHandler, SyscallOutcome, extract_args};
use thiserror::Error;

/// How the run loop terminates.
#[derive(Clone, Debug)]
pub enum RunOutcome {
    Exited(i32),
    Trapped(Trap),
    LimitReached(&'static str),
    /// Set only when running in test-runner mode: guest signalled via
    /// `tohost` magic memory location. Payload 1 = pass; otherwise the
    /// `(code >> 1)` failcode (where the spec encodes `(n << 1) | 1`).
    TestSignal { raw: u64 },
}

#[derive(Clone, Debug)]
pub enum RunMode {
    /// Linux-style userspace: ECALL goes to the syscall handler.
    Userspace,
    /// riscv-tests style: poll `tohost_addr` after each step; exit on non-zero.
    TestRunner { tohost_addr: u64 },
}

#[derive(Clone, Debug)]
pub struct RuntimeConfig {
    /// Total guest memory window. `[mem_base, mem_base + mem_size)`.
    pub mem_base: u64,
    pub mem_size: usize,
    /// Resource limits (instruction count, syscall count, output bytes,
    /// wall deadline, cancellation token).
    pub limits: Limits,
    /// Stack region. Used only when `linux_stack` is true.
    pub stack_top: u64,
    pub stack_size: u64,
    /// Build a Linux-like initial stack with argv/envp/auxv.
    pub linux_stack: bool,
    /// argv passed to the guest. Default: `["program"]`.
    pub argv: Vec<Vec<u8>>,
    /// envp passed to the guest as `KEY=VAL` byte strings.
    pub envp: Vec<Vec<u8>>,
    /// HWCAP bits advertised via AT_HWCAP. Default: RV64IMAC.
    pub hwcap: u64,
    pub mode: RunMode,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        let mem_size = 64 * 1024 * 1024;
        Self {
            mem_base: 0,
            mem_size,
            limits: Limits::default(),
            // Stack at top of the arena. Linker scripts typically place
            // .text at low addresses; programs run upward, stack grows down.
            stack_top: mem_size as u64,
            stack_size: 256 * 1024,
            linux_stack: true,
            argv: vec![b"program".to_vec()],
            envp: Vec::new(),
            hwcap: risky_elf::HWCAP_IMAC,
            mode: RunMode::Userspace,
        }
    }
}

pub struct Runtime<H: SyscallHandler = LinuxLike> {
    cpu: Cpu64,
    mem: ContigArena,
    pub syscalls: H,
    cfg: RuntimeConfig,
    tohost_addr: Option<u64>,
    /// Heap region layout for the LinuxLike handler. Computed once at load.
    pub layout: HeapLayout,
    /// Shared predecoded ops; cloned cheaply (Arc) per instance.
    predecoded: Arc<Predecoded>,
}

/// Where the heap, mmap region, and stack live in the arena.
#[derive(Clone, Copy, Debug)]
pub struct HeapLayout {
    pub program_break: u64,
    pub brk_max: u64,
    pub mmap_floor: u64,
    pub mmap_top: u64,
    pub stack_base: u64,
    pub stack_top: u64,
}

#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error("memory: {0:?}")]
    Mem(risky_core::MemFault),
    #[error("load: {0}")]
    Load(#[from] risky_elf::LoadError),
    #[error("stack top {stack_top:#x} above arena end {arena_end:#x}")]
    StackOutOfRange { stack_top: u64, arena_end: u64 },
}

impl<H: SyscallHandler> Runtime<H> {
    /// Instantiate a runtime from a parsed module, with a custom syscall handler.
    pub fn instantiate_with(
        module: &Module,
        cfg: RuntimeConfig,
        syscalls: H,
    ) -> Result<Self, RuntimeError> {
        let arena_end = cfg.mem_base + cfg.mem_size as u64;
        if cfg.linux_stack && cfg.stack_top > arena_end {
            return Err(RuntimeError::StackOutOfRange {
                stack_top: cfg.stack_top,
                arena_end,
            });
        }
        let mut mem = ContigArena::new(cfg.mem_base, cfg.mem_size);
        let opts = LoadOptions {
            page_size: module.page_size,
            setup_linux_stack: cfg.linux_stack,
            stack_top: cfg.stack_top,
            stack_size: cfg.stack_size,
            argv: cfg.argv.clone(),
            envp: cfg.envp.clone(),
            hwcap: cfg.hwcap,
        };
        let loaded = load_into(&module.bytes, &mut mem, &opts)?;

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
                    mem.map(program_break, len, Perm::RW).map_err(RuntimeError::Mem)?;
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

        let mut cpu = Cpu64::new();
        cpu.pc = if module.entry != 0 { module.entry } else { loaded.entry };
        if cfg.linux_stack {
            cpu.set_x(2, loaded.initial_sp); // sp = x2
        }
        if loaded.initial_tp != 0 {
            cpu.set_x(4, loaded.initial_tp); // tp = x4
        }

        let tohost_addr = match cfg.mode {
            RunMode::TestRunner { tohost_addr } => Some(tohost_addr),
            RunMode::Userspace => None,
        };

        Ok(Self {
            cpu,
            mem,
            syscalls,
            cfg,
            tohost_addr,
            layout,
            predecoded: module.predecoded.clone(),
        })
    }

    pub fn cpu(&self) -> &Cpu64 {
        &self.cpu
    }

    pub fn cpu_mut(&mut self) -> &mut Cpu64 {
        &mut self.cpu
    }

    pub fn mem(&mut self) -> &mut ContigArena {
        &mut self.mem
    }

    /// Run using the predecoded fast interpreter.
    ///
    /// Semantics are identical to [`run`]; the only difference is the
    /// hot-path uses pre-decoded `Instr` slots and amortizes the limit /
    /// `tohost` checks across batches of `BATCH` retired instructions.
    /// Falls back to per-instruction `step_fast` (and ultimately `step`)
    /// when PC enters a non-predecoded region.
    pub fn run_fast(&mut self) -> RunOutcome {
        // Batch size for amortizing the outer-loop limit + tohost checks.
        // Tradeoff: larger = less overhead but coarser limit precision.
        // 256 retired insts is well below any realistic per-step deadline
        // budget (~µs at MIPS rates) and adds <1% overhead to small loops.
        const BATCH: u64 = 256;

        let mut state = LimitState::new();
        let pre = self.predecoded.clone();
        let has_tohost = self.tohost_addr.is_some();
        loop {
            if let Some(name) = state.check(&self.cfg.limits) {
                self.cpu.instret = state.retired;
                return RunOutcome::LimitReached(name);
            }
            if has_tohost
                && let Some(addr) = self.tohost_addr
                && let Ok(v) = self.mem.read_u64(addr)
                && v != 0
            {
                self.cpu.instret = state.retired;
                return RunOutcome::TestSignal { raw: v };
            }

            // Inner batch: run up to BATCH instructions without rechecking
            // limits or tohost.
            let batch_end = state.retired + BATCH;
            let outcome = loop {
                if state.retired >= batch_end {
                    break StepOutcome::Ok;
                }
                let pc = self.cpu.pc;
                let (outcome, retired) = if let Some(slot) = pre.slot(pc) {
                    // Fused slots (length == 8) represent two original
                    // RISC-V instructions; count both for instret/limit
                    // accounting so the count matches the reference interp.
                    let n = if slot.length == 8 { 2 } else { 1 };
                    let r = step_with_instr(&mut self.cpu, &mut self.mem, pc, slot.instr, u64::from(slot.length));
                    (r, n)
                } else {
                    (step(&mut self.cpu, &mut self.mem), 1)
                };
                match outcome {
                    StepOutcome::Ok => state.retired += retired,
                    other => break other,
                }
            };

            match outcome {
                StepOutcome::Ok => {} // batch exhausted, loop
                StepOutcome::Trapped(Trap::EnvCall { pc: epc }) => {
                    self.cpu.reservation = None;
                    match self.cfg.mode {
                        RunMode::TestRunner { .. } => {
                            self.cpu.write_csr(0x341, epc);
                            self.cpu.write_csr(0x342, 11);
                            self.cpu.write_csr(0x343, 0);
                            let mtvec = self.cpu.read_csr(0x305);
                            self.cpu.pc = mtvec & !0x3u64;
                            state.retired += 1;
                        }
                        RunMode::Userspace => {
                            state.syscalls += 1;
                            let (nr, args) = extract_args(&self.cpu);
                            let ctx = SyscallContext {
                                cpu: &mut self.cpu,
                                mem: &mut self.mem,
                                nr,
                                args,
                            };
                            match self.syscalls.dispatch(ctx) {
                                SyscallOutcome::Continue => {
                                    self.cpu.pc = self.cpu.pc.wrapping_add(4);
                                    state.retired += 1;
                                }
                                SyscallOutcome::Exit(code) => {
                                    self.cpu.instret = state.retired;
                                    return RunOutcome::Exited(code);
                                }
                            }
                        }
                    }
                }
                StepOutcome::Trapped(t) => {
                    self.cpu.instret = state.retired;
                    return RunOutcome::Trapped(t);
                }
            }
        }
    }

    /// Run until exit, trap, limit, or test signal.
    pub fn run(&mut self) -> RunOutcome {
        let mut state = LimitState::new();
        loop {
            if let Some(name) = state.check(&self.cfg.limits) {
                self.cpu.instret = state.retired;
                return RunOutcome::LimitReached(name);
            }
            match step(&mut self.cpu, &mut self.mem) {
                StepOutcome::Ok => {
                    state.retired += 1;
                    if let Some(addr) = self.tohost_addr
                        && let Ok(v) = self.mem.read_u64(addr)
                        && v != 0
                    {
                        self.cpu.instret = state.retired;
                        return RunOutcome::TestSignal { raw: v };
                    }
                }
                StepOutcome::Trapped(Trap::EnvCall { pc: epc }) => {
                    self.cpu.reservation = None;
                    match self.cfg.mode {
                        RunMode::TestRunner { .. } => {
                            // Bare-metal test convention: vector to mtvec
                            // with mepc/mcause/mtval set, like real M-mode.
                            self.cpu.write_csr(0x341, epc);          // mepc
                            self.cpu.write_csr(0x342, 11);           // mcause = ECALL from M
                            self.cpu.write_csr(0x343, 0);            // mtval
                            let mtvec = self.cpu.read_csr(0x305);
                            // Direct mode: PC = mtvec & ~3. (Vectored mode
                            // would offset by cause * 4 for interrupts.)
                            self.cpu.pc = mtvec & !0x3u64;
                            state.retired += 1;
                        }
                        RunMode::Userspace => {
                            state.syscalls += 1;
                            let (nr, args) = extract_args(&self.cpu);
                            let ctx = SyscallContext {
                                cpu: &mut self.cpu,
                                mem: &mut self.mem,
                                nr,
                                args,
                            };
                            match self.syscalls.dispatch(ctx) {
                                SyscallOutcome::Continue => {
                                    self.cpu.pc = self.cpu.pc.wrapping_add(4);
                                    state.retired += 1;
                                }
                                SyscallOutcome::Exit(code) => {
                                    self.cpu.instret = state.retired;
                                    return RunOutcome::Exited(code);
                                }
                            }
                        }
                    }
                }
                StepOutcome::Trapped(t) => {
                    self.cpu.instret = state.retired;
                    return RunOutcome::Trapped(t);
                }
            }
        }
    }
}

impl Runtime<LinuxLike> {
    /// Default instantiation with the LinuxLike handler.
    pub fn instantiate(module: &Module, cfg: RuntimeConfig) -> Result<Self, RuntimeError> {
        let mut rt = Self::instantiate_with(module, cfg, LinuxLike::new())?;
        let l = rt.layout;
        rt.syscalls.configure(l.program_break, l.brk_max, l.mmap_floor, l.mmap_top);
        Ok(rt)
    }
}

impl From<ExitReason> for RunOutcome {
    fn from(value: ExitReason) -> Self {
        match value {
            ExitReason::Exited(c) => RunOutcome::Exited(c),
            ExitReason::Trap(t) => RunOutcome::Trapped(t),
            ExitReason::LimitReached(s) => RunOutcome::LimitReached(s),
            ExitReason::Ebreak => RunOutcome::Trapped(Trap::Breakpoint { pc: 0 }),
            ExitReason::TestSignal { code } => RunOutcome::TestSignal { raw: code as u64 },
        }
    }
}
