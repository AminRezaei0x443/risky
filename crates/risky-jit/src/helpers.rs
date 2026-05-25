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
//! ## Fault reporting
//!
//! Each helper takes the current guest PC as its last argument. On a
//! memory fault the helper:
//! 1. Sets `cpu.jit_fault = 1` (cheap one-byte poll for the JIT).
//! 2. Sets `cpu.pending_trap = Some(Trap::{Load,Store,Misaligned*}Fault {
//!    pc, addr })` (full trap data the runtime surfaces).
//! 3. Returns a sentinel (zero for loads).
//!
//! The JIT-emitted code inspects `cpu.jit_fault` after each helper call
//! (`ldrb + cbnz`) and branches to the block's fault exit — which
//! flushes pinned regs, restores callee-saves, and returns
//! `STOP_FAULT`. The runtime then consumes `cpu.pending_trap` via
//! [`Cpu64::take_pending_trap`] and surfaces a `RunOutcome::Trapped`.

use risky_core::{Cpu64, GuestMemory, MemFault, Trap};
use risky_memory::ContigArena;

fn load_trap(pc: u64, addr: u64, fault: MemFault) -> Trap {
    match fault {
        MemFault::Misaligned { .. } => Trap::MisalignedLoad { pc, addr },
        _ => Trap::LoadFault { pc, addr },
    }
}

fn store_trap(pc: u64, addr: u64, fault: MemFault) -> Trap {
    match fault {
        MemFault::Misaligned { .. } => Trap::MisalignedStore { pc, addr },
        _ => Trap::StoreFault { pc, addr },
    }
}

#[inline]
unsafe fn record_fault(cpu: *mut Cpu64, trap: Trap) {
    let cpu = unsafe { &mut *cpu };
    cpu.jit_fault = 1;
    cpu.pending_trap = Some(trap);
}

// ---- Loads.
//
// # Safety
//
// All load helpers require: `cpu` and `arena` point to live,
// exclusively-owned `Cpu64`/`ContigArena` instances for the duration of
// the call. The risky runtime upholds this by holding `&mut self` across
// the JIT block invocation; raw pointers passed to the JIT are derived
// from that exclusive borrow.

#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_load_u8(
    cpu: *mut Cpu64,
    arena: *const ContigArena,
    addr: u64,
    pc: u64,
) -> u64 {
    let a = unsafe { &*arena };
    match a.read_u8(addr) {
        Ok(v) => u64::from(v),
        Err(f) => {
            unsafe { record_fault(cpu, load_trap(pc, addr, f)) };
            0
        }
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_load_u16(
    cpu: *mut Cpu64,
    arena: *const ContigArena,
    addr: u64,
    pc: u64,
) -> u64 {
    let a = unsafe { &*arena };
    match a.read_u16(addr) {
        Ok(v) => u64::from(v),
        Err(f) => {
            unsafe { record_fault(cpu, load_trap(pc, addr, f)) };
            0
        }
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_load_u32(
    cpu: *mut Cpu64,
    arena: *const ContigArena,
    addr: u64,
    pc: u64,
) -> u64 {
    let a = unsafe { &*arena };
    match a.read_u32(addr) {
        Ok(v) => u64::from(v),
        Err(f) => {
            unsafe { record_fault(cpu, load_trap(pc, addr, f)) };
            0
        }
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_load_u64(
    cpu: *mut Cpu64,
    arena: *const ContigArena,
    addr: u64,
    pc: u64,
) -> u64 {
    let a = unsafe { &*arena };
    match a.read_u64(addr) {
        Ok(v) => v,
        Err(f) => {
            unsafe { record_fault(cpu, load_trap(pc, addr, f)) };
            0
        }
    }
}

// ---- Stores. Return value unused — fault state is in cpu.jit_fault.
//
// # Safety
//
// As for the load helpers; additionally requires that `arena` be
// uniquely accessed (no other `&` or `&mut` to the same memory).

#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_store_u8(
    cpu: *mut Cpu64,
    arena: *mut ContigArena,
    addr: u64,
    val: u64,
    pc: u64,
) -> u64 {
    let a = unsafe { &mut *arena };
    if let Err(f) = a.write_u8(addr, val as u8) {
        unsafe { record_fault(cpu, store_trap(pc, addr, f)) };
    }
    0
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_store_u16(
    cpu: *mut Cpu64,
    arena: *mut ContigArena,
    addr: u64,
    val: u64,
    pc: u64,
) -> u64 {
    let a = unsafe { &mut *arena };
    if let Err(f) = a.write_u16(addr, val as u16) {
        unsafe { record_fault(cpu, store_trap(pc, addr, f)) };
    }
    0
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_store_u32(
    cpu: *mut Cpu64,
    arena: *mut ContigArena,
    addr: u64,
    val: u64,
    pc: u64,
) -> u64 {
    let a = unsafe { &mut *arena };
    if let Err(f) = a.write_u32(addr, val as u32) {
        unsafe { record_fault(cpu, store_trap(pc, addr, f)) };
    }
    0
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_store_u64(
    cpu: *mut Cpu64,
    arena: *mut ContigArena,
    addr: u64,
    val: u64,
    pc: u64,
) -> u64 {
    let a = unsafe { &mut *arena };
    if let Err(f) = a.write_u64(addr, val) {
        unsafe { record_fault(cpu, store_trap(pc, addr, f)) };
    }
    0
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
