//! Guest register-width parameters.
//!
//! Nothing in this crate is generic over [`Xlen`]: [`Cpu64`](crate::Cpu64)
//! and the interpreter use `u64` directly. [`Xlen64`] is the only
//! implementation.

use core::fmt::Debug;

/// Register width (XLEN) of a RISC-V guest, expressed as types and a bit count.
pub trait Xlen: Copy + Debug + 'static {
    /// Unsigned integer type holding one integer register.
    type Word: Copy + Debug + Default + 'static;
    /// Unsigned integer type holding one guest virtual address.
    type Addr: Copy + Debug + Default + 'static;
    /// Register width in bits.
    const BITS: u32;
}

/// RV64: 64-bit registers and addresses.
#[derive(Copy, Clone, Debug)]
pub struct Xlen64;

impl Xlen for Xlen64 {
    type Word = u64;
    type Addr = u64;
    const BITS: u32 = 64;
}
