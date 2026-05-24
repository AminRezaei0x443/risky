//! Tight integer loop: 1M iterations of `addi + bnez`.
//! Retires ~2M instructions. Exits 0.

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
        "li   t0, 1000000",      // counter
        "1:",
        "  addi t0, t0, -1",
        "  bnez t0, 1b",
        "li   a0, 0",
        "li   a7, 93",
        "ecall",
        "2: j 2b",
        ".option pop",
    )
}
