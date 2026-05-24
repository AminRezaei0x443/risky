//! Recursive Fibonacci fib(28) = 317811. Exercises call/return + stack.
//! Each call is small but the call tree is huge (~2^28 nodes for fib(28)).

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
        "li   a0, 28",
        "jal  ra, fib",
        // a0 now holds the result. Exit with low byte (317811 % 256 = 51).
        "li   a7, 93",
        "ecall",
        "1: j 1b",
        // fib(n): if n < 2 return n; else return fib(n-1) + fib(n-2)
        "fib:",
        "  addi sp, sp, -32",
        "  sd   ra, 0(sp)",
        "  sd   s0, 8(sp)",
        "  sd   s1, 16(sp)",
        "  li   t0, 2",
        "  bge  a0, t0, 2f",
        "  ld   ra, 0(sp)",
        "  ld   s0, 8(sp)",
        "  ld   s1, 16(sp)",
        "  addi sp, sp, 32",
        "  ret",
        "2:",
        "  mv   s0, a0",         // save n
        "  addi a0, a0, -1",
        "  jal  ra, fib",
        "  mv   s1, a0",         // save fib(n-1)
        "  addi a0, s0, -2",
        "  jal  ra, fib",
        "  add  a0, a0, s1",     // fib(n-1) + fib(n-2)
        "  ld   ra, 0(sp)",
        "  ld   s0, 8(sp)",
        "  ld   s1, 16(sp)",
        "  addi sp, sp, 32",
        "  ret",
        ".option pop",
    )
}
