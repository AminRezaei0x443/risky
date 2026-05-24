//! Reads argc from sp (the Linux initial-stack layout), exits with that as
//! the return code. Validates that the loader's stack setup is correct.

#![no_std]
#![no_main]

use core::arch::naked_asm;
use core::panic::PanicInfo;

#[panic_handler]
fn panic(_: &PanicInfo) -> ! {
    loop {}
}

#[unsafe(naked)]
#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    naked_asm!(
        // argc is at the very bottom of the stack as set up by the loader.
        "ld   a0, 0(sp)",            // a0 = argc
        "li   a7, 93",               // exit
        "ecall",
        "1: j 1b",
    )
}
