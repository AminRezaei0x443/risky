//! Guest register-width abstraction, currently implemented by [`Xlen64`].

use core::fmt::Debug;

pub trait Xlen: Copy + Debug + 'static {
    type Word: Copy + Debug + Default + 'static;
    type Addr: Copy + Debug + Default + 'static;
    const BITS: u32;
}

#[derive(Copy, Clone, Debug)]
pub struct Xlen64;

impl Xlen for Xlen64 {
    type Word = u64;
    type Addr = u64;
    const BITS: u32 = 64;
}
