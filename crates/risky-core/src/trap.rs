//! Traps and host-visible exit reasons.

/// Why execution stopped.
#[derive(Clone, Debug)]
pub enum ExitReason {
    /// Guest invoked an exit syscall.
    Exited(i32),
    /// `EBREAK` instruction (e.g. semihosting/debug breakpoint).
    Ebreak,
    /// Guest faulted in a way the host surfaces.
    Trap(Trap),
    /// Embedder limit reached (instruction budget, deadline, etc.).
    LimitReached(&'static str),
    /// Test-runner `tohost` mechanism: pass (payload 1) or fail (payload>>1 code).
    TestSignal { code: u32 },
}

/// Precise architectural trap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Trap {
    /// Decoded opcode is not implemented or not in the configured profile.
    IllegalInstruction { pc: u64, raw: u32 },
    /// Load address fault (bounds / permission / alignment).
    LoadFault { pc: u64, addr: u64 },
    /// Store address fault.
    StoreFault { pc: u64, addr: u64 },
    /// PC fetch fault.
    InstructionFault { pc: u64 },
    /// Misaligned PC (RVI without C: PC % 4 != 0 after branch).
    MisalignedFetch { pc: u64 },
    /// Misaligned load/store where the backend does not emulate it.
    MisalignedLoad { pc: u64, addr: u64 },
    MisalignedStore { pc: u64, addr: u64 },
    /// `ECALL` raised — runtime escalates to the syscall handler.
    EnvCall { pc: u64 },
    /// `EBREAK` raised.
    Breakpoint { pc: u64 },
}
