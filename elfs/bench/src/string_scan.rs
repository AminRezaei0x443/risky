//! String scan: byte-search through a 256 KiB buffer.
//! Initializes the buffer with a target byte every 1024 positions,
//! then scans it 30× counting hits. Tests: tight byte-load loop +
//! conditional branch. Total: 30 × 256K = ~7.68M byte loads.
//! Exit code = (total_count & 0xff). Expected count = 30 × 256 = 7680,
//! low byte = 0x00.

#![no_std]
#![no_main]

use core::arch::naked_asm;
use core::panic::PanicInfo;

#[panic_handler]
fn panic(_: &PanicInfo) -> ! { loop {} }

const BUF_SIZE: usize = 256 * 1024;
const STRIDE: usize = 1024;
const PASSES: usize = 30;
const TARGET: u8 = 0xAA;

#[unsafe(no_mangle)]
#[unsafe(link_section = ".bss.buf")]
static mut BUF: [u8; BUF_SIZE] = [0; BUF_SIZE];

#[unsafe(no_mangle)]
extern "C" fn run() -> u64 {
    // Plant the target byte every STRIDE positions.
    let ptr = &raw mut BUF as *mut u8;
    let mut i = 0;
    while i < BUF_SIZE {
        unsafe { ptr.add(i).write(TARGET) };
        i += STRIDE;
    }
    // Scan PASSES times, counting hits.
    let mut count: u64 = 0;
    let mut pass = 0;
    while pass < PASSES {
        let mut j = 0;
        while j < BUF_SIZE {
            if unsafe { ptr.add(j).read() } == TARGET {
                count += 1;
            }
            j += 1;
        }
        pass += 1;
    }
    count
}

#[unsafe(naked)]
#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    // Run the workload then exit with `count & 0xff`. We assume the
    // host has set sp (risky's `linux_stack: true` does; for engines
    // that don't, the linker reserves a small stack at the top of bss
    // and we'd switch to it here — left as a TODO when integrating
    // such engines).
    naked_asm!(
        "call run",
        "andi a0, a0, 0xff",
        "li   a7, 93",
        "ecall",
        "1: j 1b",
    )
}
