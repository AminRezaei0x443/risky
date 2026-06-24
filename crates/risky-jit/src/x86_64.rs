//! x86_64 machine-code emission scaffold.
//!
//! M11.1 keeps this intentionally small: enough to prove executable
//! memory, calling convention, and byte emission on x86_64 before the
//! RV64 baseline compiler is ported in M11.2+.

/// Integer 64-bit register in x86_64 encoding order.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Reg64 {
    /// Accumulator / return register.
    Rax = 0,
    /// Counter register.
    Rcx = 1,
    /// Data register.
    Rdx = 2,
    /// Base register.
    Rbx = 3,
    /// Stack pointer.
    Rsp = 4,
    /// Frame pointer.
    Rbp = 5,
    /// Source index.
    Rsi = 6,
    /// Destination index / first SysV integer argument.
    Rdi = 7,
    /// Extended register r8.
    R8 = 8,
    /// Extended register r9.
    R9 = 9,
    /// Extended register r10.
    R10 = 10,
    /// Extended register r11.
    R11 = 11,
    /// Extended register r12.
    R12 = 12,
    /// Extended register r13.
    R13 = 13,
    /// Extended register r14.
    R14 = 14,
    /// Extended register r15.
    R15 = 15,
}

impl Reg64 {
    #[inline]
    const fn low3(self) -> u8 {
        (self as u8) & 0b111
    }

    #[inline]
    const fn high(self) -> bool {
        ((self as u8) & 0b1000) != 0
    }
}

/// Byte emitter for a single x86_64 code buffer.
#[derive(Clone, Debug, Default)]
pub struct Emit {
    bytes: Vec<u8>,
}

impl Emit {
    /// Start an empty emitter.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Borrow emitted bytes.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Consume the emitter and return its byte buffer.
    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    /// Number of emitted bytes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    /// True when no bytes have been emitted.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// Emit `ret`.
    pub fn ret(&mut self) {
        self.bytes.push(0xc3);
    }

    /// Emit `mov dst, imm64`.
    pub fn mov_ri64(&mut self, dst: Reg64, imm: u64) {
        self.rex(true, false, false, dst.high());
        self.bytes.push(0xb8 + dst.low3());
        self.bytes.extend_from_slice(&imm.to_le_bytes());
    }

    /// Emit `mov dst, src`.
    pub fn mov_rr64(&mut self, dst: Reg64, src: Reg64) {
        self.rex(true, src.high(), false, dst.high());
        self.bytes.push(0x89);
        self.modrm(0b11, src.low3(), dst.low3());
    }

    /// Emit `mov rax, [rip + disp32]`.
    pub fn mov_rax_rip_disp32(&mut self, disp: i32) {
        self.bytes.extend_from_slice(&[0x48, 0x8b, 0x05]);
        self.bytes.extend_from_slice(&disp.to_le_bytes());
    }

    #[inline]
    fn rex(&mut self, w: bool, r: bool, x: bool, b: bool) {
        let byte =
            0x40 | (u8::from(w) << 3) | (u8::from(r) << 2) | (u8::from(x) << 1) | u8::from(b);
        self.bytes.push(byte);
    }

    #[inline]
    fn modrm(&mut self, mode: u8, reg: u8, rm: u8) {
        self.bytes
            .push((mode << 6) | ((reg & 0b111) << 3) | (rm & 0b111));
    }
}

#[cfg(test)]
mod tests {
    use super::{Emit, Reg64};
    use crate::ExecMem;

    fn run0(bytes: &[u8]) -> u64 {
        let mut mem = ExecMem::alloc(bytes.len()).unwrap();
        mem.write(bytes);
        mem.finalize();
        let f: extern "C" fn() -> u64 = unsafe { mem.as_fn() };
        f()
    }

    fn run1(bytes: &[u8], arg: u64) -> u64 {
        let mut mem = ExecMem::alloc(bytes.len()).unwrap();
        mem.write(bytes);
        mem.finalize();
        let f: extern "C" fn(u64) -> u64 = unsafe { mem.as_fn() };
        f(arg)
    }

    #[test]
    fn emits_return_constant() {
        let mut e = Emit::new();
        e.mov_ri64(Reg64::Rax, 0x1234);
        e.ret();
        assert_eq!(run0(e.bytes()), 0x1234);
    }

    #[test]
    fn emits_sysv_first_arg_identity() {
        let mut e = Emit::new();
        e.mov_rr64(Reg64::Rax, Reg64::Rdi);
        e.ret();
        assert_eq!(run1(e.bytes(), 99), 99);
    }

    #[test]
    fn emits_extended_register_encoding() {
        let mut e = Emit::new();
        e.mov_ri64(Reg64::R8, 0x55);
        e.mov_rr64(Reg64::Rax, Reg64::R8);
        e.ret();
        assert_eq!(run0(e.bytes()), 0x55);
    }
}
