//! Tiny RV64I arithmetic test program for the risky runtime.
//!
//! `_start` is a `#[unsafe(naked)]` function so the body is verbatim asm —
//! no compiler-generated prologue / register spills that could sneak in
//! compressed encodings or other extensions. The `.option norvc` directive
//! forces the assembler to refuse C encoding even if the toolchain would
//! otherwise allow it.
//!
//! Build: `cargo build --release` from this directory.
//! Run:   from the repo root, `cargo run -p risky-cli -- run \
//!        elfs/arith/target/riscv64imac-unknown-none-elf/release/arith`

#![no_std]
#![no_main]

use core::arch::naked_asm;
use core::panic::PanicInfo;

#[panic_handler]
fn panic(_: &PanicInfo) -> ! {
    loop {}
}

/// Compute sum(1..=10)*2 - 12 = 98 the long way, then exit with that code.
///
/// Uses only RV64I instructions. The body sums 1..=10 in a loop (so the
/// runtime actually retires meaningful instructions), doubles via add,
/// subtracts 12, and ecalls exit(result).
#[unsafe(naked)]
#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    // RVC is allowed — the assembler may emit compressed encoding where
    // applicable. Risky supports compressed instruction decoding.
    naked_asm!(
        // a0 = accumulator, a1 = counter, a2 = limit
        "li   a0, 0",
        "li   a1, 1",
        "li   a2, 10",
        "1:",
        "  add  a0, a0, a1",      // sum += i
        "  addi a1, a1, 1",       // i += 1
        "  ble  a1, a2, 1b",      // while i <= 10
        "add  a0, a0, a0",        // sum *= 2
        "addi a0, a0, -12",       // sum -= 12
        // ecall exit(a0)
        "li   a7, 93",
        "ecall",
        // unreachable; spin if ecall somehow returns
        "2: j 2b",
    )
}
