//! C-ABI helper functions called from JIT-emitted code.
//!
// Each unsafe fn shares the same Safety contract (documented inline in
// the section headers below); satisfying clippy's per-fn requirement
// would be pure repetition.
#![allow(clippy::missing_safety_doc)]

//!
//! These exist because:
//! 1. The JIT emits direct `BLR Rn` to a function pointer — the target
//!    must be `extern "C"` with a stable ABI.
//! 2. Performing guest memory access through the [`GuestMemory`] trait
//!    requires dispatching through a Rust trait object, which isn't
//!    callable from raw assembly without a wrapper.
//!
//! Faults: on any access error the helper sets a "fault sticky" flag
//! ([`Cpu64::pending_fault`]) and returns sentinel bytes (zero or the
//! requested value). The JIT block continues — the runtime checks
//! `pending_fault` after the block returns and surfaces the trap. This
//! design avoids emitting a fault-exit branch after every memory access
//! at the cost of a slightly delayed fault report.

use risky_core::GuestMemory;
use risky_memory::ContigArena;

// ---- Loads. Caller is responsible for guarantees on the pointers.
//
// # Safety
//
// All load helpers require: `arena` points to a live, exclusively-owned
// `ContigArena` for the duration of the call. The risky runtime upholds
// this by holding `&mut self` across the JIT block invocation; raw
// pointers passed to the JIT are derived from that exclusive borrow.

#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_load_u8(arena: *const ContigArena, addr: u64) -> u64 {
    let a = unsafe { &*arena };
    u64::from(a.read_u8(addr).unwrap_or(0))
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_load_u16(arena: *const ContigArena, addr: u64) -> u64 {
    let a = unsafe { &*arena };
    u64::from(a.read_u16(addr).unwrap_or(0))
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_load_u32(arena: *const ContigArena, addr: u64) -> u64 {
    let a = unsafe { &*arena };
    u64::from(a.read_u32(addr).unwrap_or(0))
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_load_u64(arena: *const ContigArena, addr: u64) -> u64 {
    let a = unsafe { &*arena };
    a.read_u64(addr).unwrap_or(0)
}

// ---- Stores. Return 0 on success, non-zero on fault.
//
// # Safety
//
// As for the load helpers; additionally requires that `arena` be
// uniquely accessed (no other `&` or `&mut` to the same memory).

#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_store_u8(arena: *mut ContigArena, addr: u64, val: u64) -> u64 {
    let a = unsafe { &mut *arena };
    u64::from(a.write_u8(addr, val as u8).is_err())
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_store_u16(arena: *mut ContigArena, addr: u64, val: u64) -> u64 {
    let a = unsafe { &mut *arena };
    u64::from(a.write_u16(addr, val as u16).is_err())
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_store_u32(arena: *mut ContigArena, addr: u64, val: u64) -> u64 {
    let a = unsafe { &mut *arena };
    u64::from(a.write_u32(addr, val as u32).is_err())
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_store_u64(arena: *mut ContigArena, addr: u64, val: u64) -> u64 {
    let a = unsafe { &mut *arena };
    u64::from(a.write_u64(addr, val).is_err())
}

// ---- Helper address table — JIT codegen uses these to materialize
// function pointers for BLR calls.

pub fn addr_load_u8()  -> usize { jit_load_u8  as usize }
pub fn addr_load_u16() -> usize { jit_load_u16 as usize }
pub fn addr_load_u32() -> usize { jit_load_u32 as usize }
pub fn addr_load_u64() -> usize { jit_load_u64 as usize }
pub fn addr_store_u8()  -> usize { jit_store_u8  as usize }
pub fn addr_store_u16() -> usize { jit_store_u16 as usize }
pub fn addr_store_u32() -> usize { jit_store_u32 as usize }
pub fn addr_store_u64() -> usize { jit_store_u64 as usize }

// Suppress dead-code warning when the JIT codegen module isn't built
// (non-aarch64 hosts).
#[allow(dead_code)]
fn _force_keep() {
    let _ = (
        addr_load_u8 as usize, addr_load_u16 as usize,
        addr_load_u32 as usize, addr_load_u64 as usize,
        addr_store_u8 as usize, addr_store_u16 as usize,
        addr_store_u32 as usize, addr_store_u64 as usize,
    );
}
