//! Contract for servicing guest `ECALL`s.
//!
//! The run loop that drives the interpreter passes each [`Trap::EnvCall`] to
//! a [`SyscallHandler`]. This module defines only the types; it contains no
//! Linux implementation and performs no host I/O.
//!
//! [`Trap::EnvCall`]: crate::Trap::EnvCall

use crate::{Cpu64, GuestMemory};

/// Reason a host-driven allocation ([`SyscallHandler::host_alloc`]) failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AllocError {
    /// The handler's guest allocation region has no room for the request, or
    /// the handler refused it for another reason.
    OutOfMemory,
    /// The handler does not implement host-driven allocation. The default
    /// [`SyscallHandler::host_alloc`] returns this.
    Unsupported,
    /// The embedder's capability policy does not permit the allocation.
    /// `risky-runtime` returns this when `Cap::Mem` is not granted, without
    /// calling the handler.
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

/// Result of [`SyscallHandler::dispatch`].
#[derive(Clone, Debug)]
pub enum SyscallOutcome {
    /// The syscall finished and any return value has been written to the
    /// guest's registers (normally `a0`). The caller advances `pc` past the
    /// `ECALL` and resumes the guest.
    Continue,
    /// The guest asked to exit with this status code. The caller stops
    /// running the guest.
    Exit(i32),
}

/// The state passed to [`SyscallHandler::dispatch`] for one `ECALL`.
pub struct SyscallContext<'a> {
    /// The calling hart. `pc` holds the address of the `ECALL`; the caller,
    /// not the handler, advances it after [`SyscallOutcome::Continue`]
    /// (`risky-runtime` adds 4). The handler writes return values here, for
    /// example `cpu.set_x(10, value)` for `a0`.
    pub cpu: &'a mut Cpu64,
    /// Guest memory, for reading and writing syscall buffers.
    pub mem: &'a mut dyn GuestMemory,
    /// Syscall number, taken from `a7` (`x17`).
    pub nr: u64,
    /// Syscall arguments, taken from `a0`-`a5` (`x10`-`x15`) in order.
    pub args: [u64; 6],
}

/// Services guest `ECALL`s and host-driven allocations for one guest.
pub trait SyscallHandler {
    /// Handle the `ECALL` described by `ctx` and say whether the guest
    /// continues or exits.
    fn dispatch(&mut self, ctx: SyscallContext<'_>) -> SyscallOutcome;

    /// Allocate `len` bytes of guest memory on behalf of the host and return
    /// the guest address of the allocation.
    ///
    /// `risky-runtime` uses this to place buffer arguments (`&[u8]`, `&str`)
    /// for typed calls into guest memory without requiring the guest to export
    /// an allocator. The default implementation returns
    /// [`AllocError::Unsupported`], so handlers that do not override it cannot
    /// receive buffer arguments. `mem` is the guest's memory, so an
    /// implementation can prepare the range (for example, zero it and make
    /// it writable) as it would for a guest allocation.
    fn host_alloc(&mut self, mem: &mut dyn GuestMemory, len: u64) -> Result<u64, AllocError> {
        let _ = (mem, len);
        Err(AllocError::Unsupported)
    }

    /// Release the `len` bytes at `addr` previously returned by
    /// [`host_alloc`](Self::host_alloc). The default implementation does
    /// nothing.
    fn host_free(&mut self, mem: &mut dyn GuestMemory, addr: u64, len: u64) {
        let _ = (mem, addr, len);
    }

    /// The 16 bytes the Linux loader places on the initial stack for
    /// `AT_RANDOM`, which C libraries use to seed stack canaries and pointer
    /// guards. The runtime calls this once, before loading the program. The
    /// default implementation returns zeros.
    fn at_random(&mut self) -> [u8; 16] {
        [0; 16]
    }

    /// Receive the guest memory layout computed by the loader: the initial
    /// program break `brk_base`, the highest allowed program break `brk_max`,
    /// and the bounds `mmap_floor` and `mmap_top` of the region reserved for
    /// `mmap`. `risky-runtime` calls this once while constructing a runtime,
    /// before the guest runs, so that a handler servicing `brk` and `mmap`
    /// knows where those regions are. The default implementation does
    /// nothing.
    fn configure_layout(
        &mut self,
        _brk_base: u64,
        _brk_max: u64,
        _mmap_floor: u64,
        _mmap_top: u64,
    ) {
    }
}

/// Handler that fails every syscall: [`dispatch`](SyscallHandler::dispatch)
/// writes -1 (`-EPERM` in the Linux convention) to `a0` and returns
/// [`SyscallOutcome::Continue`]. It never exits the guest and does not support
/// host-driven allocation.
#[derive(Default, Debug)]
pub struct Deny;

impl SyscallHandler for Deny {
    fn dispatch(&mut self, ctx: SyscallContext<'_>) -> SyscallOutcome {
        ctx.cpu.set_x(10, (-1i64) as u64);
        SyscallOutcome::Continue
    }
}

/// Read a syscall request from `cpu` using the RISC-V Linux convention: the
/// number from `a7` (`x17`) and six arguments from `a0`-`a5` (`x10`-`x15`).
/// Returns `(number, [a0, a1, a2, a3, a4, a5])`.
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
