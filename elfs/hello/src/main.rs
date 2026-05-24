//! Tiny RV64I program: writes "hello from risky\n" via the write(2) syscall,
//! then exits 0. Validates the M1 syscall path end-to-end (no libc).

#![no_std]
#![no_main]

use core::arch::naked_asm;
use core::panic::PanicInfo;

#[panic_handler]
fn panic(_: &PanicInfo) -> ! {
    loop {}
}

#[unsafe(no_mangle)]
#[unsafe(link_section = ".rodata.msg")]
static MSG: [u8; 17] = *b"hello from risky\n";

#[unsafe(naked)]
#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    naked_asm!(
        // write(1, MSG, 17)
        "li   a0, 1",                // fd = stdout
        "la   a1, {msg}",            // buf
        "li   a2, 17",               // len (no trailing NUL)
        "li   a7, 64",               // SYS_write
        "ecall",
        // exit(0)
        "li   a0, 0",
        "li   a7, 93",
        "ecall",
        "1: j 1b",
        msg = sym MSG,
    )
}
