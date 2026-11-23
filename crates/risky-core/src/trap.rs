//! Traps raised by the interpreter and exit reasons reported to embedders.

/// Why a run loop stopped, for embedders that report exits with this crate's
/// types. Nothing in this crate constructs it.
#[derive(Clone, Debug)]
pub enum ExitReason {
    /// The guest requested exit with this status code.
    Exited(i32),
    /// The guest executed `EBREAK` or `C.EBREAK`.
    Ebreak,
    /// The guest raised a trap that the embedder does not handle.
    Trap(Trap),
    /// An embedder-imposed limit stopped execution. The string names the
    /// limit, for example `"instruction_limit"`.
    LimitReached(&'static str),
    /// The guest wrote a non-zero value to the `tohost` word used by the
    /// riscv-tests harness.
    TestSignal {
        /// The value written to `tohost`, truncated to 32 bits. By the
        /// riscv-tests convention 1 means pass, and any other odd value
        /// `(n << 1) | 1` means test case `n` failed.
        code: u32,
    },
}

/// A trap raised by one interpreter step.
///
/// The step that raises a trap leaves [`Cpu64::pc`](crate::Cpu64::pc) and
/// [`Cpu64::instret`](crate::Cpu64::instret) unchanged. In every variant, `pc`
/// is the address of the instruction that trapped, except in
/// [`MisalignedFetch`](Self::MisalignedFetch), and `addr` is the effective
/// address the instruction computed, regardless of the address reported in the
/// backend's [`MemFault`](crate::MemFault).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Trap {
    /// The instruction decoded as [`Instr::Illegal`](crate::Instr::Illegal).
    IllegalInstruction {
        /// Address of the instruction.
        pc: u64,
        /// The instruction's encoding as read from memory: the 32-bit word, or
        /// for a compressed (16-bit) instruction the halfword zero-extended to
        /// 32 bits. Every engine reports the same value;
        /// [`step_with_instr`](crate::step_with_instr), which does not fetch
        /// the instruction it executes, reads the encoding back from memory
        /// at `pc` and reports 0 if that read fails.
        raw: u32,
    },
    /// A load, `LR`, `FLW`/`FLD`, or the read half of an AMO failed for a
    /// reason other than misalignment (for example, an unmapped address or a
    /// missing read permission).
    LoadFault {
        /// Address of the instruction.
        pc: u64,
        /// Effective address of the access.
        addr: u64,
    },
    /// A store, `SC`, `FSW`/`FSD`, or the write half of an AMO failed for a
    /// reason other than misalignment.
    StoreFault {
        /// Address of the instruction.
        pc: u64,
        /// Effective address of the access.
        addr: u64,
    },
    /// The instruction fetch failed. [`step`](crate::step) reports every
    /// fetch error this way, including a misaligned `pc`.
    InstructionFault {
        /// Address of the fetch.
        pc: u64,
    },
    /// A `JAL` computed an odd target address. `JALR` and the fused
    /// `AUIPC`+`JALR` clear bit 0 of the target and never raise this, and
    /// branch targets are not checked, so it occurs only when a `JAL` executes
    /// at an odd `pc`.
    MisalignedFetch {
        /// The odd target address, not the address of the jump.
        pc: u64,
    },
    /// The memory backend rejected a load as misaligned, or an `LR` address
    /// was not naturally aligned.
    MisalignedLoad {
        /// Address of the instruction.
        pc: u64,
        /// Effective address of the access.
        addr: u64,
    },
    /// The memory backend rejected a store as misaligned, or an `SC` or AMO
    /// address was not naturally aligned.
    MisalignedStore {
        /// Address of the instruction.
        pc: u64,
        /// Effective address of the access.
        addr: u64,
    },
    /// The guest executed `ECALL`. The caller services the request and, to
    /// resume, advances `pc` by 4.
    EnvCall {
        /// Address of the `ECALL`.
        pc: u64,
    },
    /// The guest executed `EBREAK` or `C.EBREAK`.
    Breakpoint {
        /// Address of the instruction.
        pc: u64,
    },
}
