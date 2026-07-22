//! M15: a *tiny script-language runtime* — a real, if minimal, guest
//! interpreter that validates the full embedding stack end-to-end. The host
//! stages an expression string into guest memory and calls `eval_expr`; the
//! guest parses and evaluates it (a recursive-descent integer calculator with
//! `+ - * /`, parentheses, and unary minus) and returns the result in `a0`.
//!
//! This is deliberately a calculator, not a JS/Python port — but it is a
//! genuine guest-side language runtime exercising parse → eval → host-return,
//! which is exactly the M15 "validate the whole stack" goal.
#![no_std]
#![no_main]

use core::arch::naked_asm;
use core::panic::PanicInfo;

#[panic_handler]
fn panic(_: &PanicInfo) -> ! {
    loop {}
}

/// `_start` is an idle loop — the host invokes `eval_expr` directly via the
/// call API, it is never reached by normal execution.
#[unsafe(naked)]
#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    naked_asm!(".option push", ".option norvc", "1: j 1b", ".option pop")
}

/// Keep `eval_expr` alive across LTO.
#[unsafe(no_mangle)]
#[used]
#[unsafe(link_section = ".data.keepalive")]
static KEEPALIVE: [unsafe extern "C" fn(*const u8, usize) -> i64; 1] = [eval_expr];

/// Evaluate the expression in `[ptr, ptr+len)`. Host-callable entry point.
#[unsafe(no_mangle)]
pub extern "C" fn eval_expr(ptr: *const u8, len: usize) -> i64 {
    // SAFETY: the host stages a valid (ptr, len) buffer via the typed-call
    // buffer ABI before invoking us.
    let s = unsafe { core::slice::from_raw_parts(ptr, len) };
    let mut p = Parser { s, i: 0 };
    p.expr()
}

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
}

impl Parser<'_> {
    fn peek(&self) -> u8 {
        if self.i < self.s.len() { self.s[self.i] } else { 0 }
    }

    fn skip_ws(&mut self) {
        while self.peek() == b' ' || self.peek() == b'\t' {
            self.i += 1;
        }
    }

    /// expr := term (('+' | '-') term)*
    fn expr(&mut self) -> i64 {
        let mut v = self.term();
        loop {
            self.skip_ws();
            match self.peek() {
                b'+' => {
                    self.i += 1;
                    v = v.wrapping_add(self.term());
                }
                b'-' => {
                    self.i += 1;
                    v = v.wrapping_sub(self.term());
                }
                _ => break,
            }
        }
        v
    }

    /// term := factor (('*' | '/') factor)*
    fn term(&mut self) -> i64 {
        let mut v = self.factor();
        loop {
            self.skip_ws();
            match self.peek() {
                b'*' => {
                    self.i += 1;
                    v = v.wrapping_mul(self.factor());
                }
                b'/' => {
                    self.i += 1;
                    let d = self.factor();
                    if d != 0 {
                        v /= d;
                    }
                }
                _ => break,
            }
        }
        v
    }

    /// factor := number | '(' expr ')' | '-' factor
    fn factor(&mut self) -> i64 {
        self.skip_ws();
        match self.peek() {
            b'(' => {
                self.i += 1;
                let v = self.expr();
                self.skip_ws();
                if self.peek() == b')' {
                    self.i += 1;
                }
                v
            }
            b'-' => {
                self.i += 1;
                self.factor().wrapping_neg()
            }
            _ => self.number(),
        }
    }

    fn number(&mut self) -> i64 {
        self.skip_ws();
        let mut v: i64 = 0;
        while self.peek().is_ascii_digit() {
            v = v.wrapping_mul(10).wrapping_add((self.peek() - b'0') as i64);
            self.i += 1;
        }
        v
    }
}
