//! risky-syscall: SyscallHandler contract + LinuxLike implementation.
//!
//! M0 implements only `exit` / `exit_group`. The full v0 syscall set
//! (read/write/openat/...) lands in M1.

use risky_core::Cpu64;

/// Linux RISC-V syscall numbers we care about in M0.
pub mod nr {
    pub const EXIT: u64 = 93;
    pub const EXIT_GROUP: u64 = 94;
}

/// Outcome of a syscall invocation.
#[derive(Clone, Debug)]
pub enum SyscallOutcome {
    /// Syscall completed; CPU return register is set; resume execution.
    Continue,
    /// Guest asked to exit with the given code.
    Exit(i32),
}

/// What an embedder gets to peek at when handling a syscall. Memory is
/// passed by `&mut dyn` rather than generic so handler implementations stay
/// object-safe.
pub struct SyscallContext<'a> {
    pub cpu: &'a mut Cpu64,
    pub mem: &'a mut dyn risky_core::GuestMemory,
    pub nr: u64,
    pub args: [u64; 6],
}

pub trait SyscallHandler {
    fn dispatch(&mut self, ctx: SyscallContext<'_>) -> SyscallOutcome;
}

/// Linux-like userspace syscall handler. M0 stub: exit only.
#[derive(Default, Debug)]
pub struct LinuxLike;

impl SyscallHandler for LinuxLike {
    fn dispatch(&mut self, ctx: SyscallContext<'_>) -> SyscallOutcome {
        match ctx.nr {
            nr::EXIT | nr::EXIT_GROUP => SyscallOutcome::Exit(ctx.args[0] as i32),
            _ => {
                // Default in M0: signal unknown via negative errno (-ENOSYS = -38).
                ctx.cpu.set_x(10, (-38i64) as u64);
                SyscallOutcome::Continue
            }
        }
    }
}

/// Deny everything. Useful for sandbox-only profiles.
#[derive(Default, Debug)]
pub struct Deny;

impl SyscallHandler for Deny {
    fn dispatch(&mut self, ctx: SyscallContext<'_>) -> SyscallOutcome {
        ctx.cpu.set_x(10, (-1i64) as u64); // -EPERM
        SyscallOutcome::Continue
    }
}

/// Extract the standard 6 syscall arg registers (a0..a5 = x10..x15) and
/// the syscall number (a7 = x17).
pub fn extract_args(cpu: &Cpu64) -> (u64, [u64; 6]) {
    let nr = cpu.x(17);
    let args = [
        cpu.x(10), cpu.x(11), cpu.x(12), cpu.x(13), cpu.x(14), cpu.x(15),
    ];
    (nr, args)
}
