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

use risky_core::decode::Instr;
use risky_core::{Cpu64, GuestMemory, MemFault, Reservation, StepOutcome, Trap, step_with_instr};
use risky_memory::{ContigArena, SparsePages};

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

// ---- Loads / stores. Bodies are generic over the memory backend
// via `M: GuestMemory`; per-backend `extern "C"` wrappers below
// give the JIT a stable function pointer to call with a specific
// pointer type.
//
// # Safety
//
// All load/store helpers require: `cpu` and `arena` point to live,
// exclusively-owned `Cpu64`/`M` instances for the duration of the
// call. The risky runtime upholds this by holding `&mut self` across
// the JIT block invocation; raw pointers passed to the JIT are
// derived from that exclusive borrow.

#[inline]
unsafe fn load_u8_impl<M: GuestMemory>(cpu: *mut Cpu64, arena: *const M, addr: u64, pc: u64) -> u64 {
    let a = unsafe { &*arena };
    match a.read_u8(addr) {
        Ok(v) => u64::from(v),
        Err(f) => { unsafe { record_fault(cpu, load_trap(pc, addr, f)) }; 0 }
    }
}
#[inline]
unsafe fn load_u16_impl<M: GuestMemory>(cpu: *mut Cpu64, arena: *const M, addr: u64, pc: u64) -> u64 {
    let a = unsafe { &*arena };
    match a.read_u16(addr) {
        Ok(v) => u64::from(v),
        Err(f) => { unsafe { record_fault(cpu, load_trap(pc, addr, f)) }; 0 }
    }
}
#[inline]
unsafe fn load_u32_impl<M: GuestMemory>(cpu: *mut Cpu64, arena: *const M, addr: u64, pc: u64) -> u64 {
    let a = unsafe { &*arena };
    match a.read_u32(addr) {
        Ok(v) => u64::from(v),
        Err(f) => { unsafe { record_fault(cpu, load_trap(pc, addr, f)) }; 0 }
    }
}
#[inline]
unsafe fn load_u64_impl<M: GuestMemory>(cpu: *mut Cpu64, arena: *const M, addr: u64, pc: u64) -> u64 {
    let a = unsafe { &*arena };
    match a.read_u64(addr) {
        Ok(v) => v,
        Err(f) => { unsafe { record_fault(cpu, load_trap(pc, addr, f)) }; 0 }
    }
}

#[inline]
unsafe fn store_u8_impl<M: GuestMemory>(cpu: *mut Cpu64, arena: *mut M, addr: u64, val: u64, pc: u64) -> u64 {
    let a = unsafe { &mut *arena };
    if let Err(f) = a.write_u8(addr, val as u8) { unsafe { record_fault(cpu, store_trap(pc, addr, f)) }; }
    0
}
#[inline]
unsafe fn store_u16_impl<M: GuestMemory>(cpu: *mut Cpu64, arena: *mut M, addr: u64, val: u64, pc: u64) -> u64 {
    let a = unsafe { &mut *arena };
    if let Err(f) = a.write_u16(addr, val as u16) { unsafe { record_fault(cpu, store_trap(pc, addr, f)) }; }
    0
}
#[inline]
unsafe fn store_u32_impl<M: GuestMemory>(cpu: *mut Cpu64, arena: *mut M, addr: u64, val: u64, pc: u64) -> u64 {
    let a = unsafe { &mut *arena };
    if let Err(f) = a.write_u32(addr, val as u32) { unsafe { record_fault(cpu, store_trap(pc, addr, f)) }; }
    0
}
#[inline]
unsafe fn store_u64_impl<M: GuestMemory>(cpu: *mut Cpu64, arena: *mut M, addr: u64, val: u64, pc: u64) -> u64 {
    let a = unsafe { &mut *arena };
    if let Err(f) = a.write_u64(addr, val) { unsafe { record_fault(cpu, store_trap(pc, addr, f)) }; }
    0
}

// ContigArena extern wrappers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_load_u8(cpu: *mut Cpu64, arena: *const ContigArena, addr: u64, pc: u64) -> u64 { unsafe { load_u8_impl(cpu, arena, addr, pc) } }
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_load_u16(cpu: *mut Cpu64, arena: *const ContigArena, addr: u64, pc: u64) -> u64 { unsafe { load_u16_impl(cpu, arena, addr, pc) } }
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_load_u32(cpu: *mut Cpu64, arena: *const ContigArena, addr: u64, pc: u64) -> u64 { unsafe { load_u32_impl(cpu, arena, addr, pc) } }
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_load_u64(cpu: *mut Cpu64, arena: *const ContigArena, addr: u64, pc: u64) -> u64 { unsafe { load_u64_impl(cpu, arena, addr, pc) } }
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_store_u8(cpu: *mut Cpu64, arena: *mut ContigArena, addr: u64, val: u64, pc: u64) -> u64 { unsafe { store_u8_impl(cpu, arena, addr, val, pc) } }
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_store_u16(cpu: *mut Cpu64, arena: *mut ContigArena, addr: u64, val: u64, pc: u64) -> u64 { unsafe { store_u16_impl(cpu, arena, addr, val, pc) } }
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_store_u32(cpu: *mut Cpu64, arena: *mut ContigArena, addr: u64, val: u64, pc: u64) -> u64 { unsafe { store_u32_impl(cpu, arena, addr, val, pc) } }
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_store_u64(cpu: *mut Cpu64, arena: *mut ContigArena, addr: u64, val: u64, pc: u64) -> u64 { unsafe { store_u64_impl(cpu, arena, addr, val, pc) } }

// SparsePages extern wrappers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_load_u8_sparse(cpu: *mut Cpu64, arena: *const SparsePages, addr: u64, pc: u64) -> u64 { unsafe { load_u8_impl(cpu, arena, addr, pc) } }
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_load_u16_sparse(cpu: *mut Cpu64, arena: *const SparsePages, addr: u64, pc: u64) -> u64 { unsafe { load_u16_impl(cpu, arena, addr, pc) } }
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_load_u32_sparse(cpu: *mut Cpu64, arena: *const SparsePages, addr: u64, pc: u64) -> u64 { unsafe { load_u32_impl(cpu, arena, addr, pc) } }
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_load_u64_sparse(cpu: *mut Cpu64, arena: *const SparsePages, addr: u64, pc: u64) -> u64 { unsafe { load_u64_impl(cpu, arena, addr, pc) } }
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_store_u8_sparse(cpu: *mut Cpu64, arena: *mut SparsePages, addr: u64, val: u64, pc: u64) -> u64 { unsafe { store_u8_impl(cpu, arena, addr, val, pc) } }
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_store_u16_sparse(cpu: *mut Cpu64, arena: *mut SparsePages, addr: u64, val: u64, pc: u64) -> u64 { unsafe { store_u16_impl(cpu, arena, addr, val, pc) } }
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_store_u32_sparse(cpu: *mut Cpu64, arena: *mut SparsePages, addr: u64, val: u64, pc: u64) -> u64 { unsafe { store_u32_impl(cpu, arena, addr, val, pc) } }
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_store_u64_sparse(cpu: *mut Cpu64, arena: *mut SparsePages, addr: u64, val: u64, pc: u64) -> u64 { unsafe { store_u64_impl(cpu, arena, addr, val, pc) } }

// ---- Helper address table — JIT codegen uses these to materialize
// function pointers for BLR calls.

pub fn addr_load_u8()  -> usize { jit_load_u8 as *const ()  as usize }
pub fn addr_load_u16() -> usize { jit_load_u16 as *const () as usize }
pub fn addr_load_u32() -> usize { jit_load_u32 as *const () as usize }
pub fn addr_load_u64() -> usize { jit_load_u64 as *const () as usize }
pub fn addr_store_u8()  -> usize { jit_store_u8 as *const ()  as usize }
pub fn addr_store_u16() -> usize { jit_store_u16 as *const () as usize }
pub fn addr_store_u32() -> usize { jit_store_u32 as *const () as usize }
pub fn addr_store_u64() -> usize { jit_store_u64 as *const () as usize }

// SparsePages variants. The runtime selects between these and the
// ContigArena ones via `BackendKind` at JIT-compile time.
pub fn addr_load_u8_sparse()  -> usize { jit_load_u8_sparse as *const ()  as usize }
pub fn addr_load_u16_sparse() -> usize { jit_load_u16_sparse as *const () as usize }
pub fn addr_load_u32_sparse() -> usize { jit_load_u32_sparse as *const () as usize }
pub fn addr_load_u64_sparse() -> usize { jit_load_u64_sparse as *const () as usize }
pub fn addr_store_u8_sparse()  -> usize { jit_store_u8_sparse as *const ()  as usize }
pub fn addr_store_u16_sparse() -> usize { jit_store_u16_sparse as *const () as usize }
pub fn addr_store_u32_sparse() -> usize { jit_store_u32_sparse as *const () as usize }
pub fn addr_store_u64_sparse() -> usize { jit_store_u64_sparse as *const () as usize }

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

#[inline]
unsafe fn lr_w_impl<M: GuestMemory>(cpu: *mut Cpu64, arena: *const M, addr: u64, pc: u64) -> u64 {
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
        Err(f) => { unsafe { record_fault(cpu, load_trap(pc, addr, f)) }; 0 }
    }
}

#[inline]
unsafe fn lr_d_impl<M: GuestMemory>(cpu: *mut Cpu64, arena: *const M, addr: u64, pc: u64) -> u64 {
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
        Err(f) => { unsafe { record_fault(cpu, load_trap(pc, addr, f)) }; 0 }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_lr_w(cpu: *mut Cpu64, arena: *const ContigArena, addr: u64, pc: u64) -> u64 { unsafe { lr_w_impl(cpu, arena, addr, pc) } }
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_lr_d(cpu: *mut Cpu64, arena: *const ContigArena, addr: u64, pc: u64) -> u64 { unsafe { lr_d_impl(cpu, arena, addr, pc) } }
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_lr_w_sparse(cpu: *mut Cpu64, arena: *const SparsePages, addr: u64, pc: u64) -> u64 { unsafe { lr_w_impl(cpu, arena, addr, pc) } }
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_lr_d_sparse(cpu: *mut Cpu64, arena: *const SparsePages, addr: u64, pc: u64) -> u64 { unsafe { lr_d_impl(cpu, arena, addr, pc) } }

// ## SC.W / SC.D
//
// Conditional store. Returns 0 on success, 1 on failure. The
// reservation is cleared either way.

#[inline]
unsafe fn sc_w_impl<M: GuestMemory>(cpu: *mut Cpu64, arena: *mut M, addr: u64, val: u64, pc: u64) -> u64 {
    if addr & 0x3 != 0 {
        unsafe { record_fault(cpu, Trap::MisalignedStore { pc, addr }) };
        return 1;
    }
    let cpu_ref = unsafe { &mut *cpu };
    let valid = matches!(cpu_ref.reservation, Some(r) if r.addr == addr && r.size == 4);
    cpu_ref.reservation = None;
    if !valid { return 1; }
    let a = unsafe { &mut *arena };
    if let Err(f) = a.write_u32(addr, val as u32) {
        unsafe { record_fault(cpu, store_trap(pc, addr, f)) };
        return 1;
    }
    0
}

#[inline]
unsafe fn sc_d_impl<M: GuestMemory>(cpu: *mut Cpu64, arena: *mut M, addr: u64, val: u64, pc: u64) -> u64 {
    if addr & 0x7 != 0 {
        unsafe { record_fault(cpu, Trap::MisalignedStore { pc, addr }) };
        return 1;
    }
    let cpu_ref = unsafe { &mut *cpu };
    let valid = matches!(cpu_ref.reservation, Some(r) if r.addr == addr && r.size == 8);
    cpu_ref.reservation = None;
    if !valid { return 1; }
    let a = unsafe { &mut *arena };
    if let Err(f) = a.write_u64(addr, val) {
        unsafe { record_fault(cpu, store_trap(pc, addr, f)) };
        return 1;
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_sc_w(cpu: *mut Cpu64, arena: *mut ContigArena, addr: u64, val: u64, pc: u64) -> u64 { unsafe { sc_w_impl(cpu, arena, addr, val, pc) } }
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_sc_d(cpu: *mut Cpu64, arena: *mut ContigArena, addr: u64, val: u64, pc: u64) -> u64 { unsafe { sc_d_impl(cpu, arena, addr, val, pc) } }
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_sc_w_sparse(cpu: *mut Cpu64, arena: *mut SparsePages, addr: u64, val: u64, pc: u64) -> u64 { unsafe { sc_w_impl(cpu, arena, addr, val, pc) } }
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_sc_d_sparse(cpu: *mut Cpu64, arena: *mut SparsePages, addr: u64, val: u64, pc: u64) -> u64 { unsafe { sc_d_impl(cpu, arena, addr, val, pc) } }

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
#[inline]
unsafe fn amo_w_impl<M: GuestMemory>(cpu: *mut Cpu64, arena: *mut M, addr: u64, rs2_val: u64, op_id: u64, pc: u64) -> u64 {
    if addr & 0x3 != 0 {
        unsafe { record_fault(cpu, Trap::MisalignedStore { pc, addr }) };
        return 0;
    }
    let a = unsafe { &mut *arena };
    let old = match a.read_u32(addr) {
        Ok(v) => v,
        Err(f) => { unsafe { record_fault(cpu, load_trap(pc, addr, f)) }; return 0; }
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
        _ => 0,
    };
    if let Err(f) = a.write_u32(addr, new_val) {
        unsafe { record_fault(cpu, store_trap(pc, addr, f)) };
        return 0;
    }
    unsafe { (*cpu).invalidate_reservation_if_overlaps(addr, 4) };
    old as i32 as i64 as u64
}

#[inline]
unsafe fn amo_d_impl<M: GuestMemory>(cpu: *mut Cpu64, arena: *mut M, addr: u64, rs2_val: u64, op_id: u64, pc: u64) -> u64 {
    if addr & 0x7 != 0 {
        unsafe { record_fault(cpu, Trap::MisalignedStore { pc, addr }) };
        return 0;
    }
    let a = unsafe { &mut *arena };
    let old = match a.read_u64(addr) {
        Ok(v) => v,
        Err(f) => { unsafe { record_fault(cpu, load_trap(pc, addr, f)) }; return 0; }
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

#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_amo_w(cpu: *mut Cpu64, arena: *mut ContigArena, addr: u64, rs2_val: u64, op_id: u64, pc: u64) -> u64 { unsafe { amo_w_impl(cpu, arena, addr, rs2_val, op_id, pc) } }
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_amo_d(cpu: *mut Cpu64, arena: *mut ContigArena, addr: u64, rs2_val: u64, op_id: u64, pc: u64) -> u64 { unsafe { amo_d_impl(cpu, arena, addr, rs2_val, op_id, pc) } }
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_amo_w_sparse(cpu: *mut Cpu64, arena: *mut SparsePages, addr: u64, rs2_val: u64, op_id: u64, pc: u64) -> u64 { unsafe { amo_w_impl(cpu, arena, addr, rs2_val, op_id, pc) } }
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_amo_d_sparse(cpu: *mut Cpu64, arena: *mut SparsePages, addr: u64, rs2_val: u64, op_id: u64, pc: u64) -> u64 { unsafe { amo_d_impl(cpu, arena, addr, rs2_val, op_id, pc) } }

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

pub fn addr_lr_w() -> usize { jit_lr_w as *const () as usize }
pub fn addr_lr_d() -> usize { jit_lr_d as *const () as usize }
pub fn addr_sc_w() -> usize { jit_sc_w as *const () as usize }
pub fn addr_sc_d() -> usize { jit_sc_d as *const () as usize }
pub fn addr_amo_w() -> usize { jit_amo_w as *const () as usize }
pub fn addr_amo_d() -> usize { jit_amo_d as *const () as usize }

pub fn addr_lr_w_sparse() -> usize { jit_lr_w_sparse as *const () as usize }
pub fn addr_lr_d_sparse() -> usize { jit_lr_d_sparse as *const () as usize }
pub fn addr_sc_w_sparse() -> usize { jit_sc_w_sparse as *const () as usize }
pub fn addr_sc_d_sparse() -> usize { jit_sc_d_sparse as *const () as usize }
pub fn addr_amo_w_sparse() -> usize { jit_amo_w_sparse as *const () as usize }
pub fn addr_amo_d_sparse() -> usize { jit_amo_d_sparse as *const () as usize }

// ---- M10.3 F/D floating-point dispatch helper.
//
// Instead of bespoke helpers for every RV64F/D op (50+ in total),
// the JIT routes every FP instruction through a single dispatcher:
// pass an opcode tag plus packed operand bytes (rd, rs1, rs2, rs3)
// plus the memory-immediate (for Flw/Fsw/Fld/Fsd), re-build the
// canonical `Instr` enum in the helper, and call into the existing
// interp's `step_with_instr` to execute it. This delegates *all*
// the fiddly FP semantics — NaN-boxing, rounding modes, exception-
// flag accumulation, conversion saturation — to the interp, which
// has the tested implementation already. (Native FP emission can
// land as M10.3b once the correctness path is in place.)
//
// The helper saves and restores `cpu.pc` and `cpu.instret` across
// the call because the interp's `execute` advances both, and the
// JIT manages those itself. Memory faults from `Flw/Fsw/Fld/Fsd`
// propagate via the normal `cpu.jit_fault` + `pending_trap` path.

// FP op tags — kept in numeric order so binary-search-style match
// arms in the dispatcher stay compact. Stable values; emitted into
// the JIT byte stream as `mov_u64` immediates.
pub const FOP_FLW: u32 = 0x10;
pub const FOP_FLD: u32 = 0x11;
pub const FOP_FSW: u32 = 0x12;
pub const FOP_FSD: u32 = 0x13;

pub const FOP_FADD_S: u32 = 0x20;
pub const FOP_FSUB_S: u32 = 0x21;
pub const FOP_FMUL_S: u32 = 0x22;
pub const FOP_FDIV_S: u32 = 0x23;
pub const FOP_FSQRT_S: u32 = 0x24;
pub const FOP_FMIN_S: u32 = 0x25;
pub const FOP_FMAX_S: u32 = 0x26;
pub const FOP_FSGNJ_S: u32 = 0x27;
pub const FOP_FSGNJN_S: u32 = 0x28;
pub const FOP_FSGNJX_S: u32 = 0x29;
pub const FOP_FMADD_S: u32 = 0x2a;
pub const FOP_FMSUB_S: u32 = 0x2b;
pub const FOP_FNMADD_S: u32 = 0x2c;
pub const FOP_FNMSUB_S: u32 = 0x2d;
pub const FOP_FCVT_W_S: u32 = 0x2e;
pub const FOP_FCVT_WU_S: u32 = 0x2f;
pub const FOP_FCVT_L_S: u32 = 0x30;
pub const FOP_FCVT_LU_S: u32 = 0x31;
pub const FOP_FCVT_S_W: u32 = 0x32;
pub const FOP_FCVT_S_WU: u32 = 0x33;
pub const FOP_FCVT_S_L: u32 = 0x34;
pub const FOP_FCVT_S_LU: u32 = 0x35;
pub const FOP_FMV_X_W: u32 = 0x36;
pub const FOP_FMV_W_X: u32 = 0x37;
pub const FOP_FEQ_S: u32 = 0x38;
pub const FOP_FLT_S: u32 = 0x39;
pub const FOP_FLE_S: u32 = 0x3a;
pub const FOP_FCLASS_S: u32 = 0x3b;

pub const FOP_FADD_D: u32 = 0x50;
pub const FOP_FSUB_D: u32 = 0x51;
pub const FOP_FMUL_D: u32 = 0x52;
pub const FOP_FDIV_D: u32 = 0x53;
pub const FOP_FSQRT_D: u32 = 0x54;
pub const FOP_FMIN_D: u32 = 0x55;
pub const FOP_FMAX_D: u32 = 0x56;
pub const FOP_FSGNJ_D: u32 = 0x57;
pub const FOP_FSGNJN_D: u32 = 0x58;
pub const FOP_FSGNJX_D: u32 = 0x59;
pub const FOP_FMADD_D: u32 = 0x5a;
pub const FOP_FMSUB_D: u32 = 0x5b;
pub const FOP_FNMADD_D: u32 = 0x5c;
pub const FOP_FNMSUB_D: u32 = 0x5d;
pub const FOP_FCVT_W_D: u32 = 0x5e;
pub const FOP_FCVT_WU_D: u32 = 0x5f;
pub const FOP_FCVT_L_D: u32 = 0x60;
pub const FOP_FCVT_LU_D: u32 = 0x61;
pub const FOP_FCVT_D_W: u32 = 0x62;
pub const FOP_FCVT_D_WU: u32 = 0x63;
pub const FOP_FCVT_D_L: u32 = 0x64;
pub const FOP_FCVT_D_LU: u32 = 0x65;
pub const FOP_FCVT_S_D: u32 = 0x66;
pub const FOP_FCVT_D_S: u32 = 0x67;
pub const FOP_FMV_X_D: u32 = 0x68;
pub const FOP_FMV_D_X: u32 = 0x69;
pub const FOP_FEQ_D: u32 = 0x6a;
pub const FOP_FLT_D: u32 = 0x6b;
pub const FOP_FLE_D: u32 = 0x6c;
pub const FOP_FCLASS_D: u32 = 0x6d;

/// Pack `rd/rs1/rs2/rs3` into a single u32 the JIT can materialize
/// with one `mov_u64` and the helper can unpack with masks.
#[inline]
fn unpack_regs(packed: u32) -> (u8, u8, u8, u8) {
    let rd = ((packed >> 24) & 0xff) as u8;
    let rs1 = ((packed >> 16) & 0xff) as u8;
    let rs2 = ((packed >> 8) & 0xff) as u8;
    let rs3 = (packed & 0xff) as u8;
    (rd, rs1, rs2, rs3)
}

/// Reconstruct the `Instr` from `op_id` and the unpacked operands.
/// Returns `Instr::Illegal` for tags this dispatcher doesn't know
/// about — the interp will trap, which surfaces a clear failure
/// mode if the JIT ever emits a stale tag.
fn rebuild_fp_instr(op_id: u32, regs: u32, imm: i64) -> Instr {
    let (rd, rs1, rs2, rs3) = unpack_regs(regs);
    match op_id {
        FOP_FLW => Instr::Flw { rd, rs1, imm },
        FOP_FLD => Instr::Fld { rd, rs1, imm },
        FOP_FSW => Instr::Fsw { rs1, rs2, imm },
        FOP_FSD => Instr::Fsd { rs1, rs2, imm },

        FOP_FADD_S => Instr::FaddS { rd, rs1, rs2 },
        FOP_FSUB_S => Instr::FsubS { rd, rs1, rs2 },
        FOP_FMUL_S => Instr::FmulS { rd, rs1, rs2 },
        FOP_FDIV_S => Instr::FdivS { rd, rs1, rs2 },
        FOP_FSQRT_S => Instr::FsqrtS { rd, rs1 },
        FOP_FMIN_S => Instr::FminS { rd, rs1, rs2 },
        FOP_FMAX_S => Instr::FmaxS { rd, rs1, rs2 },
        FOP_FSGNJ_S => Instr::FsgnjS { rd, rs1, rs2 },
        FOP_FSGNJN_S => Instr::FsgnjnS { rd, rs1, rs2 },
        FOP_FSGNJX_S => Instr::FsgnjxS { rd, rs1, rs2 },
        FOP_FMADD_S => Instr::FmaddS { rd, rs1, rs2, rs3 },
        FOP_FMSUB_S => Instr::FmsubS { rd, rs1, rs2, rs3 },
        FOP_FNMADD_S => Instr::FnmaddS { rd, rs1, rs2, rs3 },
        FOP_FNMSUB_S => Instr::FnmsubS { rd, rs1, rs2, rs3 },
        FOP_FCVT_W_S => Instr::FcvtWS { rd, rs1 },
        FOP_FCVT_WU_S => Instr::FcvtWuS { rd, rs1 },
        FOP_FCVT_L_S => Instr::FcvtLS { rd, rs1 },
        FOP_FCVT_LU_S => Instr::FcvtLuS { rd, rs1 },
        FOP_FCVT_S_W => Instr::FcvtSW { rd, rs1 },
        FOP_FCVT_S_WU => Instr::FcvtSWu { rd, rs1 },
        FOP_FCVT_S_L => Instr::FcvtSL { rd, rs1 },
        FOP_FCVT_S_LU => Instr::FcvtSLu { rd, rs1 },
        FOP_FMV_X_W => Instr::FmvXW { rd, rs1 },
        FOP_FMV_W_X => Instr::FmvWX { rd, rs1 },
        FOP_FEQ_S => Instr::FeqS { rd, rs1, rs2 },
        FOP_FLT_S => Instr::FltS { rd, rs1, rs2 },
        FOP_FLE_S => Instr::FleS { rd, rs1, rs2 },
        FOP_FCLASS_S => Instr::FclassS { rd, rs1 },

        FOP_FADD_D => Instr::FaddD { rd, rs1, rs2 },
        FOP_FSUB_D => Instr::FsubD { rd, rs1, rs2 },
        FOP_FMUL_D => Instr::FmulD { rd, rs1, rs2 },
        FOP_FDIV_D => Instr::FdivD { rd, rs1, rs2 },
        FOP_FSQRT_D => Instr::FsqrtD { rd, rs1 },
        FOP_FMIN_D => Instr::FminD { rd, rs1, rs2 },
        FOP_FMAX_D => Instr::FmaxD { rd, rs1, rs2 },
        FOP_FSGNJ_D => Instr::FsgnjD { rd, rs1, rs2 },
        FOP_FSGNJN_D => Instr::FsgnjnD { rd, rs1, rs2 },
        FOP_FSGNJX_D => Instr::FsgnjxD { rd, rs1, rs2 },
        FOP_FMADD_D => Instr::FmaddD { rd, rs1, rs2, rs3 },
        FOP_FMSUB_D => Instr::FmsubD { rd, rs1, rs2, rs3 },
        FOP_FNMADD_D => Instr::FnmaddD { rd, rs1, rs2, rs3 },
        FOP_FNMSUB_D => Instr::FnmsubD { rd, rs1, rs2, rs3 },
        FOP_FCVT_W_D => Instr::FcvtWD { rd, rs1 },
        FOP_FCVT_WU_D => Instr::FcvtWuD { rd, rs1 },
        FOP_FCVT_L_D => Instr::FcvtLD { rd, rs1 },
        FOP_FCVT_LU_D => Instr::FcvtLuD { rd, rs1 },
        FOP_FCVT_D_W => Instr::FcvtDW { rd, rs1 },
        FOP_FCVT_D_WU => Instr::FcvtDWu { rd, rs1 },
        FOP_FCVT_D_L => Instr::FcvtDL { rd, rs1 },
        FOP_FCVT_D_LU => Instr::FcvtDLu { rd, rs1 },
        FOP_FCVT_S_D => Instr::FcvtSD { rd, rs1 },
        FOP_FCVT_D_S => Instr::FcvtDS { rd, rs1 },
        FOP_FMV_X_D => Instr::FmvXD { rd, rs1 },
        FOP_FMV_D_X => Instr::FmvDX { rd, rs1 },
        FOP_FEQ_D => Instr::FeqD { rd, rs1, rs2 },
        FOP_FLT_D => Instr::FltD { rd, rs1, rs2 },
        FOP_FLE_D => Instr::FleD { rd, rs1, rs2 },
        FOP_FCLASS_D => Instr::FclassD { rd, rs1 },

        _ => Instr::Illegal,
    }
}

#[inline]
unsafe fn fp_step_impl<M: GuestMemory>(
    cpu: *mut Cpu64,
    arena: *mut M,
    op_id: u32,
    regs: u32,
    imm: u64,
    pc: u64,
) -> u64 {
    let cpu_ref = unsafe { &mut *cpu };
    let arena_ref = unsafe { &mut *arena };
    let saved_pc = cpu_ref.pc;
    let saved_instret = cpu_ref.instret;
    let instr = rebuild_fp_instr(op_id, regs, imm as i64);
    let outcome = step_with_instr(cpu_ref, arena_ref, pc, instr, 4);
    cpu_ref.pc = saved_pc;
    cpu_ref.instret = saved_instret;
    if let StepOutcome::Trapped(trap) = outcome {
        cpu_ref.jit_fault = 1;
        cpu_ref.pending_trap = Some(trap);
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_fp_step(cpu: *mut Cpu64, arena: *mut ContigArena, op_id: u32, regs: u32, imm: u64, pc: u64) -> u64 {
    unsafe { fp_step_impl(cpu, arena, op_id, regs, imm, pc) }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_fp_step_sparse(cpu: *mut Cpu64, arena: *mut SparsePages, op_id: u32, regs: u32, imm: u64, pc: u64) -> u64 {
    unsafe { fp_step_impl(cpu, arena, op_id, regs, imm, pc) }
}

pub fn addr_fp_step() -> usize { jit_fp_step as *const () as usize }
pub fn addr_fp_step_sparse() -> usize { jit_fp_step_sparse as *const () as usize }

/// Pack `(rd, rs1, rs2, rs3)` for the `regs` arg of `jit_fp_step`.
#[inline]
#[must_use]
pub fn pack_regs(rd: u8, rs1: u8, rs2: u8, rs3: u8) -> u32 {
    (u32::from(rd) << 24) | (u32::from(rs1) << 16) | (u32::from(rs2) << 8) | u32::from(rs3)
}

// ---- M10.5 CSR + privileged-system dispatch.
//
// Same interp-delegation trick as the FP dispatcher: a single
// helper rebuilds the canonical `Instr` from a tag + packed
// operands and runs it through `step_with_instr`. The CSR variants
// share one helper; MRET/SRET get tiny per-op helpers because
// they're terminators whose semantics are just "set cpu.pc =
// cpu.read_csr(mepc-or-sepc)" — no need to drag the full interp
// dispatch in for that.
//
// Wfi is a single-hart no-op and emits nothing — the JIT codegen
// arm just returns `Straight` without calling any helper.

// CSR op tags.
pub const COP_CSRRW: u32 = 0x80;
pub const COP_CSRRS: u32 = 0x81;
pub const COP_CSRRC: u32 = 0x82;
pub const COP_CSRRWI: u32 = 0x83;
pub const COP_CSRRSI: u32 = 0x84;
pub const COP_CSRRCI: u32 = 0x85;

/// Rebuild a CSR `Instr` from its tag + packed operands.
fn rebuild_csr_instr(op_id: u32, regs: u32, csr: u16) -> Instr {
    let (rd, rs1_or_uimm, _, _) = unpack_regs(regs);
    match op_id {
        COP_CSRRW => Instr::Csrrw { rd, rs1: rs1_or_uimm, csr },
        COP_CSRRS => Instr::Csrrs { rd, rs1: rs1_or_uimm, csr },
        COP_CSRRC => Instr::Csrrc { rd, rs1: rs1_or_uimm, csr },
        COP_CSRRWI => Instr::Csrrwi { rd, uimm: rs1_or_uimm, csr },
        COP_CSRRSI => Instr::Csrrsi { rd, uimm: rs1_or_uimm, csr },
        COP_CSRRCI => Instr::Csrrci { rd, uimm: rs1_or_uimm, csr },
        _ => Instr::Illegal,
    }
}

#[inline]
unsafe fn csr_step_impl<M: GuestMemory>(
    cpu: *mut Cpu64,
    arena: *mut M,
    op_id: u32,
    regs: u32,
    csr: u32,
    pc: u64,
) -> u64 {
    let cpu_ref = unsafe { &mut *cpu };
    let arena_ref = unsafe { &mut *arena };
    let saved_pc = cpu_ref.pc;
    let saved_instret = cpu_ref.instret;
    let instr = rebuild_csr_instr(op_id, regs, csr as u16);
    let outcome = step_with_instr(cpu_ref, arena_ref, pc, instr, 4);
    cpu_ref.pc = saved_pc;
    cpu_ref.instret = saved_instret;
    if let StepOutcome::Trapped(trap) = outcome {
        cpu_ref.jit_fault = 1;
        cpu_ref.pending_trap = Some(trap);
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_csr_step(cpu: *mut Cpu64, arena: *mut ContigArena, op_id: u32, regs: u32, csr: u32, pc: u64) -> u64 {
    unsafe { csr_step_impl(cpu, arena, op_id, regs, csr, pc) }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_csr_step_sparse(cpu: *mut Cpu64, arena: *mut SparsePages, op_id: u32, regs: u32, csr: u32, pc: u64) -> u64 {
    unsafe { csr_step_impl(cpu, arena, op_id, regs, csr, pc) }
}

/// MRET: cpu.pc = cpu.read_csr(0x341 = mepc). No restore of pc —
/// the whole point is to change it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_mret(cpu: *mut Cpu64) -> u64 {
    let cpu_ref = unsafe { &mut *cpu };
    cpu_ref.pc = cpu_ref.read_csr(0x341);
    0
}

/// SRET: cpu.pc = cpu.read_csr(0x141 = sepc).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_sret(cpu: *mut Cpu64) -> u64 {
    let cpu_ref = unsafe { &mut *cpu };
    cpu_ref.pc = cpu_ref.read_csr(0x141);
    0
}

pub fn addr_csr_step() -> usize { jit_csr_step as *const () as usize }
pub fn addr_csr_step_sparse() -> usize { jit_csr_step_sparse as *const () as usize }
pub fn addr_mret() -> usize { jit_mret as *const () as usize }
pub fn addr_sret() -> usize { jit_sret as *const () as usize }

// Suppress dead-code warning when the JIT codegen module isn't built
// (non-aarch64 hosts).
#[allow(dead_code)]
fn _force_keep() {
    let _ = (
        addr_load_u8 as *const () as usize, addr_load_u16 as *const () as usize,
        addr_load_u32 as *const () as usize, addr_load_u64 as *const () as usize,
        addr_store_u8 as *const () as usize, addr_store_u16 as *const () as usize,
        addr_store_u32 as *const () as usize, addr_store_u64 as *const () as usize,
        addr_lr_w as *const () as usize, addr_lr_d as *const () as usize,
        addr_sc_w as *const () as usize, addr_sc_d as *const () as usize,
        addr_amo_w as *const () as usize, addr_amo_d as *const () as usize,
        addr_fp_step as *const () as usize,
        addr_csr_step as *const () as usize, addr_mret as *const () as usize, addr_sret as *const () as usize,
        // SparsePages variants
        addr_load_u8_sparse as *const () as usize, addr_load_u16_sparse as *const () as usize,
        addr_load_u32_sparse as *const () as usize, addr_load_u64_sparse as *const () as usize,
        addr_store_u8_sparse as *const () as usize, addr_store_u16_sparse as *const () as usize,
        addr_store_u32_sparse as *const () as usize, addr_store_u64_sparse as *const () as usize,
        addr_lr_w_sparse as *const () as usize, addr_lr_d_sparse as *const () as usize,
        addr_sc_w_sparse as *const () as usize, addr_sc_d_sparse as *const () as usize,
        addr_amo_w_sparse as *const () as usize, addr_amo_d_sparse as *const () as usize,
        addr_fp_step_sparse as *const () as usize, addr_csr_step_sparse as *const () as usize,
    );
}
