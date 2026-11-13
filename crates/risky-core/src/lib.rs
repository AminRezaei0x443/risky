//! RISC-V CPU state, decoding, interpreters, and guest memory contracts.
//!
//! [`Cpu64`] represents one RV64 guest hart. [`step`] fetches and executes an
//! instruction; [`step_with_instr`] executes an already decoded instruction.
//! The host-call contract lives in [`host`], independently of Linux adapters.
//! Native dispatch metadata is included only with the `jit` feature.

#![no_std]
extern crate alloc;

pub mod cpu;
pub mod decode;
pub mod host;
pub mod interp;
pub mod mem;
pub mod predecode;
pub mod rvc;
pub mod trap;
pub mod xlen;

pub use cpu::{Cpu64, Reservation};

/// Initial value of [`Cpu64::jit_link_budget`] for each JIT dispatch.
/// Linked block-chains tail-call up to this many blocks before
/// returning to the runtime so the outer loop can check limits,
/// poll `tohost`, and honor the cancellation token. Empirically a
/// few thousand is a sweet spot — enough to amortize dispatch
/// overhead, small enough that the per-iter checks remain responsive.
pub const JIT_LINK_BUDGET: i64 = 4096;
pub use decode::{Instr, decode};
pub use interp::{StepOutcome, step, step_fast, step_with_instr};
pub use mem::{GuestMemory, LoaderMemory, MemFault, Perm};
pub use predecode::{Predecoded, PredecodedRegion, Slot};
pub use trap::{ExitReason, Trap};
pub use xlen::{Xlen, Xlen64};
