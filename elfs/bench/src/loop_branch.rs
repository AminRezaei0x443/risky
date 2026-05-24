//! Branch-heavy loop: 100K outer iterations, multiple intra-iter branches.
//! Each iter executes 6 ALU + 3 branches = ~9 instructions.
//! Exits 0.

#![no_std]
#![no_main]

use core::arch::naked_asm;
use core::panic::PanicInfo;

#[panic_handler]
fn panic(_: &PanicInfo) -> ! { loop {} }

#[unsafe(naked)]
#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    naked_asm!(
        ".option push",
        ".option norvc",
        "li   t0, 100000",      // outer counter
        "li   t1, 0",            // inner accumulator
        "1:",
        // First branch: skip add if t1 >= 50
        "  li   t2, 50",
        "  bge  t1, t2, 2f",
        "  addi t1, t1, 1",
        "2:",
        // Second branch: reset t1 if it hits 100
        "  li   t2, 100",
        "  blt  t1, t2, 3f",
        "  li   t1, 0",
        "3:",
        // Loop tail
        "  addi t0, t0, -1",
        "  bnez t0, 1b",
        "li   a0, 0",
        "li   a7, 93",
        "ecall",
        "4: j 4b",
        ".option pop",
    )
}
