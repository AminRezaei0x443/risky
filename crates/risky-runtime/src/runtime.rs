//! Mutable instance state and the M0 run loop.

use crate::module::Module;
use risky_core::{Cpu64, ExitReason, GuestMemory, StepOutcome, Trap, step};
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
    /// Maximum instructions to retire before yielding `LimitReached`.
    pub instruction_limit: u64,
    /// Stack region. Used only when `linux_stack` is true.
    pub stack_top: u64,
    pub stack_size: u64,
    /// Build a Linux-like initial stack with argv/envp/auxv.
    pub linux_stack: bool,
    pub mode: RunMode,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        let mem_size = 64 * 1024 * 1024;
        Self {
            mem_base: 0,
            mem_size,
            instruction_limit: 1_000_000_000,
            // Stack at top of the arena. Linker scripts typically place
            // .text at low addresses; programs run upward, stack grows down.
            stack_top: mem_size as u64,
            stack_size: 256 * 1024,
            linux_stack: true,
            mode: RunMode::Userspace,
        }
    }
}

pub struct Runtime<H: SyscallHandler = LinuxLike> {
    cpu: Cpu64,
    mem: ContigArena,
    syscalls: H,
    cfg: RuntimeConfig,
    tohost_addr: Option<u64>,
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
        };
        let loaded = load_into(&module.bytes, &mut mem, &opts)?;

        let mut cpu = Cpu64::new();
        cpu.pc = if module.entry != 0 { module.entry } else { loaded.entry };
        if cfg.linux_stack {
            cpu.set_x(2, loaded.initial_sp); // sp = x2
        }

        let tohost_addr = match cfg.mode {
            RunMode::TestRunner { tohost_addr } => Some(tohost_addr),
            RunMode::Userspace => None,
        };

        Ok(Self { cpu, mem, syscalls, cfg, tohost_addr })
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

    /// Run until exit, trap, limit, or test signal.
    pub fn run(&mut self) -> RunOutcome {
        let limit = self.cfg.instruction_limit;
        let mut retired: u64 = 0;
        loop {
            if retired >= limit {
                return RunOutcome::LimitReached("instruction_limit");
            }
            match step(&mut self.cpu, &mut self.mem) {
                StepOutcome::Ok => {
                    retired += 1;
                    if let Some(addr) = self.tohost_addr {
                        if let Ok(v) = self.mem.read_u64(addr) {
                            if v != 0 {
                                return RunOutcome::TestSignal { raw: v };
                            }
                        }
                    }
                }
                StepOutcome::Trapped(Trap::EnvCall { .. }) => {
                    let (nr, args) = extract_args(&self.cpu);
                    let ctx = SyscallContext {
                        cpu: &mut self.cpu,
                        mem: &mut self.mem,
                        nr,
                        args,
                    };
                    match self.syscalls.dispatch(ctx) {
                        SyscallOutcome::Continue => {
                            // Advance past the ECALL.
                            self.cpu.pc = self.cpu.pc.wrapping_add(4);
                            retired += 1;
                        }
                        SyscallOutcome::Exit(code) => return RunOutcome::Exited(code),
                    }
                }
                StepOutcome::Trapped(t) => return RunOutcome::Trapped(t),
            }
        }
    }
}

impl Runtime<LinuxLike> {
    /// Default instantiation with the LinuxLike handler.
    pub fn instantiate(module: &Module, cfg: RuntimeConfig) -> Result<Self, RuntimeError> {
        Self::instantiate_with(module, cfg, LinuxLike)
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
