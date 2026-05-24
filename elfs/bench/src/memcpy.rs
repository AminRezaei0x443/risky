//! Copies a 64 KiB BSS buffer to itself+offset using 8-byte loads/stores.
//! Touches 8K loads + 8K stores per pass; runs 16 passes (= 1 MiB moved).

#![no_std]
#![no_main]

use core::arch::naked_asm;
use core::panic::PanicInfo;

#[panic_handler]
fn panic(_: &PanicInfo) -> ! { loop {} }

// 64 KiB source + 64 KiB dest. .bss is zero-init.
#[unsafe(no_mangle)]
#[unsafe(link_section = ".bss.buf")]
static mut BUF: [u8; 128 * 1024] = [0; 128 * 1024];

#[unsafe(naked)]
#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    naked_asm!(
        ".option push",
        ".option norvc",
        "la   t0, {buf}",        // src
        "li   t1, 65536",
        "add  t2, t0, t1",       // dst = src + 64K
        "li   t3, 16",           // pass count = 16 → 1 MiB total
        // Outer: t3 passes
        "1:",
        "  mv   t4, t0",         // src cursor
        "  mv   t5, t2",         // dst cursor
        "  li   t6, 8192",       // doublewords per pass
        "  2:",
        "    ld   a0, 0(t4)",
        "    sd   a0, 0(t5)",
        "    addi t4, t4, 8",
        "    addi t5, t5, 8",
        "    addi t6, t6, -1",
        "    bnez t6, 2b",
        "  addi t3, t3, -1",
        "  bnez t3, 1b",
        "li   a0, 0",
        "li   a7, 93",
        "ecall",
        "3: j 3b",
        ".option pop",
        buf = sym BUF,
    )
}
