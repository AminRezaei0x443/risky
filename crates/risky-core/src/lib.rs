//! risky-core: CPU state, decode, reference interpreter, traps, memory contract.
//!
//! v0 ships [`Xlen64`] and [`Cpu64`]. The [`Xlen`] trait exists so future
//! width profiles slot in without refactor.

#![no_std]
extern crate alloc;

pub mod cpu;
pub mod decode;
pub mod interp;
pub mod mem;
pub mod trap;
pub mod xlen;

pub use cpu::Cpu64;
pub use decode::{Instr, decode};
pub use interp::{StepOutcome, step};
pub use mem::{GuestMemory, MemFault, Perm};
pub use trap::{ExitReason, Trap};
pub use xlen::{Xlen, Xlen64};
