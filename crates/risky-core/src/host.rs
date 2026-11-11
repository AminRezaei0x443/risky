//! Host-call ABI. No Linux implementation or ambient host access.

use crate::{Cpu64, GuestMemory};

/// Host-side allocation failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AllocError {
    /// Guest mmap region is full (or otherwise refused the allocation).
    OutOfMemory,
    /// Handler doesn't implement host-driven allocation. The
    /// [`SyscallHandler`] default returns this; concrete handlers like
    /// a Linux adapter override to do real mmap-backed allocation.
    Unsupported,
    /// Allocation denied by the runtime's capability mediator. The
    /// embedder hasn't granted the required `Cap::Mem`.
    Denied,
}

impl core::fmt::Display for AllocError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            AllocError::OutOfMemory => write!(f, "guest mmap region is full"),
            AllocError::Unsupported => write!(f, "handler does not support host_alloc"),
            AllocError::Denied => write!(f, "denied by capability mediator"),
        }
    }
}

impl core::error::Error for AllocError {}

/// Outcome of a syscall invocation.
#[derive(Clone, Debug)]
pub enum SyscallOutcome {
    /// Syscall completed; return value already placed in `a0`; resume.
    Continue,
    /// Guest asked to exit.
    Exit(i32),
}

pub struct SyscallContext<'a> {
    pub cpu: &'a mut Cpu64,
    pub mem: &'a mut dyn GuestMemory,
    pub nr: u64,
    pub args: [u64; 6],
}

pub trait SyscallHandler {
    fn dispatch(&mut self, ctx: SyscallContext<'_>) -> SyscallOutcome;

    /// Host-driven anonymous allocation in guest memory. Used by
    /// `Runtime::typed_call` to stage buffer arguments (`&[u8]`,
    /// `&str`) without requiring the guest to export an allocator.
    ///
    /// Default returns [`AllocError::Unsupported`] — custom handlers
    /// without an mmap-equivalent inherit this and reject buffer args
    /// at typed_call time. a Linux adapter overrides to carve from the
    /// guest's mmap region.
    fn host_alloc(&mut self, _len: u64) -> Result<u64, AllocError> {
        Err(AllocError::Unsupported)
    }

    /// Release an allocation previously returned by
    /// [`host_alloc`](Self::host_alloc). Default is a no-op.
    fn host_free(&mut self, _addr: u64, _len: u64) {}

    /// Configure the guest heap/mmap layout computed by the loader.
    /// Called once at instantiate so a handler that services `brk`/`mmap`
    /// (like a Linux adapter) knows the region bounds. Default is a no-op
    /// for handlers that don't manage guest memory.
    ///
    /// **M25.1 fix:** previously only `Runtime::instantiate` (the
    /// LinuxLike-default path) configured this; `instantiate_with` (a
    /// custom handler, e.g. `LinuxLike::with_vfs`) left `mmap_top = 0`,
    /// so guest `mmap` returned `-4096`. Routing through the trait fixes
    /// every construction path.
    fn configure_layout(
        &mut self,
        _brk_base: u64,
        _brk_max: u64,
        _mmap_floor: u64,
        _mmap_top: u64,
    ) {
    }
}

/// Deny everything. Useful for sandbox-only profiles.
#[derive(Default, Debug)]
pub struct Deny;

impl SyscallHandler for Deny {
    fn dispatch(&mut self, ctx: SyscallContext<'_>) -> SyscallOutcome {
        ctx.cpu.set_x(10, (-1i64) as u64);
        SyscallOutcome::Continue
    }
}

/// Extract syscall number from `a7` and args from `a0..a5`.
pub fn extract_args(cpu: &Cpu64) -> (u64, [u64; 6]) {
    let nr = cpu.x(17);
    let args = [
        cpu.x(10),
        cpu.x(11),
        cpu.x(12),
        cpu.x(13),
        cpu.x(14),
        cpu.x(15),
    ];
    (nr, args)
}
