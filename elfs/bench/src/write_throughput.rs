//! Calls write(1, &b, 1) 10000 times. Measures syscall round-trip throughput.

#![no_std]
#![no_main]

use core::arch::naked_asm;
use core::panic::PanicInfo;

#[panic_handler]
fn panic(_: &PanicInfo) -> ! { loop {} }

#[unsafe(no_mangle)]
#[unsafe(link_section = ".rodata.byte")]
static BYTE: u8 = b'.';

#[unsafe(naked)]
#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    naked_asm!(
        ".option push",
        ".option norvc",
        "li   s0, 10000",        // call count
        "la   s1, {byte}",       // buf
        "1:",
        "  li   a0, 1",          // fd = stdout
        "  mv   a1, s1",
        "  li   a2, 1",
        "  li   a7, 64",         // write
        "  ecall",
        "  addi s0, s0, -1",
        "  bnez s0, 1b",
        "li   a0, 0",
        "li   a7, 93",
        "ecall",
        "2: j 2b",
        ".option pop",
        byte = sym BYTE,
    )
}
