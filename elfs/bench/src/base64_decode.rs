//! Base64 decode: 1 KiB of base64-encoded data → 768-byte output,
//! repeated 1000 times. Tests: byte loads, branch-heavy char-class
//! decode, byte stores, modest register pressure.
//!
//! The encoded input lives in .rodata; the output buffer in .bss.
//! Exit code = sum of all decoded output bytes (low byte).

#![no_std]
#![no_main]

use core::arch::naked_asm;
use core::panic::PanicInfo;

#[panic_handler]
fn panic(_: &PanicInfo) -> ! { loop {} }

const PASSES: usize = 1000;
const OUTPUT_SIZE: usize = 768;
const INPUT_SIZE: usize = 1024;

// 1024 bytes of base64-encoded data — encodes a deterministic 768-byte
// sequence (output[i] = i as u8). Hand-generated.
#[unsafe(no_mangle)]
#[unsafe(link_section = ".rodata.input")]
static INPUT: [u8; INPUT_SIZE] = *include_bytes!("base64_decode_input.bin");

#[unsafe(no_mangle)]
#[unsafe(link_section = ".bss.output")]
static mut OUTPUT: [u8; OUTPUT_SIZE] = [0; OUTPUT_SIZE];

#[inline(always)]
fn decode_char(c: u8) -> u8 {
    match c {
        b'A'..=b'Z' => c - b'A',
        b'a'..=b'z' => c - b'a' + 26,
        b'0'..=b'9' => c - b'0' + 52,
        b'+' => 62,
        b'/' => 63,
        _ => 0,
    }
}

fn decode_once() -> u32 {
    let in_ptr = &raw const INPUT as *const u8;
    let out_ptr = &raw mut OUTPUT as *mut u8;
    let mut i = 0usize;
    let mut o = 0usize;
    while i + 4 <= INPUT_SIZE {
        let a = decode_char(unsafe { in_ptr.add(i).read() });
        let b = decode_char(unsafe { in_ptr.add(i + 1).read() });
        let c = decode_char(unsafe { in_ptr.add(i + 2).read() });
        let d = decode_char(unsafe { in_ptr.add(i + 3).read() });
        unsafe { out_ptr.add(o).write((a << 2) | (b >> 4)) };
        unsafe { out_ptr.add(o + 1).write((b << 4) | (c >> 2)) };
        unsafe { out_ptr.add(o + 2).write((c << 6) | d) };
        i += 4;
        o += 3;
    }
    // Sum the output for a deterministic exit code.
    let mut sum: u32 = 0;
    let mut k = 0;
    while k < OUTPUT_SIZE {
        sum = sum.wrapping_add(unsafe { out_ptr.add(k).read() } as u32);
        k += 1;
    }
    sum
}

#[unsafe(no_mangle)]
extern "C" fn run() -> u64 {
    let mut total: u32 = 0;
    let mut pass = 0;
    while pass < PASSES {
        total = total.wrapping_add(decode_once());
        pass += 1;
    }
    total as u64
}

#[unsafe(naked)]
#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    naked_asm!(
        "call run",
        "andi a0, a0, 0xff",
        "li   a7, 93",
        "ecall",
        "1: j 1b",
    )
}
