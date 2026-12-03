//! `extern "C"` functions that compiled guest code calls for work it does not
//! emit inline.
//!
//! Native code calls a helper through an absolute address obtained from the
//! matching `addr_*` function (x86-64: `mov rax, imm64; call rax`; AArch64:
//! address materialized in a register, then `blr`). Every memory-touching
//! helper exists twice: `jit_*` takes a [`ContigArena`] and `jit_*_sparse`
//! takes [`SparsePages`]. The backend chosen at compile time decides which
//! address is embedded, so a block only ever passes the memory type its
//! helpers expect.
//!
//! | Guest operation | Helpers |
//! |-----------------|---------|
//! | Integer loads and stores that miss the inline fast path | `jit_load_u{8,16,32,64}`, `jit_store_u{8,16,32,64}` |
//! | `lr.w`/`lr.d`, `sc.w`/`sc.d` | [`jit_lr_w`], [`jit_lr_d`], [`jit_sc_w`], [`jit_sc_d`] |
//! | `amo*.w`/`amo*.d` | [`jit_amo_w`], [`jit_amo_d`] with an `AMO_*` tag |
//! | RV64F/D instructions | [`jit_fp_step`] with an `FOP_*` tag |
//! | Zicsr instructions | [`jit_csr_step`] with a `COP_*` tag |
//! | `mret`, `sret` | [`jit_mret`], [`jit_sret`] |
//!
//! # Calling convention
//!
//! Helpers use the host C ABI and return a `u64` in the integer return
//! register. Arguments are `cpu`, then `arena`, then operation-specific
//! values, with the guest PC of the instruction last. [`jit_mret`] and
//! [`jit_sret`] take only `cpu`. The `AMO_*`, `FOP_*`, and `COP_*` values
//! are embedded in emitted code as immediates and must stay stable.
//!
//! # Fault reporting
//!
//! When a guest access fails, a helper sets `cpu.jit_fault` to 1, stores the
//! trap in `cpu.pending_trap`, and returns the placeholder value documented
//! on that helper. A [`MemFault::Misaligned`] becomes
//! `Trap::MisalignedLoad`/`Trap::MisalignedStore`; every other memory fault
//! becomes `Trap::LoadFault`/`Trap::StoreFault`. The `pc` in the trap is the
//! `pc` argument. Guest memory is not modified by a failed access.
//!
//! After a helper that can fault, native code tests `cpu.jit_fault` and, if
//! it is non-zero, writes back guest state and returns `STOP_FAULT` (the
//! x86-64 backend also sets `cpu.pc = pc`). The runtime then takes the trap
//! with [`Cpu64::take_pending_trap`].
//!
//! # Safety contract
//!
//! Every `unsafe extern "C"` helper requires, for the duration of the call:
//!
//! - `cpu` points to a valid, initialized [`Cpu64`], and nothing else reads or
//!   writes that `Cpu64` while the helper runs.
//! - `arena` (where present) points to a valid value of exactly the type in
//!   the signature, and nothing else reads or writes it while the helper
//!   runs. Load helpers take `*const` and do not modify guest memory (a
//!   [`SparsePages`] read may update its interior-mutable lookup cache); the
//!   others may write.
//! - Tag arguments (`op_id`) come from the constants in this module. Unknown
//!   tags do not cause undefined behavior; their results are documented per
//!   helper.
//!
//! The runtime meets the first two conditions by deriving both pointers from
//! `&mut` borrows it holds across the native call. A panic inside a helper
//! aborts the process, because it cannot unwind through the `extern "C"`
//! boundary.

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
    match a.write_u8(addr, val as u8) {
        // A completed store clears an overlapping LR reservation, as in
        // the interpreter.
        Ok(()) => unsafe { (*cpu).invalidate_reservation_if_overlaps(addr, 1) },
        Err(f) => unsafe { record_fault(cpu, store_trap(pc, addr, f)) },
    }
    0
}
#[inline]
unsafe fn store_u16_impl<M: GuestMemory>(cpu: *mut Cpu64, arena: *mut M, addr: u64, val: u64, pc: u64) -> u64 {
    let a = unsafe { &mut *arena };
    match a.write_u16(addr, val as u16) {
        // A completed store clears an overlapping LR reservation, as in
        // the interpreter.
        Ok(()) => unsafe { (*cpu).invalidate_reservation_if_overlaps(addr, 2) },
        Err(f) => unsafe { record_fault(cpu, store_trap(pc, addr, f)) },
    }
    0
}
#[inline]
unsafe fn store_u32_impl<M: GuestMemory>(cpu: *mut Cpu64, arena: *mut M, addr: u64, val: u64, pc: u64) -> u64 {
    let a = unsafe { &mut *arena };
    match a.write_u32(addr, val as u32) {
        // A completed store clears an overlapping LR reservation, as in
        // the interpreter.
        Ok(()) => unsafe { (*cpu).invalidate_reservation_if_overlaps(addr, 4) },
        Err(f) => unsafe { record_fault(cpu, store_trap(pc, addr, f)) },
    }
    0
}
#[inline]
unsafe fn store_u64_impl<M: GuestMemory>(cpu: *mut Cpu64, arena: *mut M, addr: u64, val: u64, pc: u64) -> u64 {
    let a = unsafe { &mut *arena };
    match a.write_u64(addr, val) {
        // A completed store clears an overlapping LR reservation, as in
        // the interpreter.
        Ok(()) => unsafe { (*cpu).invalidate_reservation_if_overlaps(addr, 8) },
        Err(f) => unsafe { record_fault(cpu, store_trap(pc, addr, f)) },
    }
    0
}

// ContigArena extern wrappers.
/// Read the byte at guest address `addr` from a [`ContigArena`].
///
/// Returns the value zero-extended to 64 bits. Native code applies sign
/// extension afterwards for the signed load forms. On a fault returns 0 and
/// records `LoadFault` or `MisalignedLoad` at `pc`.
///
/// # Safety
///
/// `cpu` and `arena` must satisfy the [helper safety
/// contract](crate::helpers#safety-contract).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_load_u8(cpu: *mut Cpu64, arena: *const ContigArena, addr: u64, pc: u64) -> u64 { unsafe { load_u8_impl(cpu, arena, addr, pc) } }
/// Read the halfword at guest address `addr` from a [`ContigArena`].
///
/// Returns the value zero-extended to 64 bits. Native code applies sign
/// extension afterwards for the signed load forms. The address must be 2-byte
/// aligned. On a fault returns 0 and records `LoadFault` or `MisalignedLoad` at
/// `pc`.
///
/// # Safety
///
/// `cpu` and `arena` must satisfy the [helper safety
/// contract](crate::helpers#safety-contract).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_load_u16(cpu: *mut Cpu64, arena: *const ContigArena, addr: u64, pc: u64) -> u64 { unsafe { load_u16_impl(cpu, arena, addr, pc) } }
/// Read the word at guest address `addr` from a [`ContigArena`].
///
/// Returns the value zero-extended to 64 bits. Native code applies sign
/// extension afterwards for the signed load forms. The address must be 4-byte
/// aligned. On a fault returns 0 and records `LoadFault` or `MisalignedLoad` at
/// `pc`.
///
/// # Safety
///
/// `cpu` and `arena` must satisfy the [helper safety
/// contract](crate::helpers#safety-contract).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_load_u32(cpu: *mut Cpu64, arena: *const ContigArena, addr: u64, pc: u64) -> u64 { unsafe { load_u32_impl(cpu, arena, addr, pc) } }
/// Read the doubleword at guest address `addr` from a [`ContigArena`].
///
/// Returns the value. The address must be 8-byte aligned. On a fault returns 0
/// and records `LoadFault` or `MisalignedLoad` at `pc`.
///
/// # Safety
///
/// `cpu` and `arena` must satisfy the [helper safety
/// contract](crate::helpers#safety-contract).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_load_u64(cpu: *mut Cpu64, arena: *const ContigArena, addr: u64, pc: u64) -> u64 { unsafe { load_u64_impl(cpu, arena, addr, pc) } }
/// Write the low 8 bits of `val` to guest address `addr` in a [`ContigArena`].
///
/// Always returns 0. A completed store clears an LR reservation that it
/// overlaps. On a fault memory is unchanged and the helper
/// records `StoreFault` or `MisalignedStore` at `pc`.
///
/// # Safety
///
/// `cpu` and `arena` must satisfy the [helper safety
/// contract](crate::helpers#safety-contract).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_store_u8(cpu: *mut Cpu64, arena: *mut ContigArena, addr: u64, val: u64, pc: u64) -> u64 { unsafe { store_u8_impl(cpu, arena, addr, val, pc) } }
/// Write the low 16 bits of `val` to guest address `addr` in a [`ContigArena`].
///
/// Always returns 0. A completed store clears an LR reservation that it
/// overlaps. The address must be 2-byte aligned. On a fault memory is
/// unchanged and the helper records `StoreFault` or `MisalignedStore` at `pc`.
///
/// # Safety
///
/// `cpu` and `arena` must satisfy the [helper safety
/// contract](crate::helpers#safety-contract).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_store_u16(cpu: *mut Cpu64, arena: *mut ContigArena, addr: u64, val: u64, pc: u64) -> u64 { unsafe { store_u16_impl(cpu, arena, addr, val, pc) } }
/// Write the low 32 bits of `val` to guest address `addr` in a [`ContigArena`].
///
/// Always returns 0. A completed store clears an LR reservation that it
/// overlaps. The address must be 4-byte aligned. On a fault memory is
/// unchanged and the helper records `StoreFault` or `MisalignedStore` at `pc`.
///
/// # Safety
///
/// `cpu` and `arena` must satisfy the [helper safety
/// contract](crate::helpers#safety-contract).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_store_u32(cpu: *mut Cpu64, arena: *mut ContigArena, addr: u64, val: u64, pc: u64) -> u64 { unsafe { store_u32_impl(cpu, arena, addr, val, pc) } }
/// Write all 64 bits of `val` to guest address `addr` in a [`ContigArena`].
///
/// Always returns 0. A completed store clears an LR reservation that it
/// overlaps. The address must be 8-byte aligned. On a fault memory is
/// unchanged and the helper records `StoreFault` or `MisalignedStore` at `pc`.
///
/// # Safety
///
/// `cpu` and `arena` must satisfy the [helper safety
/// contract](crate::helpers#safety-contract).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_store_u64(cpu: *mut Cpu64, arena: *mut ContigArena, addr: u64, val: u64, pc: u64) -> u64 { unsafe { store_u64_impl(cpu, arena, addr, val, pc) } }

// SparsePages extern wrappers.
/// Read the byte at guest address `addr` from a [`SparsePages`].
///
/// Returns the value zero-extended to 64 bits. Native code applies sign
/// extension afterwards for the signed load forms. On a fault returns 0 and
/// records `LoadFault` or `MisalignedLoad` at `pc`.
///
/// # Safety
///
/// `cpu` and `arena` must satisfy the [helper safety
/// contract](crate::helpers#safety-contract).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_load_u8_sparse(cpu: *mut Cpu64, arena: *const SparsePages, addr: u64, pc: u64) -> u64 { unsafe { load_u8_impl(cpu, arena, addr, pc) } }
/// Read the halfword at guest address `addr` from a [`SparsePages`].
///
/// Returns the value zero-extended to 64 bits. Native code applies sign
/// extension afterwards for the signed load forms. The address must be 2-byte
/// aligned. On a fault returns 0 and records `LoadFault` or `MisalignedLoad` at
/// `pc`.
///
/// # Safety
///
/// `cpu` and `arena` must satisfy the [helper safety
/// contract](crate::helpers#safety-contract).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_load_u16_sparse(cpu: *mut Cpu64, arena: *const SparsePages, addr: u64, pc: u64) -> u64 { unsafe { load_u16_impl(cpu, arena, addr, pc) } }
/// Read the word at guest address `addr` from a [`SparsePages`].
///
/// Returns the value zero-extended to 64 bits. Native code applies sign
/// extension afterwards for the signed load forms. The address must be 4-byte
/// aligned. On a fault returns 0 and records `LoadFault` or `MisalignedLoad` at
/// `pc`.
///
/// # Safety
///
/// `cpu` and `arena` must satisfy the [helper safety
/// contract](crate::helpers#safety-contract).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_load_u32_sparse(cpu: *mut Cpu64, arena: *const SparsePages, addr: u64, pc: u64) -> u64 { unsafe { load_u32_impl(cpu, arena, addr, pc) } }
/// Read the doubleword at guest address `addr` from a [`SparsePages`].
///
/// Returns the value. The address must be 8-byte aligned. On a fault returns 0
/// and records `LoadFault` or `MisalignedLoad` at `pc`.
///
/// # Safety
///
/// `cpu` and `arena` must satisfy the [helper safety
/// contract](crate::helpers#safety-contract).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_load_u64_sparse(cpu: *mut Cpu64, arena: *const SparsePages, addr: u64, pc: u64) -> u64 { unsafe { load_u64_impl(cpu, arena, addr, pc) } }
/// Write the low 8 bits of `val` to guest address `addr` in a [`SparsePages`].
///
/// Always returns 0. A completed store clears an LR reservation that it
/// overlaps. On a fault memory is unchanged and the helper
/// records `StoreFault` or `MisalignedStore` at `pc`.
///
/// # Safety
///
/// `cpu` and `arena` must satisfy the [helper safety
/// contract](crate::helpers#safety-contract).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_store_u8_sparse(cpu: *mut Cpu64, arena: *mut SparsePages, addr: u64, val: u64, pc: u64) -> u64 { unsafe { store_u8_impl(cpu, arena, addr, val, pc) } }
/// Write the low 16 bits of `val` to guest address `addr` in a [`SparsePages`].
///
/// Always returns 0. A completed store clears an LR reservation that it
/// overlaps. The address must be 2-byte aligned. On a fault memory is
/// unchanged and the helper records `StoreFault` or `MisalignedStore` at `pc`.
///
/// # Safety
///
/// `cpu` and `arena` must satisfy the [helper safety
/// contract](crate::helpers#safety-contract).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_store_u16_sparse(cpu: *mut Cpu64, arena: *mut SparsePages, addr: u64, val: u64, pc: u64) -> u64 { unsafe { store_u16_impl(cpu, arena, addr, val, pc) } }
/// Write the low 32 bits of `val` to guest address `addr` in a [`SparsePages`].
///
/// Always returns 0. A completed store clears an LR reservation that it
/// overlaps. The address must be 4-byte aligned. On a fault memory is
/// unchanged and the helper records `StoreFault` or `MisalignedStore` at `pc`.
///
/// # Safety
///
/// `cpu` and `arena` must satisfy the [helper safety
/// contract](crate::helpers#safety-contract).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_store_u32_sparse(cpu: *mut Cpu64, arena: *mut SparsePages, addr: u64, val: u64, pc: u64) -> u64 { unsafe { store_u32_impl(cpu, arena, addr, val, pc) } }
/// Write all 64 bits of `val` to guest address `addr` in a [`SparsePages`].
///
/// Always returns 0. A completed store clears an LR reservation that it
/// overlaps. The address must be 8-byte aligned. On a fault memory is
/// unchanged and the helper records `StoreFault` or `MisalignedStore` at `pc`.
///
/// # Safety
///
/// `cpu` and `arena` must satisfy the [helper safety
/// contract](crate::helpers#safety-contract).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_store_u64_sparse(cpu: *mut Cpu64, arena: *mut SparsePages, addr: u64, val: u64, pc: u64) -> u64 { unsafe { store_u64_impl(cpu, arena, addr, val, pc) } }

// ---- Helper address table — JIT codegen uses these to materialize
// absolute call targets (`call rax` on x86-64, `blr` on AArch64).

/// Address of [`jit_load_u8`] as a `usize`, for embedding in native code.
pub fn addr_load_u8()  -> usize { jit_load_u8 as *const ()  as usize }
/// Address of [`jit_load_u16`] as a `usize`, for embedding in native code.
pub fn addr_load_u16() -> usize { jit_load_u16 as *const () as usize }
/// Address of [`jit_load_u32`] as a `usize`, for embedding in native code.
pub fn addr_load_u32() -> usize { jit_load_u32 as *const () as usize }
/// Address of [`jit_load_u64`] as a `usize`, for embedding in native code.
pub fn addr_load_u64() -> usize { jit_load_u64 as *const () as usize }
/// Address of [`jit_store_u8`] as a `usize`, for embedding in native code.
pub fn addr_store_u8()  -> usize { jit_store_u8 as *const ()  as usize }
/// Address of [`jit_store_u16`] as a `usize`, for embedding in native code.
pub fn addr_store_u16() -> usize { jit_store_u16 as *const () as usize }
/// Address of [`jit_store_u32`] as a `usize`, for embedding in native code.
pub fn addr_store_u32() -> usize { jit_store_u32 as *const () as usize }
/// Address of [`jit_store_u64`] as a `usize`, for embedding in native code.
pub fn addr_store_u64() -> usize { jit_store_u64 as *const () as usize }

// SparsePages variants. The runtime selects between these and the
// ContigArena ones via `BackendKind` at JIT-compile time.
/// Address of [`jit_load_u8_sparse`] as a `usize`, for embedding in native
/// code.
pub fn addr_load_u8_sparse()  -> usize { jit_load_u8_sparse as *const ()  as usize }
/// Address of [`jit_load_u16_sparse`] as a `usize`, for embedding in native
/// code.
pub fn addr_load_u16_sparse() -> usize { jit_load_u16_sparse as *const () as usize }
/// Address of [`jit_load_u32_sparse`] as a `usize`, for embedding in native
/// code.
pub fn addr_load_u32_sparse() -> usize { jit_load_u32_sparse as *const () as usize }
/// Address of [`jit_load_u64_sparse`] as a `usize`, for embedding in native
/// code.
pub fn addr_load_u64_sparse() -> usize { jit_load_u64_sparse as *const () as usize }
/// Address of [`jit_store_u8_sparse`] as a `usize`, for embedding in native
/// code.
pub fn addr_store_u8_sparse()  -> usize { jit_store_u8_sparse as *const ()  as usize }
/// Address of [`jit_store_u16_sparse`] as a `usize`, for embedding in native
/// code.
pub fn addr_store_u16_sparse() -> usize { jit_store_u16_sparse as *const () as usize }
/// Address of [`jit_store_u32_sparse`] as a `usize`, for embedding in native
/// code.
pub fn addr_store_u32_sparse() -> usize { jit_store_u32_sparse as *const () as usize }
/// Address of [`jit_store_u64_sparse`] as a `usize`, for embedding in native
/// code.
pub fn addr_store_u64_sparse() -> usize { jit_store_u64_sparse as *const () as usize }

// ---- A-extension helpers.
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
            unsafe { (*cpu).set_reservation(Reservation { addr, size: 4 }) };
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
            unsafe { (*cpu).set_reservation(Reservation { addr, size: 8 }) };
            v
        }
        Err(f) => { unsafe { record_fault(cpu, load_trap(pc, addr, f)) }; 0 }
    }
}

/// `lr.w`: load from `addr` in a [`ContigArena`] and reserve it.
///
/// `addr` must be 4-byte aligned. On success sets `cpu.reservation` to `addr`
/// with size 4 and returns the loaded value sign-extended from 32 bits. On a
/// fault returns 0, leaves the reservation unchanged, and records
/// `MisalignedLoad` or `LoadFault` at `pc`.
///
/// # Safety
///
/// `cpu` and `arena` must satisfy the [helper safety
/// contract](crate::helpers#safety-contract).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_lr_w(cpu: *mut Cpu64, arena: *const ContigArena, addr: u64, pc: u64) -> u64 { unsafe { lr_w_impl(cpu, arena, addr, pc) } }
/// `lr.d`: load from `addr` in a [`ContigArena`] and reserve it.
///
/// `addr` must be 8-byte aligned. On success sets `cpu.reservation` to
/// `addr` with size 8 and returns the loaded value. On a
/// fault returns 0, leaves the reservation unchanged, and records
/// `MisalignedLoad` or `LoadFault` at `pc`.
///
/// # Safety
///
/// `cpu` and `arena` must satisfy the [helper safety
/// contract](crate::helpers#safety-contract).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_lr_d(cpu: *mut Cpu64, arena: *const ContigArena, addr: u64, pc: u64) -> u64 { unsafe { lr_d_impl(cpu, arena, addr, pc) } }
/// `lr.w`: load from `addr` in a [`SparsePages`] and reserve it.
///
/// `addr` must be 4-byte aligned. On success sets `cpu.reservation` to `addr`
/// with size 4 and returns the loaded value sign-extended from 32 bits. On a
/// fault returns 0, leaves the reservation unchanged, and records
/// `MisalignedLoad` or `LoadFault` at `pc`.
///
/// # Safety
///
/// `cpu` and `arena` must satisfy the [helper safety
/// contract](crate::helpers#safety-contract).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_lr_w_sparse(cpu: *mut Cpu64, arena: *const SparsePages, addr: u64, pc: u64) -> u64 { unsafe { lr_w_impl(cpu, arena, addr, pc) } }
/// `lr.d`: load from `addr` in a [`SparsePages`] and reserve it.
///
/// `addr` must be 8-byte aligned. On success sets `cpu.reservation` to
/// `addr` with size 8 and returns the loaded value. On a
/// fault returns 0, leaves the reservation unchanged, and records
/// `MisalignedLoad` or `LoadFault` at `pc`.
///
/// # Safety
///
/// `cpu` and `arena` must satisfy the [helper safety
/// contract](crate::helpers#safety-contract).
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
    if !valid {
        cpu_ref.clear_reservation();
        return 1;
    }
    let a = unsafe { &mut *arena };
    if let Err(f) = a.write_u32(addr, val as u32) {
        // As in the interpreter, a faulting SC traps with the reservation
        // still held.
        unsafe { record_fault(cpu, store_trap(pc, addr, f)) };
        return 1;
    }
    cpu_ref.clear_reservation();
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
    if !valid {
        cpu_ref.clear_reservation();
        return 1;
    }
    let a = unsafe { &mut *arena };
    if let Err(f) = a.write_u64(addr, val) {
        // As in the interpreter, a faulting SC traps with the reservation
        // still held.
        unsafe { record_fault(cpu, store_trap(pc, addr, f)) };
        return 1;
    }
    cpu_ref.clear_reservation();
    0
}

/// `sc.w`: store the low 32 bits of `val` to `addr` in a [`ContigArena`] if the
/// reservation matches.
///
/// If `addr` is not 4-byte aligned, records `MisalignedStore` at `pc`
/// and returns 1 without touching the reservation. If the reservation is
/// not for exactly `addr` with size 4, clears it and returns 1. Otherwise
/// stores, clears the reservation, and returns 0. A store fault records
/// `StoreFault` or `MisalignedStore` at `pc`, returns 1, and leaves the
/// reservation in place, as the interpreter does.
///
/// # Safety
///
/// `cpu` and `arena` must satisfy the [helper safety
/// contract](crate::helpers#safety-contract).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_sc_w(cpu: *mut Cpu64, arena: *mut ContigArena, addr: u64, val: u64, pc: u64) -> u64 { unsafe { sc_w_impl(cpu, arena, addr, val, pc) } }
/// `sc.d`: store `val` to `addr` in a [`ContigArena`] if the
/// reservation matches.
///
/// If `addr` is not 8-byte aligned, records `MisalignedStore` at `pc`
/// and returns 1 without touching the reservation. If the reservation is
/// not for exactly `addr` with size 8, clears it and returns 1. Otherwise
/// stores, clears the reservation, and returns 0. A store fault records
/// `StoreFault` or `MisalignedStore` at `pc`, returns 1, and leaves the
/// reservation in place, as the interpreter does.
///
/// # Safety
///
/// `cpu` and `arena` must satisfy the [helper safety
/// contract](crate::helpers#safety-contract).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_sc_d(cpu: *mut Cpu64, arena: *mut ContigArena, addr: u64, val: u64, pc: u64) -> u64 { unsafe { sc_d_impl(cpu, arena, addr, val, pc) } }
/// `sc.w`: store the low 32 bits of `val` to `addr` in a [`SparsePages`] if the
/// reservation matches.
///
/// If `addr` is not 4-byte aligned, records `MisalignedStore` at `pc`
/// and returns 1 without touching the reservation. If the reservation is
/// not for exactly `addr` with size 4, clears it and returns 1. Otherwise
/// stores, clears the reservation, and returns 0. A store fault records
/// `StoreFault` or `MisalignedStore` at `pc`, returns 1, and leaves the
/// reservation in place, as the interpreter does.
///
/// # Safety
///
/// `cpu` and `arena` must satisfy the [helper safety
/// contract](crate::helpers#safety-contract).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_sc_w_sparse(cpu: *mut Cpu64, arena: *mut SparsePages, addr: u64, val: u64, pc: u64) -> u64 { unsafe { sc_w_impl(cpu, arena, addr, val, pc) } }
/// `sc.d`: store `val` to `addr` in a [`SparsePages`] if the
/// reservation matches.
///
/// If `addr` is not 8-byte aligned, records `MisalignedStore` at `pc`
/// and returns 1 without touching the reservation. If the reservation is
/// not for exactly `addr` with size 8, clears it and returns 1. Otherwise
/// stores, clears the reservation, and returns 0. A store fault records
/// `StoreFault` or `MisalignedStore` at `pc`, returns 1, and leaves the
/// reservation in place, as the interpreter does.
///
/// # Safety
///
/// `cpu` and `arena` must satisfy the [helper safety
/// contract](crate::helpers#safety-contract).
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

/// `amo*.w`: read-modify-write the word at `addr` in a [`ContigArena`].
///
/// `op_id` is one of the `AMO_*` tags and selects the new value from the old
/// memory value and the low 32 bits of `rs2_val` (comparisons treat both as
/// 32-bit values); an unknown tag stores 0. On success invalidates any
/// reservation overlapping `[addr, addr + 4)` and returns the old value
/// sign-extended from 32 bits.
///
/// Returns 0 on every fault: a misaligned `addr` records `MisalignedStore`,
/// a failed read records `LoadFault` or `MisalignedLoad` (as the
/// interpreter does), and a failed write records `StoreFault` or
/// `MisalignedStore`, all at `pc`.
///
/// # Safety
///
/// `cpu` and `arena` must satisfy the [helper safety
/// contract](crate::helpers#safety-contract).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_amo_w(cpu: *mut Cpu64, arena: *mut ContigArena, addr: u64, rs2_val: u64, op_id: u64, pc: u64) -> u64 { unsafe { amo_w_impl(cpu, arena, addr, rs2_val, op_id, pc) } }
/// `amo*.d`: read-modify-write the doubleword at `addr` in a [`ContigArena`].
///
/// `op_id` is one of the `AMO_*` tags and selects the new value from the
/// old memory value and `rs2_val`; an unknown tag
/// stores 0. On success invalidates any reservation overlapping
/// `[addr, addr + 8)` and returns the old value.
///
/// Returns 0 on every fault: a misaligned `addr` records `MisalignedStore`,
/// a failed read records `LoadFault` or `MisalignedLoad` (as the
/// interpreter does), and a failed write records `StoreFault` or
/// `MisalignedStore`, all at `pc`.
///
/// # Safety
///
/// `cpu` and `arena` must satisfy the [helper safety
/// contract](crate::helpers#safety-contract).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_amo_d(cpu: *mut Cpu64, arena: *mut ContigArena, addr: u64, rs2_val: u64, op_id: u64, pc: u64) -> u64 { unsafe { amo_d_impl(cpu, arena, addr, rs2_val, op_id, pc) } }
/// `amo*.w`: read-modify-write the word at `addr` in a [`SparsePages`].
///
/// `op_id` is one of the `AMO_*` tags and selects the new value from the old
/// memory value and the low 32 bits of `rs2_val` (comparisons treat both as
/// 32-bit values); an unknown tag stores 0. On success invalidates any
/// reservation overlapping `[addr, addr + 4)` and returns the old value
/// sign-extended from 32 bits.
///
/// Returns 0 on every fault: a misaligned `addr` records `MisalignedStore`,
/// a failed read records `LoadFault` or `MisalignedLoad` (as the
/// interpreter does), and a failed write records `StoreFault` or
/// `MisalignedStore`, all at `pc`.
///
/// # Safety
///
/// `cpu` and `arena` must satisfy the [helper safety
/// contract](crate::helpers#safety-contract).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_amo_w_sparse(cpu: *mut Cpu64, arena: *mut SparsePages, addr: u64, rs2_val: u64, op_id: u64, pc: u64) -> u64 { unsafe { amo_w_impl(cpu, arena, addr, rs2_val, op_id, pc) } }
/// `amo*.d`: read-modify-write the doubleword at `addr` in a [`SparsePages`].
///
/// `op_id` is one of the `AMO_*` tags and selects the new value from the
/// old memory value and `rs2_val`; an unknown tag
/// stores 0. On success invalidates any reservation overlapping
/// `[addr, addr + 8)` and returns the old value.
///
/// Returns 0 on every fault: a misaligned `addr` records `MisalignedStore`,
/// a failed read records `LoadFault` or `MisalignedLoad` (as the
/// interpreter does), and a failed write records `StoreFault` or
/// `MisalignedStore`, all at `pc`.
///
/// # Safety
///
/// `cpu` and `arena` must satisfy the [helper safety
/// contract](crate::helpers#safety-contract).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_amo_d_sparse(cpu: *mut Cpu64, arena: *mut SparsePages, addr: u64, rs2_val: u64, op_id: u64, pc: u64) -> u64 { unsafe { amo_d_impl(cpu, arena, addr, rs2_val, op_id, pc) } }

// AMO `op_id` tags for `jit_amo_w`/`jit_amo_d`. Codegen embeds these as
// immediates, so the values must stay stable.
/// `amoswap` tag for [`jit_amo_w`] and [`jit_amo_d`]: the new value is `rs2`.
pub const AMO_SWAP: u64 = 0;
/// `amoadd` tag for [`jit_amo_w`] and [`jit_amo_d`]: the new value is `old +
/// rs2`, wrapping.
pub const AMO_ADD: u64 = 1;
/// `amoxor` tag for [`jit_amo_w`] and [`jit_amo_d`]: the new value is `old ^
/// rs2`.
pub const AMO_XOR: u64 = 2;
/// `amoand` tag for [`jit_amo_w`] and [`jit_amo_d`]: the new value is `old &
/// rs2`.
pub const AMO_AND: u64 = 3;
/// `amoor` tag for [`jit_amo_w`] and [`jit_amo_d`]: the new value is `old |
/// rs2`.
pub const AMO_OR: u64 = 4;
/// `amomin` tag for [`jit_amo_w`] and [`jit_amo_d`]: the new value is the
/// signed minimum of `old` and `rs2`.
pub const AMO_MIN_S: u64 = 5;
/// `amomax` tag for [`jit_amo_w`] and [`jit_amo_d`]: the new value is the
/// signed maximum of `old` and `rs2`.
pub const AMO_MAX_S: u64 = 6;
/// `amominu` tag for [`jit_amo_w`] and [`jit_amo_d`]: the new value is the
/// unsigned minimum of `old` and `rs2`.
pub const AMO_MIN_U: u64 = 7;
/// `amomaxu` tag for [`jit_amo_w`] and [`jit_amo_d`]: the new value is the
/// unsigned maximum of `old` and `rs2`.
pub const AMO_MAX_U: u64 = 8;

/// Address of [`jit_lr_w`] as a `usize`, for embedding in native code.
pub fn addr_lr_w() -> usize { jit_lr_w as *const () as usize }
/// Address of [`jit_lr_d`] as a `usize`, for embedding in native code.
pub fn addr_lr_d() -> usize { jit_lr_d as *const () as usize }
/// Address of [`jit_sc_w`] as a `usize`, for embedding in native code.
pub fn addr_sc_w() -> usize { jit_sc_w as *const () as usize }
/// Address of [`jit_sc_d`] as a `usize`, for embedding in native code.
pub fn addr_sc_d() -> usize { jit_sc_d as *const () as usize }
/// Address of [`jit_amo_w`] as a `usize`, for embedding in native code.
pub fn addr_amo_w() -> usize { jit_amo_w as *const () as usize }
/// Address of [`jit_amo_d`] as a `usize`, for embedding in native code.
pub fn addr_amo_d() -> usize { jit_amo_d as *const () as usize }

/// Address of [`jit_lr_w_sparse`] as a `usize`, for embedding in native code.
pub fn addr_lr_w_sparse() -> usize { jit_lr_w_sparse as *const () as usize }
/// Address of [`jit_lr_d_sparse`] as a `usize`, for embedding in native code.
pub fn addr_lr_d_sparse() -> usize { jit_lr_d_sparse as *const () as usize }
/// Address of [`jit_sc_w_sparse`] as a `usize`, for embedding in native code.
pub fn addr_sc_w_sparse() -> usize { jit_sc_w_sparse as *const () as usize }
/// Address of [`jit_sc_d_sparse`] as a `usize`, for embedding in native code.
pub fn addr_sc_d_sparse() -> usize { jit_sc_d_sparse as *const () as usize }
/// Address of [`jit_amo_w_sparse`] as a `usize`, for embedding in native code.
pub fn addr_amo_w_sparse() -> usize { jit_amo_w_sparse as *const () as usize }
/// Address of [`jit_amo_d_sparse`] as a `usize`, for embedding in native code.
pub fn addr_amo_d_sparse() -> usize { jit_amo_d_sparse as *const () as usize }

// ---- F/D floating-point dispatch helper.
//
// Instead of bespoke helpers for every RV64F/D op (50+ in total),
// the JIT can route FP instructions through a shared fallback dispatcher:
// pass an opcode tag plus packed operand bytes (rd, rs1, rs2, rs3)
// plus the memory-immediate (for Flw/Fsw/Fld/Fsd), re-build the
// canonical `Instr` enum in the helper, and call into the existing
// interp's `step_with_instr` to execute it. This delegates *all*
// the fiddly FP semantics — NaN-boxing, rounding modes, exception-
// flag accumulation, conversion saturation — to the interp, which
// provides the fallback implementation for operations without native emission.
//
// The helper saves and restores `cpu.pc` and `cpu.instret` across
// the call because the interp's `execute` advances both, and the
// JIT manages those itself. Memory faults from `Flw/Fsw/Fld/Fsd`
// propagate via the normal `cpu.jit_fault` + `pending_trap` path.

// FP op tags — kept in numeric order so binary-search-style match
// arms in the dispatcher stay compact. Stable values; emitted into
// the JIT byte stream as `mov_u64` immediates.
/// `op_id` for [`jit_fp_step`]: `flw rd, imm(rs1)`.
pub const FOP_FLW: u32 = 0x10;
/// `op_id` for [`jit_fp_step`]: `fld rd, imm(rs1)`.
pub const FOP_FLD: u32 = 0x11;
/// `op_id` for [`jit_fp_step`]: `fsw rs2, imm(rs1)`.
pub const FOP_FSW: u32 = 0x12;
/// `op_id` for [`jit_fp_step`]: `fsd rs2, imm(rs1)`.
pub const FOP_FSD: u32 = 0x13;

/// `op_id` for [`jit_fp_step`]: `fadd.s rd, rs1, rs2`.
pub const FOP_FADD_S: u32 = 0x20;
/// `op_id` for [`jit_fp_step`]: `fsub.s rd, rs1, rs2`.
pub const FOP_FSUB_S: u32 = 0x21;
/// `op_id` for [`jit_fp_step`]: `fmul.s rd, rs1, rs2`.
pub const FOP_FMUL_S: u32 = 0x22;
/// `op_id` for [`jit_fp_step`]: `fdiv.s rd, rs1, rs2`.
pub const FOP_FDIV_S: u32 = 0x23;
/// `op_id` for [`jit_fp_step`]: `fsqrt.s rd, rs1`.
pub const FOP_FSQRT_S: u32 = 0x24;
/// `op_id` for [`jit_fp_step`]: `fmin.s rd, rs1, rs2`.
pub const FOP_FMIN_S: u32 = 0x25;
/// `op_id` for [`jit_fp_step`]: `fmax.s rd, rs1, rs2`.
pub const FOP_FMAX_S: u32 = 0x26;
/// `op_id` for [`jit_fp_step`]: `fsgnj.s rd, rs1, rs2`.
pub const FOP_FSGNJ_S: u32 = 0x27;
/// `op_id` for [`jit_fp_step`]: `fsgnjn.s rd, rs1, rs2`.
pub const FOP_FSGNJN_S: u32 = 0x28;
/// `op_id` for [`jit_fp_step`]: `fsgnjx.s rd, rs1, rs2`.
pub const FOP_FSGNJX_S: u32 = 0x29;
/// `op_id` for [`jit_fp_step`]: `fmadd.s rd, rs1, rs2, rs3`.
pub const FOP_FMADD_S: u32 = 0x2a;
/// `op_id` for [`jit_fp_step`]: `fmsub.s rd, rs1, rs2, rs3`.
pub const FOP_FMSUB_S: u32 = 0x2b;
/// `op_id` for [`jit_fp_step`]: `fnmadd.s rd, rs1, rs2, rs3`.
pub const FOP_FNMADD_S: u32 = 0x2c;
/// `op_id` for [`jit_fp_step`]: `fnmsub.s rd, rs1, rs2, rs3`.
pub const FOP_FNMSUB_S: u32 = 0x2d;
/// `op_id` for [`jit_fp_step`]: `fcvt.w.s rd, rs1`.
pub const FOP_FCVT_W_S: u32 = 0x2e;
/// `op_id` for [`jit_fp_step`]: `fcvt.wu.s rd, rs1`.
pub const FOP_FCVT_WU_S: u32 = 0x2f;
/// `op_id` for [`jit_fp_step`]: `fcvt.l.s rd, rs1`.
pub const FOP_FCVT_L_S: u32 = 0x30;
/// `op_id` for [`jit_fp_step`]: `fcvt.lu.s rd, rs1`.
pub const FOP_FCVT_LU_S: u32 = 0x31;
/// `op_id` for [`jit_fp_step`]: `fcvt.s.w rd, rs1`.
pub const FOP_FCVT_S_W: u32 = 0x32;
/// `op_id` for [`jit_fp_step`]: `fcvt.s.wu rd, rs1`.
pub const FOP_FCVT_S_WU: u32 = 0x33;
/// `op_id` for [`jit_fp_step`]: `fcvt.s.l rd, rs1`.
pub const FOP_FCVT_S_L: u32 = 0x34;
/// `op_id` for [`jit_fp_step`]: `fcvt.s.lu rd, rs1`.
pub const FOP_FCVT_S_LU: u32 = 0x35;
/// `op_id` for [`jit_fp_step`]: `fmv.x.w rd, rs1`.
pub const FOP_FMV_X_W: u32 = 0x36;
/// `op_id` for [`jit_fp_step`]: `fmv.w.x rd, rs1`.
pub const FOP_FMV_W_X: u32 = 0x37;
/// `op_id` for [`jit_fp_step`]: `feq.s rd, rs1, rs2`.
pub const FOP_FEQ_S: u32 = 0x38;
/// `op_id` for [`jit_fp_step`]: `flt.s rd, rs1, rs2`.
pub const FOP_FLT_S: u32 = 0x39;
/// `op_id` for [`jit_fp_step`]: `fle.s rd, rs1, rs2`.
pub const FOP_FLE_S: u32 = 0x3a;
/// `op_id` for [`jit_fp_step`]: `fclass.s rd, rs1`.
pub const FOP_FCLASS_S: u32 = 0x3b;

/// `op_id` for [`jit_fp_step`]: `fadd.d rd, rs1, rs2`.
pub const FOP_FADD_D: u32 = 0x50;
/// `op_id` for [`jit_fp_step`]: `fsub.d rd, rs1, rs2`.
pub const FOP_FSUB_D: u32 = 0x51;
/// `op_id` for [`jit_fp_step`]: `fmul.d rd, rs1, rs2`.
pub const FOP_FMUL_D: u32 = 0x52;
/// `op_id` for [`jit_fp_step`]: `fdiv.d rd, rs1, rs2`.
pub const FOP_FDIV_D: u32 = 0x53;
/// `op_id` for [`jit_fp_step`]: `fsqrt.d rd, rs1`.
pub const FOP_FSQRT_D: u32 = 0x54;
/// `op_id` for [`jit_fp_step`]: `fmin.d rd, rs1, rs2`.
pub const FOP_FMIN_D: u32 = 0x55;
/// `op_id` for [`jit_fp_step`]: `fmax.d rd, rs1, rs2`.
pub const FOP_FMAX_D: u32 = 0x56;
/// `op_id` for [`jit_fp_step`]: `fsgnj.d rd, rs1, rs2`.
pub const FOP_FSGNJ_D: u32 = 0x57;
/// `op_id` for [`jit_fp_step`]: `fsgnjn.d rd, rs1, rs2`.
pub const FOP_FSGNJN_D: u32 = 0x58;
/// `op_id` for [`jit_fp_step`]: `fsgnjx.d rd, rs1, rs2`.
pub const FOP_FSGNJX_D: u32 = 0x59;
/// `op_id` for [`jit_fp_step`]: `fmadd.d rd, rs1, rs2, rs3`.
pub const FOP_FMADD_D: u32 = 0x5a;
/// `op_id` for [`jit_fp_step`]: `fmsub.d rd, rs1, rs2, rs3`.
pub const FOP_FMSUB_D: u32 = 0x5b;
/// `op_id` for [`jit_fp_step`]: `fnmadd.d rd, rs1, rs2, rs3`.
pub const FOP_FNMADD_D: u32 = 0x5c;
/// `op_id` for [`jit_fp_step`]: `fnmsub.d rd, rs1, rs2, rs3`.
pub const FOP_FNMSUB_D: u32 = 0x5d;
/// `op_id` for [`jit_fp_step`]: `fcvt.w.d rd, rs1`.
pub const FOP_FCVT_W_D: u32 = 0x5e;
/// `op_id` for [`jit_fp_step`]: `fcvt.wu.d rd, rs1`.
pub const FOP_FCVT_WU_D: u32 = 0x5f;
/// `op_id` for [`jit_fp_step`]: `fcvt.l.d rd, rs1`.
pub const FOP_FCVT_L_D: u32 = 0x60;
/// `op_id` for [`jit_fp_step`]: `fcvt.lu.d rd, rs1`.
pub const FOP_FCVT_LU_D: u32 = 0x61;
/// `op_id` for [`jit_fp_step`]: `fcvt.d.w rd, rs1`.
pub const FOP_FCVT_D_W: u32 = 0x62;
/// `op_id` for [`jit_fp_step`]: `fcvt.d.wu rd, rs1`.
pub const FOP_FCVT_D_WU: u32 = 0x63;
/// `op_id` for [`jit_fp_step`]: `fcvt.d.l rd, rs1`.
pub const FOP_FCVT_D_L: u32 = 0x64;
/// `op_id` for [`jit_fp_step`]: `fcvt.d.lu rd, rs1`.
pub const FOP_FCVT_D_LU: u32 = 0x65;
/// `op_id` for [`jit_fp_step`]: `fcvt.s.d rd, rs1`.
pub const FOP_FCVT_S_D: u32 = 0x66;
/// `op_id` for [`jit_fp_step`]: `fcvt.d.s rd, rs1`.
pub const FOP_FCVT_D_S: u32 = 0x67;
/// `op_id` for [`jit_fp_step`]: `fmv.x.d rd, rs1`.
pub const FOP_FMV_X_D: u32 = 0x68;
/// `op_id` for [`jit_fp_step`]: `fmv.d.x rd, rs1`.
pub const FOP_FMV_D_X: u32 = 0x69;
/// `op_id` for [`jit_fp_step`]: `feq.d rd, rs1, rs2`.
pub const FOP_FEQ_D: u32 = 0x6a;
/// `op_id` for [`jit_fp_step`]: `flt.d rd, rs1, rs2`.
pub const FOP_FLT_D: u32 = 0x6b;
/// `op_id` for [`jit_fp_step`]: `fle.d rd, rs1, rs2`.
pub const FOP_FLE_D: u32 = 0x6c;
/// `op_id` for [`jit_fp_step`]: `fclass.d rd, rs1`.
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
    let rm = ((op_id >> FOP_RM_SHIFT) & 0x7) as u8;
    match op_id & 0xff {
        FOP_FLW => Instr::Flw { rd, rs1, imm },
        FOP_FLD => Instr::Fld { rd, rs1, imm },
        FOP_FSW => Instr::Fsw { rs1, rs2, imm },
        FOP_FSD => Instr::Fsd { rs1, rs2, imm },

        FOP_FADD_S => Instr::FaddS { rd, rs1, rs2, rm },
        FOP_FSUB_S => Instr::FsubS { rd, rs1, rs2, rm },
        FOP_FMUL_S => Instr::FmulS { rd, rs1, rs2, rm },
        FOP_FDIV_S => Instr::FdivS { rd, rs1, rs2, rm },
        FOP_FSQRT_S => Instr::FsqrtS { rd, rs1, rm },
        FOP_FMIN_S => Instr::FminS { rd, rs1, rs2 },
        FOP_FMAX_S => Instr::FmaxS { rd, rs1, rs2 },
        FOP_FSGNJ_S => Instr::FsgnjS { rd, rs1, rs2 },
        FOP_FSGNJN_S => Instr::FsgnjnS { rd, rs1, rs2 },
        FOP_FSGNJX_S => Instr::FsgnjxS { rd, rs1, rs2 },
        FOP_FMADD_S => Instr::FmaddS { rd, rs1, rs2, rs3, rm },
        FOP_FMSUB_S => Instr::FmsubS { rd, rs1, rs2, rs3, rm },
        FOP_FNMADD_S => Instr::FnmaddS { rd, rs1, rs2, rs3, rm },
        FOP_FNMSUB_S => Instr::FnmsubS { rd, rs1, rs2, rs3, rm },
        FOP_FCVT_W_S => Instr::FcvtWS { rd, rs1, rm },
        FOP_FCVT_WU_S => Instr::FcvtWuS { rd, rs1, rm },
        FOP_FCVT_L_S => Instr::FcvtLS { rd, rs1, rm },
        FOP_FCVT_LU_S => Instr::FcvtLuS { rd, rs1, rm },
        FOP_FCVT_S_W => Instr::FcvtSW { rd, rs1, rm },
        FOP_FCVT_S_WU => Instr::FcvtSWu { rd, rs1, rm },
        FOP_FCVT_S_L => Instr::FcvtSL { rd, rs1, rm },
        FOP_FCVT_S_LU => Instr::FcvtSLu { rd, rs1, rm },
        FOP_FMV_X_W => Instr::FmvXW { rd, rs1 },
        FOP_FMV_W_X => Instr::FmvWX { rd, rs1 },
        FOP_FEQ_S => Instr::FeqS { rd, rs1, rs2 },
        FOP_FLT_S => Instr::FltS { rd, rs1, rs2 },
        FOP_FLE_S => Instr::FleS { rd, rs1, rs2 },
        FOP_FCLASS_S => Instr::FclassS { rd, rs1 },

        FOP_FADD_D => Instr::FaddD { rd, rs1, rs2, rm },
        FOP_FSUB_D => Instr::FsubD { rd, rs1, rs2, rm },
        FOP_FMUL_D => Instr::FmulD { rd, rs1, rs2, rm },
        FOP_FDIV_D => Instr::FdivD { rd, rs1, rs2, rm },
        FOP_FSQRT_D => Instr::FsqrtD { rd, rs1, rm },
        FOP_FMIN_D => Instr::FminD { rd, rs1, rs2 },
        FOP_FMAX_D => Instr::FmaxD { rd, rs1, rs2 },
        FOP_FSGNJ_D => Instr::FsgnjD { rd, rs1, rs2 },
        FOP_FSGNJN_D => Instr::FsgnjnD { rd, rs1, rs2 },
        FOP_FSGNJX_D => Instr::FsgnjxD { rd, rs1, rs2 },
        FOP_FMADD_D => Instr::FmaddD { rd, rs1, rs2, rs3, rm },
        FOP_FMSUB_D => Instr::FmsubD { rd, rs1, rs2, rs3, rm },
        FOP_FNMADD_D => Instr::FnmaddD { rd, rs1, rs2, rs3, rm },
        FOP_FNMSUB_D => Instr::FnmsubD { rd, rs1, rs2, rs3, rm },
        FOP_FCVT_W_D => Instr::FcvtWD { rd, rs1, rm },
        FOP_FCVT_WU_D => Instr::FcvtWuD { rd, rs1, rm },
        FOP_FCVT_L_D => Instr::FcvtLD { rd, rs1, rm },
        FOP_FCVT_LU_D => Instr::FcvtLuD { rd, rs1, rm },
        FOP_FCVT_D_W => Instr::FcvtDW { rd, rs1, rm },
        FOP_FCVT_D_WU => Instr::FcvtDWu { rd, rs1, rm },
        FOP_FCVT_D_L => Instr::FcvtDL { rd, rs1, rm },
        FOP_FCVT_D_LU => Instr::FcvtDLu { rd, rs1, rm },
        FOP_FCVT_S_D => Instr::FcvtSD { rd, rs1, rm },
        FOP_FCVT_D_S => Instr::FcvtDS { rd, rs1, rm },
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

/// Execute one RV64F or RV64D instruction through the interpreter, for a
/// [`ContigArena`] guest.
///
/// `op_id` is an `FOP_*` tag, ORed with [`fop_rm`]`(rm)` for an instruction
/// that rounds, `regs` is [`pack_regs`]`(rd, rs1, rs2, rs3)`
/// with unused fields 0, `imm` is the memory offset of `flw`/`fld`/`fsw`/`fsd`
/// as the bits of an `i64` (0 otherwise), and `pc` is the guest PC of the
/// instruction. The helper rebuilds the decoded instruction and runs it with
/// [`step_with_instr`], which reads and writes `cpu.xregs`, `cpu.fregs`,
/// `cpu.fcsr`, and guest memory. It then restores `cpu.pc` and
/// `cpu.instret` to their values on entry. If the interpreter traps, the
/// helper sets `cpu.jit_fault` to 1 and stores the trap in
/// `cpu.pending_trap`. An unknown `op_id` runs as an illegal instruction and
/// therefore traps. Always returns 0.
///
/// # Safety
///
/// `cpu` and `arena` must satisfy the [helper safety
/// contract](crate::helpers#safety-contract). In addition, every guest
/// integer register the instruction reads must be current in `cpu.xregs`,
/// and native code must not keep a cached copy of a register the instruction
/// writes across the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_fp_step(cpu: *mut Cpu64, arena: *mut ContigArena, op_id: u32, regs: u32, imm: u64, pc: u64) -> u64 {
    unsafe { fp_step_impl(cpu, arena, op_id, regs, imm, pc) }
}
/// Execute one RV64F or RV64D instruction through the interpreter, for a
/// [`SparsePages`] guest.
///
/// `op_id` is an `FOP_*` tag, ORed with [`fop_rm`]`(rm)` for an instruction
/// that rounds, `regs` is [`pack_regs`]`(rd, rs1, rs2, rs3)`
/// with unused fields 0, `imm` is the memory offset of `flw`/`fld`/`fsw`/`fsd`
/// as the bits of an `i64` (0 otherwise), and `pc` is the guest PC of the
/// instruction. The helper rebuilds the decoded instruction and runs it with
/// [`step_with_instr`], which reads and writes `cpu.xregs`, `cpu.fregs`,
/// `cpu.fcsr`, and guest memory. It then restores `cpu.pc` and
/// `cpu.instret` to their values on entry. If the interpreter traps, the
/// helper sets `cpu.jit_fault` to 1 and stores the trap in
/// `cpu.pending_trap`. An unknown `op_id` runs as an illegal instruction and
/// therefore traps. Always returns 0.
///
/// # Safety
///
/// `cpu` and `arena` must satisfy the [helper safety
/// contract](crate::helpers#safety-contract). In addition, every guest
/// integer register the instruction reads must be current in `cpu.xregs`,
/// and native code must not keep a cached copy of a register the instruction
/// writes across the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_fp_step_sparse(cpu: *mut Cpu64, arena: *mut SparsePages, op_id: u32, regs: u32, imm: u64, pc: u64) -> u64 {
    unsafe { fp_step_impl(cpu, arena, op_id, regs, imm, pc) }
}

/// Address of [`jit_fp_step`] as a `usize`, for embedding in native code.
pub fn addr_fp_step() -> usize { jit_fp_step as *const () as usize }
/// Address of [`jit_fp_step_sparse`] as a `usize`, for embedding in native
/// code.
pub fn addr_fp_step_sparse() -> usize { jit_fp_step_sparse as *const () as usize }

/// Bit position of the rounding mode in an `op_id` for [`jit_fp_step`].
///
/// Instructions with an `rm` field carry it in bits 10..8 of `op_id`, above
/// the `FOP_*` tag in bits 7..0; see [`fop_rm`].
pub const FOP_RM_SHIFT: u32 = 8;

/// The `op_id` bits for the rounding mode `rm`, to OR into an `FOP_*` tag.
///
/// ```
/// use risky_jit::helpers::{FOP_FADD_S, fop_rm};
/// assert_eq!(FOP_FADD_S | fop_rm(7), FOP_FADD_S | 0x700);
/// ```
#[inline]
#[must_use]
pub const fn fop_rm(rm: u8) -> u32 {
    ((rm & 0x7) as u32) << FOP_RM_SHIFT
}

/// Pack four register numbers into the `regs` argument of [`jit_fp_step`]
/// and [`jit_csr_step`]: `rd` in bits 31..24, `rs1` in 23..16, `rs2` in
/// 15..8, and `rs3` in 7..0.
///
/// ```
/// assert_eq!(risky_jit::helpers::pack_regs(1, 2, 3, 4), 0x0102_0304);
/// ```
#[inline]
#[must_use]
pub fn pack_regs(rd: u8, rs1: u8, rs2: u8, rs3: u8) -> u32 {
    (u32::from(rd) << 24) | (u32::from(rs1) << 16) | (u32::from(rs2) << 8) | u32::from(rs3)
}

// ---- CSR + privileged-system dispatch.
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
/// `op_id` for [`jit_csr_step`]: `csrrw rd, csr, rs1`.
pub const COP_CSRRW: u32 = 0x80;
/// `op_id` for [`jit_csr_step`]: `csrrs rd, csr, rs1`.
pub const COP_CSRRS: u32 = 0x81;
/// `op_id` for [`jit_csr_step`]: `csrrc rd, csr, rs1`.
pub const COP_CSRRC: u32 = 0x82;
/// `op_id` for [`jit_csr_step`]: `csrrwi rd, csr, uimm`.
pub const COP_CSRRWI: u32 = 0x83;
/// `op_id` for [`jit_csr_step`]: `csrrsi rd, csr, uimm`.
pub const COP_CSRRSI: u32 = 0x84;
/// `op_id` for [`jit_csr_step`]: `csrrci rd, csr, uimm`.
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

/// Execute one Zicsr instruction through the interpreter, for a
/// [`ContigArena`] guest.
///
/// `op_id` is a `COP_*` tag, `regs` is [`pack_regs`]`(rd, rs1_or_uimm, 0, 0)`,
/// `csr` holds the 12-bit CSR number in its low bits (bits above 15 are
/// ignored), and `pc` is the guest PC. The helper runs the instruction with
/// [`step_with_instr`] and then restores `cpu.pc` and `cpu.instret` to their
/// values on entry. If the interpreter traps, the helper sets
/// `cpu.jit_fault` to 1 and stores the trap in `cpu.pending_trap`; an
/// unknown `op_id` runs as an illegal instruction and traps. Always returns 0.
///
/// `cycle` and `instret` reads return `cpu.instret` as it is at the call.
/// Both backends bring `cpu.instret` up to the number of instructions
/// retired before this one for the duration of the call, so the value
/// matches the interpreter.
///
/// # Safety
///
/// `cpu` and `arena` must satisfy the [helper safety
/// contract](crate::helpers#safety-contract). In addition, `rs1` (for the
/// register forms) must be current in `cpu.xregs`, and native code must not
/// keep a cached copy of `rd` across the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_csr_step(cpu: *mut Cpu64, arena: *mut ContigArena, op_id: u32, regs: u32, csr: u32, pc: u64) -> u64 {
    unsafe { csr_step_impl(cpu, arena, op_id, regs, csr, pc) }
}
/// Execute one Zicsr instruction through the interpreter, for a
/// [`SparsePages`] guest.
///
/// `op_id` is a `COP_*` tag, `regs` is [`pack_regs`]`(rd, rs1_or_uimm, 0, 0)`,
/// `csr` holds the 12-bit CSR number in its low bits (bits above 15 are
/// ignored), and `pc` is the guest PC. The helper runs the instruction with
/// [`step_with_instr`] and then restores `cpu.pc` and `cpu.instret` to their
/// values on entry. If the interpreter traps, the helper sets
/// `cpu.jit_fault` to 1 and stores the trap in `cpu.pending_trap`; an
/// unknown `op_id` runs as an illegal instruction and traps. Always returns 0.
///
/// `cycle` and `instret` reads return `cpu.instret` as it is at the call.
/// Both backends bring `cpu.instret` up to the number of instructions
/// retired before this one for the duration of the call, so the value
/// matches the interpreter.
///
/// # Safety
///
/// `cpu` and `arena` must satisfy the [helper safety
/// contract](crate::helpers#safety-contract). In addition, `rs1` (for the
/// register forms) must be current in `cpu.xregs`, and native code must not
/// keep a cached copy of `rd` across the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_csr_step_sparse(cpu: *mut Cpu64, arena: *mut SparsePages, op_id: u32, regs: u32, csr: u32, pc: u64) -> u64 {
    unsafe { csr_step_impl(cpu, arena, op_id, regs, csr, pc) }
}

/// `mret`: set `cpu.pc` to the value of `mepc` (CSR `0x341`) as returned
/// by [`Cpu64::read_csr`].
///
/// No other state changes; privilege mode and `mstatus` are not modeled.
/// Always returns 0.
///
/// # Safety
///
/// `cpu` must satisfy the [helper safety
/// contract](crate::helpers#safety-contract).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_mret(cpu: *mut Cpu64) -> u64 {
    let cpu_ref = unsafe { &mut *cpu };
    cpu_ref.pc = cpu_ref.read_csr(0x341);
    0
}

/// `sret`: set `cpu.pc` to the value of `sepc` (CSR `0x141`) as returned
/// by [`Cpu64::read_csr`].
///
/// No other state changes; privilege mode and `sstatus` are not modeled.
/// Always returns 0.
///
/// # Safety
///
/// `cpu` must satisfy the [helper safety
/// contract](crate::helpers#safety-contract).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn jit_sret(cpu: *mut Cpu64) -> u64 {
    let cpu_ref = unsafe { &mut *cpu };
    cpu_ref.pc = cpu_ref.read_csr(0x141);
    0
}

/// Address of [`jit_csr_step`] as a `usize`, for embedding in native code.
pub fn addr_csr_step() -> usize { jit_csr_step as *const () as usize }
/// Address of [`jit_csr_step_sparse`] as a `usize`, for embedding in native
/// code.
pub fn addr_csr_step_sparse() -> usize { jit_csr_step_sparse as *const () as usize }
/// Address of [`jit_mret`] as a `usize`, for embedding in native code.
pub fn addr_mret() -> usize { jit_mret as *const () as usize }
/// Address of [`jit_sret`] as a `usize`, for embedding in native code.
pub fn addr_sret() -> usize { jit_sret as *const () as usize }

// One list of every helper address. The `addr_*` functions are public, so
// this does not affect dead-code warnings for them.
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

/// Every helper address native code may embed, in a fixed order: the values
/// of all the `addr_*` functions above. See
/// [`helper_fingerprint`](crate::helper_fingerprint).
#[must_use]
pub fn all_addresses() -> [usize; 34] {
    [
        addr_load_u8(),
        addr_load_u16(),
        addr_load_u32(),
        addr_load_u64(),
        addr_store_u8(),
        addr_store_u16(),
        addr_store_u32(),
        addr_store_u64(),
        addr_load_u8_sparse(),
        addr_load_u16_sparse(),
        addr_load_u32_sparse(),
        addr_load_u64_sparse(),
        addr_store_u8_sparse(),
        addr_store_u16_sparse(),
        addr_store_u32_sparse(),
        addr_store_u64_sparse(),
        addr_lr_w(),
        addr_lr_d(),
        addr_sc_w(),
        addr_sc_d(),
        addr_amo_w(),
        addr_amo_d(),
        addr_lr_w_sparse(),
        addr_lr_d_sparse(),
        addr_sc_w_sparse(),
        addr_sc_d_sparse(),
        addr_amo_w_sparse(),
        addr_amo_d_sparse(),
        addr_fp_step(),
        addr_fp_step_sparse(),
        addr_csr_step(),
        addr_csr_step_sparse(),
        addr_mret(),
        addr_sret(),
    ]
}

#[cfg(test)]
mod address_list_tests {
    /// `all_addresses` lists every `addr_*` function, so a new helper
    /// cannot be left out of the fingerprint.
    #[test]
    fn all_addresses_covers_every_helper_address() {
        let source = include_str!("helpers.rs");
        let defined = source.matches(concat!("pub fn ", "addr_")).count();
        assert_eq!(defined, super::all_addresses().len());
    }
}
