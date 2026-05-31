//! Exports `square` and `add_one` so `Runtime::call` has explicit
//! entry points to invoke. `_start` is an infinite loop so the program
//! doesn't accidentally run them unless we ask. A `#[used]` static
//! references both functions so LTO can't garbage-collect them.

#![no_std]
#![no_main]

use core::arch::naked_asm;
use core::panic::PanicInfo;

#[panic_handler]
fn panic(_: &PanicInfo) -> ! { loop {} }

unsafe extern "C" {
    fn add_one() -> !;
    fn square() -> !;
    fn sum_bytes() -> !;
}

/// Keep the exported entry points alive across LTO.
#[unsafe(no_mangle)]
#[used]
#[unsafe(link_section = ".data.keepalive")]
static KEEPALIVE: [unsafe extern "C" fn() -> !; 3] = [add_one, square, sum_bytes];

#[unsafe(naked)]
#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    naked_asm!(
        ".option push",
        ".option norvc",
        "1: j 1b",
        ".option pop",
    )
}

/// Returns a0 + 1 in a0.
#[unsafe(naked)]
#[unsafe(no_mangle)]
pub extern "C" fn add_one_impl() -> ! {
    naked_asm!(
        ".option push",
        ".option norvc",
        ".globl add_one",
        "add_one:",
        "  addi a0, a0, 1",
        "  ret",
        ".option pop",
    )
}

/// Returns a0 * a0 in a0 (small inputs only; uses add-based shift since
/// the bench bins don't enable M).
#[unsafe(naked)]
#[unsafe(no_mangle)]
pub extern "C" fn square_impl() -> ! {
    naked_asm!(
        ".option push",
        ".option norvc",
        ".globl square",
        "square:",
        "  mv   t0, a0",
        "  mv   t1, a0",
        "  li   a0, 0",
        "  beqz t1, 2f",
        "1:",
        "  add  a0, a0, t0",
        "  addi t1, t1, -1",
        "  bnez t1, 1b",
        "2:",
        "  ret",
        ".option pop",
    )
}

/// Sums the bytes at (a0=ptr, a1=len). Returns the sum in a0. Used to
/// exercise the M12.6 host-driven buffer ABI — the host writes a
/// payload, hands us (ptr, len), we read it back.
#[unsafe(naked)]
#[unsafe(no_mangle)]
pub extern "C" fn sum_bytes_impl() -> ! {
    naked_asm!(
        ".option push",
        ".option norvc",
        ".globl sum_bytes",
        "sum_bytes:",
        "  mv   t0, a0",     // t0 = ptr
        "  mv   t1, a1",     // t1 = len (remaining)
        "  li   a0, 0",      // a0 = sum
        "  beqz t1, 2f",
        "1:",
        "  lbu  t2, 0(t0)",  // load byte
        "  add  a0, a0, t2", // sum += byte
        "  addi t0, t0, 1",  // ptr++
        "  addi t1, t1, -1", // len--
        "  bnez t1, 1b",
        "2:",
        "  ret",
        ".option pop",
    )
}
