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

use risky_core::{Cpu64, GuestMemory, MemFault, Reservation, Trap};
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

// ---- A-extension helpers (M10.2).
//
// All atomic helpers share a common shape with the load/store family:
// they take (cpu, arena, addr, [rs2_val,] pc), perform the op, set
// `cpu.jit_fault` + `pending_trap` on fault, and return the value the
// guest will write into `rd`. Reservation tracking lives on the
// `cpu.reservation` field (read by SC, updated by LR/SC/AMO).
//
// We don't bother with the AArch64 LDXR/STXR primitive — for the
// single-hart sandbox an ordinary load + compute + store is
// observationally indistinguishable, and the helper-call cost is
// dominated by the fault check.
//
// ## LR.W / LR.D
//
// Load and record reservation. Fault on misaligned addr.

#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_lr_w(
    cpu: *mut Cpu64,
    arena: *const ContigArena,
    addr: u64,
    pc: u64,
) -> u64 {
    if addr & 0x3 != 0 {
        unsafe { record_fault(cpu, Trap::MisalignedLoad { pc, addr }) };
        return 0;
    }
    let a = unsafe { &*arena };
    match a.read_u32(addr) {
        Ok(v) => {
            unsafe { (*cpu).reservation = Some(Reservation { addr, size: 4 }) };
            v as i32 as i64 as u64
        }
        Err(f) => {
            unsafe { record_fault(cpu, load_trap(pc, addr, f)) };
            0
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_lr_d(
    cpu: *mut Cpu64,
    arena: *const ContigArena,
    addr: u64,
    pc: u64,
) -> u64 {
    if addr & 0x7 != 0 {
        unsafe { record_fault(cpu, Trap::MisalignedLoad { pc, addr }) };
        return 0;
    }
    let a = unsafe { &*arena };
    match a.read_u64(addr) {
        Ok(v) => {
            unsafe { (*cpu).reservation = Some(Reservation { addr, size: 8 }) };
            v
        }
        Err(f) => {
            unsafe { record_fault(cpu, load_trap(pc, addr, f)) };
            0
        }
    }
}

// ## SC.W / SC.D
//
// Conditional store. Returns 0 on success, 1 on failure. The
// reservation is cleared either way.

#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_sc_w(
    cpu: *mut Cpu64,
    arena: *mut ContigArena,
    addr: u64,
    val: u64,
    pc: u64,
) -> u64 {
    if addr & 0x3 != 0 {
        unsafe { record_fault(cpu, Trap::MisalignedStore { pc, addr }) };
        return 1;
    }
    let cpu_ref = unsafe { &mut *cpu };
    let valid = matches!(cpu_ref.reservation, Some(r) if r.addr == addr && r.size == 4);
    cpu_ref.reservation = None;
    if !valid {
        return 1;
    }
    let a = unsafe { &mut *arena };
    if let Err(f) = a.write_u32(addr, val as u32) {
        unsafe { record_fault(cpu, store_trap(pc, addr, f)) };
        return 1;
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_sc_d(
    cpu: *mut Cpu64,
    arena: *mut ContigArena,
    addr: u64,
    val: u64,
    pc: u64,
) -> u64 {
    if addr & 0x7 != 0 {
        unsafe { record_fault(cpu, Trap::MisalignedStore { pc, addr }) };
        return 1;
    }
    let cpu_ref = unsafe { &mut *cpu };
    let valid = matches!(cpu_ref.reservation, Some(r) if r.addr == addr && r.size == 8);
    cpu_ref.reservation = None;
    if !valid {
        return 1;
    }
    let a = unsafe { &mut *arena };
    if let Err(f) = a.write_u64(addr, val) {
        unsafe { record_fault(cpu, store_trap(pc, addr, f)) };
        return 1;
    }
    0
}

// ## AMO ops
//
// Each AMO loads the old value, computes a new value, stores it, and
// returns the old value (sign-extended for W variants). Reservations
// overlapping the address are invalidated. Misalignment is reported
// as a store fault — the RISC-V spec treats AMO misalignment as a
// store-side fault even though the access begins with a load.

/// One central dispatcher for the 9 W-form AMOs. The `op_id` is a
/// small tag; less code than 9 separate helpers, and the JIT
/// emits a single materialize-tag + BLR.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_amo_w(
    cpu: *mut Cpu64,
    arena: *mut ContigArena,
    addr: u64,
    rs2_val: u64,
    op_id: u64,
    pc: u64,
) -> u64 {
    if addr & 0x3 != 0 {
        unsafe { record_fault(cpu, Trap::MisalignedStore { pc, addr }) };
        return 0;
    }
    let a = unsafe { &mut *arena };
    let old = match a.read_u32(addr) {
        Ok(v) => v,
        Err(f) => {
            unsafe { record_fault(cpu, load_trap(pc, addr, f)) };
            return 0;
        }
    };
    let rs2_u32 = rs2_val as u32;
    let new_val: u32 = match op_id {
        AMO_SWAP => rs2_u32,
        AMO_ADD => old.wrapping_add(rs2_u32),
        AMO_XOR => old ^ rs2_u32,
        AMO_AND => old & rs2_u32,
        AMO_OR => old | rs2_u32,
        AMO_MIN_S => (old as i32).min(rs2_u32 as i32) as u32,
        AMO_MAX_S => (old as i32).max(rs2_u32 as i32) as u32,
        AMO_MIN_U => old.min(rs2_u32),
        AMO_MAX_U => old.max(rs2_u32),
        _ => 0, // unreachable per JIT codegen
    };
    if let Err(f) = a.write_u32(addr, new_val) {
        unsafe { record_fault(cpu, store_trap(pc, addr, f)) };
        return 0;
    }
    unsafe { (*cpu).invalidate_reservation_if_overlaps(addr, 4) };
    old as i32 as i64 as u64
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_amo_d(
    cpu: *mut Cpu64,
    arena: *mut ContigArena,
    addr: u64,
    rs2_val: u64,
    op_id: u64,
    pc: u64,
) -> u64 {
    if addr & 0x7 != 0 {
        unsafe { record_fault(cpu, Trap::MisalignedStore { pc, addr }) };
        return 0;
    }
    let a = unsafe { &mut *arena };
    let old = match a.read_u64(addr) {
        Ok(v) => v,
        Err(f) => {
            unsafe { record_fault(cpu, load_trap(pc, addr, f)) };
            return 0;
        }
    };
    let new_val: u64 = match op_id {
        AMO_SWAP => rs2_val,
        AMO_ADD => old.wrapping_add(rs2_val),
        AMO_XOR => old ^ rs2_val,
        AMO_AND => old & rs2_val,
        AMO_OR => old | rs2_val,
        AMO_MIN_S => (old as i64).min(rs2_val as i64) as u64,
        AMO_MAX_S => (old as i64).max(rs2_val as i64) as u64,
        AMO_MIN_U => old.min(rs2_val),
        AMO_MAX_U => old.max(rs2_val),
        _ => 0,
    };
    if let Err(f) = a.write_u64(addr, new_val) {
        unsafe { record_fault(cpu, store_trap(pc, addr, f)) };
        return 0;
    }
    unsafe { (*cpu).invalidate_reservation_if_overlaps(addr, 8) };
    old
}

/// AMO `op_id` tags. Shared between the JIT codegen (which
/// materializes one of these as an immediate) and the dispatcher
/// helpers above. Keep these values stable — they're encoded into
/// emitted code.
pub const AMO_SWAP: u64 = 0;
pub const AMO_ADD: u64 = 1;
pub const AMO_XOR: u64 = 2;
pub const AMO_AND: u64 = 3;
pub const AMO_OR: u64 = 4;
pub const AMO_MIN_S: u64 = 5;
pub const AMO_MAX_S: u64 = 6;
pub const AMO_MIN_U: u64 = 7;
pub const AMO_MAX_U: u64 = 8;

pub fn addr_lr_w() -> usize { jit_lr_w as usize }
pub fn addr_lr_d() -> usize { jit_lr_d as usize }
pub fn addr_sc_w() -> usize { jit_sc_w as usize }
pub fn addr_sc_d() -> usize { jit_sc_d as usize }
pub fn addr_amo_w() -> usize { jit_amo_w as usize }
pub fn addr_amo_d() -> usize { jit_amo_d as usize }

// Suppress dead-code warning when the JIT codegen module isn't built
// (non-aarch64 hosts).
#[allow(dead_code)]
fn _force_keep() {
    let _ = (
        addr_load_u8 as usize, addr_load_u16 as usize,
        addr_load_u32 as usize, addr_load_u64 as usize,
        addr_store_u8 as usize, addr_store_u16 as usize,
        addr_store_u32 as usize, addr_store_u64 as usize,
        addr_lr_w as usize, addr_lr_d as usize,
        addr_sc_w as usize, addr_sc_d as usize,
        addr_amo_w as usize, addr_amo_d as usize,
    );
}
