//! 64-bit bit-vector values, booleans, and byte-addressed memory, with two
//! implementations: concrete values ([`Concrete`]) and SMT-LIB terms
//! ([`Smt`]).
//!
//! The guest and IR semantics are written once against [`Bv`]. Tests run
//! them on concrete values against Risky's interpreter; validation runs them
//! on terms and asks Z3 whether two results can differ. The primitive
//! operations have exactly the SMT-LIB `QF_ABV` semantics (for example,
//! unsigned division by zero gives all ones), so the two implementations
//! agree by construction of each primitive, which the tests also check.

use std::collections::BTreeMap;
use std::fmt::Write as _;

/// Values, booleans, and memory, and the primitive operations on them.
pub trait Bv {
    /// A 64-bit value.
    type V: Clone + std::fmt::Debug;
    /// A boolean.
    type B: Clone;
    /// Byte-addressed guest memory.
    type M: Clone;

    fn konst(&mut self, v: u64) -> Self::V;
    fn add(&mut self, a: &Self::V, b: &Self::V) -> Self::V;
    fn sub(&mut self, a: &Self::V, b: &Self::V) -> Self::V;
    fn and(&mut self, a: &Self::V, b: &Self::V) -> Self::V;
    fn or(&mut self, a: &Self::V, b: &Self::V) -> Self::V;
    fn xor(&mut self, a: &Self::V, b: &Self::V) -> Self::V;
    /// `bvshl`: 0 for a shift of 64 or more.
    fn shl(&mut self, a: &Self::V, b: &Self::V) -> Self::V;
    /// `bvlshr`.
    fn lshr(&mut self, a: &Self::V, b: &Self::V) -> Self::V;
    /// `bvashr`.
    fn ashr(&mut self, a: &Self::V, b: &Self::V) -> Self::V;
    /// Low 64 bits of the product.
    fn mul(&mut self, a: &Self::V, b: &Self::V) -> Self::V;
    /// High 64 bits of the 128-bit product of `a` and `b`, each taken as
    /// signed (`true`) or unsigned.
    fn mul_hi(&mut self, a: &Self::V, a_signed: bool, b: &Self::V, b_signed: bool) -> Self::V;
    /// `bvudiv`: all ones for a zero divisor.
    fn udiv(&mut self, a: &Self::V, b: &Self::V) -> Self::V;
    /// `bvurem`: `a` for a zero divisor.
    fn urem(&mut self, a: &Self::V, b: &Self::V) -> Self::V;
    /// `bvsdiv`: rounds toward zero; for a zero divisor, -1 if `a >= 0` and
    /// 1 otherwise; `MIN / -1` wraps to `MIN`.
    fn sdiv(&mut self, a: &Self::V, b: &Self::V) -> Self::V;
    /// `bvsrem`: the sign of `a`; `a` for a zero divisor.
    fn srem(&mut self, a: &Self::V, b: &Self::V) -> Self::V;
    /// Sign-extend the low `bits` bits.
    fn sext(&mut self, a: &Self::V, bits: u32) -> Self::V;
    /// Zero-extend the low `bits` bits.
    fn zext(&mut self, a: &Self::V, bits: u32) -> Self::V;

    fn eq(&mut self, a: &Self::V, b: &Self::V) -> Self::B;
    fn ult(&mut self, a: &Self::V, b: &Self::V) -> Self::B;
    fn slt(&mut self, a: &Self::V, b: &Self::V) -> Self::B;
    fn not(&mut self, a: &Self::B) -> Self::B;
    fn and_b(&mut self, a: &Self::B, b: &Self::B) -> Self::B;
    fn or_b(&mut self, a: &Self::B, b: &Self::B) -> Self::B;
    fn ite(&mut self, c: &Self::B, a: &Self::V, b: &Self::V) -> Self::V;

    /// The little-endian value of `bytes` bytes at `addr` (wrapping),
    /// zero-extended.
    fn load(&mut self, m: &Self::M, addr: &Self::V, bytes: u32) -> Self::V;
    /// Memory with the low `bytes` bytes of `v` written at `addr`.
    fn store(&mut self, m: &Self::M, addr: &Self::V, v: &Self::V, bytes: u32) -> Self::M;
}

// ---------------------------------------------------------------------------
// Concrete values
// ---------------------------------------------------------------------------

/// Concrete memory: explicit writes over a fixed pseudo-random background.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Memory {
    seed: u64,
    writes: BTreeMap<u64, u8>,
}

impl Memory {
    /// Memory whose unwritten bytes are a function of `seed` and the address.
    #[must_use]
    pub fn new(seed: u64) -> Self {
        Self { seed, writes: BTreeMap::new() }
    }

    /// The byte at `addr`.
    #[must_use]
    pub fn byte(&self, addr: u64) -> u8 {
        self.writes.get(&addr).copied().unwrap_or_else(|| {
            let mut x = addr ^ self.seed.rotate_left(17) ^ 0x9e37_79b9_7f4a_7c15;
            x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            (x ^ (x >> 31)) as u8
        })
    }

    /// Write `byte` at `addr`.
    pub fn set(&mut self, addr: u64, byte: u8) {
        self.writes.insert(addr, byte);
    }

    /// The addresses written, with their bytes.
    pub fn writes(&self) -> impl Iterator<Item = (u64, u8)> + '_ {
        self.writes.iter().map(|(&a, &b)| (a, b))
    }
}

/// Evaluate on concrete values.
#[derive(Default)]
pub struct Concrete;

fn mask(bits: u32) -> u64 {
    if bits >= 64 { u64::MAX } else { (1 << bits) - 1 }
}

impl Bv for Concrete {
    type V = u64;
    type B = bool;
    type M = Memory;

    fn konst(&mut self, v: u64) -> u64 {
        v
    }
    fn add(&mut self, a: &u64, b: &u64) -> u64 {
        a.wrapping_add(*b)
    }
    fn sub(&mut self, a: &u64, b: &u64) -> u64 {
        a.wrapping_sub(*b)
    }
    fn and(&mut self, a: &u64, b: &u64) -> u64 {
        a & b
    }
    fn or(&mut self, a: &u64, b: &u64) -> u64 {
        a | b
    }
    fn xor(&mut self, a: &u64, b: &u64) -> u64 {
        a ^ b
    }
    fn shl(&mut self, a: &u64, b: &u64) -> u64 {
        if *b >= 64 { 0 } else { a << b }
    }
    fn lshr(&mut self, a: &u64, b: &u64) -> u64 {
        if *b >= 64 { 0 } else { a >> b }
    }
    fn ashr(&mut self, a: &u64, b: &u64) -> u64 {
        ((*a as i64) >> (*b).min(63)) as u64
    }
    fn mul(&mut self, a: &u64, b: &u64) -> u64 {
        a.wrapping_mul(*b)
    }
    fn mul_hi(&mut self, a: &u64, a_signed: bool, b: &u64, b_signed: bool) -> u64 {
        let wide = |v: u64, s: bool| if s { i128::from(v as i64) } else { i128::from(v) };
        (wide(*a, a_signed).wrapping_mul(wide(*b, b_signed)) >> 64) as u64
    }
    fn udiv(&mut self, a: &u64, b: &u64) -> u64 {
        a.checked_div(*b).unwrap_or(u64::MAX)
    }
    fn urem(&mut self, a: &u64, b: &u64) -> u64 {
        if *b == 0 { *a } else { a % b }
    }
    fn sdiv(&mut self, a: &u64, b: &u64) -> u64 {
        let (a, b) = (*a as i64, *b as i64);
        if b == 0 { (if a >= 0 { -1 } else { 1 }) as u64 } else { a.wrapping_div(b) as u64 }
    }
    fn srem(&mut self, a: &u64, b: &u64) -> u64 {
        let (x, y) = (*a as i64, *b as i64);
        if y == 0 { *a } else { x.wrapping_rem(y) as u64 }
    }
    fn sext(&mut self, a: &u64, bits: u32) -> u64 {
        let s = 64 - bits;
        (((*a << s) as i64) >> s) as u64
    }
    fn zext(&mut self, a: &u64, bits: u32) -> u64 {
        a & mask(bits)
    }
    fn eq(&mut self, a: &u64, b: &u64) -> bool {
        a == b
    }
    fn ult(&mut self, a: &u64, b: &u64) -> bool {
        a < b
    }
    fn slt(&mut self, a: &u64, b: &u64) -> bool {
        (*a as i64) < (*b as i64)
    }
    fn not(&mut self, a: &bool) -> bool {
        !a
    }
    fn and_b(&mut self, a: &bool, b: &bool) -> bool {
        *a && *b
    }
    fn or_b(&mut self, a: &bool, b: &bool) -> bool {
        *a || *b
    }
    fn ite(&mut self, c: &bool, a: &u64, b: &u64) -> u64 {
        if *c { *a } else { *b }
    }
    fn load(&mut self, m: &Memory, addr: &u64, bytes: u32) -> u64 {
        (0..bytes).rev().fold(0, |v, k| (v << 8) | u64::from(m.byte(addr.wrapping_add(u64::from(k)))))
    }
    fn store(&mut self, m: &Memory, addr: &u64, v: &u64, bytes: u32) -> Memory {
        let mut m = m.clone();
        for k in 0..bytes {
            m.set(addr.wrapping_add(u64::from(k)), (v >> (8 * k)) as u8);
        }
        m
    }
}

// ---------------------------------------------------------------------------
// SMT-LIB terms
// ---------------------------------------------------------------------------

/// Builds SMT-LIB definitions. Every value, boolean, and memory is a
/// defined constant (`t<n>`), so shared subterms are written once.
///
/// Two simplifications keep equal things syntactically equal, which Z3
/// then recognizes without reasoning about the operations (proving two
/// separately built dividers equal, for instance, is very slow):
/// identical expressions get the same name, and a load whose address term
/// is the address term of the store that produced the memory, and no
/// wider, is that store's value (its low bytes). Masks with low ones
/// are written as zero extensions, adding zero is dropped, and nested
/// extensions are collapsed, so the IR's forwarded values (`AndI`,
/// `AddIW` by 0) and the guest's loads meet in one form. All of these are
/// exact.
#[derive(Default)]
pub struct Smt {
    out: String,
    next: usize,
    names: std::collections::HashMap<(String, String), String>,
    /// For each memory defined by a store: the address, value, and width.
    stores: std::collections::HashMap<String, (String, String, u32)>,
    /// For each value defined as an extension: signed, operand, and bits.
    exts: std::collections::HashMap<String, (bool, String, u32)>,
}

/// The value of a constant term.
fn konst_of(c: &str) -> Option<u64> {
    u64::from_str_radix(c.strip_prefix("#x")?, 16).ok()
}

/// `k` if `c` is the constant `2^k - 1` for `0 < k < 64`.
fn low_mask(c: &str) -> Option<u32> {
    let v = u64::from_str_radix(c.strip_prefix("#x")?, 16).ok()?;
    (v != 0 && v != u64::MAX && v & (v + 1) == 0).then(|| v.count_ones())
}

const BV64: &str = "(_ BitVec 64)";
const MEM: &str = "(Array (_ BitVec 64) (_ BitVec 8))";

impl Smt {
    /// An empty set of definitions.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn define(&mut self, sort: &str, expr: &str) -> String {
        let key = (sort.to_string(), expr.to_string());
        if let Some(name) = self.names.get(&key) {
            return name.clone();
        }
        let name = format!("t{}", self.next);
        self.next += 1;
        let _ = writeln!(self.out, "(define-fun {name} () {sort} {expr})");
        self.names.insert(key, name.clone());
        name
    }

    /// A fresh unconstrained value named `name`.
    pub fn var(&mut self, name: &str) -> String {
        let _ = writeln!(self.out, "(declare-const {name} {BV64})");
        name.to_string()
    }

    /// A fresh unconstrained memory named `name`.
    pub fn memory(&mut self, name: &str) -> String {
        let _ = writeln!(self.out, "(declare-const {name} {MEM})");
        name.to_string()
    }

    /// `a = b` for memories.
    pub fn mem_eq(&mut self, a: &str, b: &str) -> String {
        self.define("Bool", &format!("(= {a} {b})"))
    }

    /// The conjunction of `bs` (true if empty).
    pub fn all(&mut self, bs: &[String]) -> String {
        if bs.is_empty() {
            return "true".to_string();
        }
        self.define("Bool", &format!("(and true {})", bs.join(" ")))
    }

    /// The definitions so far.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.out
    }

    fn bin(&mut self, op: &str, a: &str, b: &str) -> String {
        // Fold constants (with the concrete semantics), so a sum of
        // constants meets the constant the IR has for a fused pair.
        if let (Some(x), Some(y)) = (konst_of(a), konst_of(b)) {
            let mut c = Concrete;
            let v = match op {
                "bvadd" => Some(c.add(&x, &y)),
                "bvsub" => Some(c.sub(&x, &y)),
                "bvand" => Some(c.and(&x, &y)),
                "bvor" => Some(c.or(&x, &y)),
                "bvxor" => Some(c.xor(&x, &y)),
                "bvshl" => Some(c.shl(&x, &y)),
                "bvlshr" => Some(c.lshr(&x, &y)),
                "bvashr" => Some(c.ashr(&x, &y)),
                "bvmul" => Some(c.mul(&x, &y)),
                _ => None,
            };
            if let Some(v) = v {
                return self.konst(v);
            }
        }
        self.define(BV64, &format!("({op} {a} {b})"))
    }

    /// Extend the low `bits` bits of `a`. Only those bits of the operand
    /// matter, so an operand that is itself an extension of at least
    /// `bits` bits is replaced by its own operand.
    fn extend(&mut self, a: &str, bits: u32, signed: bool) -> String {
        if bits >= 64 {
            return a.to_string();
        }
        if let Some(v) = konst_of(a) {
            let mut c = Concrete;
            return self.konst(if signed { c.sext(&v, bits) } else { c.zext(&v, bits) });
        }
        let mut a = a.to_string();
        while let Some((_, inner, b)) = self.exts.get(&a).cloned() {
            if b < bits {
                break;
            }
            a = inner;
        }
        let kind = if signed { "sign_extend" } else { "zero_extend" };
        let expr = format!("((_ {kind} {}) ((_ extract {} 0) {a}))", 64 - bits, bits - 1);
        let name = self.define(BV64, &expr);
        self.exts.insert(name.clone(), (signed, a, bits));
        name
    }
}

impl Bv for Smt {
    type V = String;
    type B = String;
    type M = String;

    fn konst(&mut self, v: u64) -> String {
        format!("#x{v:016x}")
    }
    fn add(&mut self, a: &String, b: &String) -> String {
        let zero = self.konst(0);
        if *b == zero {
            return a.clone();
        }
        if *a == zero {
            return b.clone();
        }
        self.bin("bvadd", a, b)
    }
    fn sub(&mut self, a: &String, b: &String) -> String {
        self.bin("bvsub", a, b)
    }
    fn and(&mut self, a: &String, b: &String) -> String {
        if let Some(k) = low_mask(b) {
            return self.zext(a, k);
        }
        if let Some(k) = low_mask(a) {
            return self.zext(b, k);
        }
        self.bin("bvand", a, b)
    }
    fn or(&mut self, a: &String, b: &String) -> String {
        self.bin("bvor", a, b)
    }
    fn xor(&mut self, a: &String, b: &String) -> String {
        self.bin("bvxor", a, b)
    }
    fn shl(&mut self, a: &String, b: &String) -> String {
        self.bin("bvshl", a, b)
    }
    fn lshr(&mut self, a: &String, b: &String) -> String {
        self.bin("bvlshr", a, b)
    }
    fn ashr(&mut self, a: &String, b: &String) -> String {
        self.bin("bvashr", a, b)
    }
    fn mul(&mut self, a: &String, b: &String) -> String {
        self.bin("bvmul", a, b)
    }
    fn mul_hi(&mut self, a: &String, a_signed: bool, b: &String, b_signed: bool) -> String {
        let ext = |s: bool| if s { "sign_extend" } else { "zero_extend" };
        let expr = format!(
            "((_ extract 127 64) (bvmul ((_ {} 64) {a}) ((_ {} 64) {b})))",
            ext(a_signed),
            ext(b_signed)
        );
        self.define(BV64, &expr)
    }
    fn udiv(&mut self, a: &String, b: &String) -> String {
        self.bin("bvudiv", a, b)
    }
    fn urem(&mut self, a: &String, b: &String) -> String {
        self.bin("bvurem", a, b)
    }
    fn sdiv(&mut self, a: &String, b: &String) -> String {
        self.bin("bvsdiv", a, b)
    }
    fn srem(&mut self, a: &String, b: &String) -> String {
        self.bin("bvsrem", a, b)
    }
    fn sext(&mut self, a: &String, bits: u32) -> String {
        self.extend(a, bits, true)
    }
    fn zext(&mut self, a: &String, bits: u32) -> String {
        self.extend(a, bits, false)
    }
    fn eq(&mut self, a: &String, b: &String) -> String {
        self.define("Bool", &format!("(= {a} {b})"))
    }
    fn ult(&mut self, a: &String, b: &String) -> String {
        self.define("Bool", &format!("(bvult {a} {b})"))
    }
    fn slt(&mut self, a: &String, b: &String) -> String {
        self.define("Bool", &format!("(bvslt {a} {b})"))
    }
    fn not(&mut self, a: &String) -> String {
        self.define("Bool", &format!("(not {a})"))
    }
    fn and_b(&mut self, a: &String, b: &String) -> String {
        self.define("Bool", &format!("(and {a} {b})"))
    }
    fn or_b(&mut self, a: &String, b: &String) -> String {
        self.define("Bool", &format!("(or {a} {b})"))
    }
    fn ite(&mut self, c: &String, a: &String, b: &String) -> String {
        self.define(BV64, &format!("(ite {c} {a} {b})"))
    }
    fn load(&mut self, m: &String, addr: &String, bytes: u32) -> String {
        if let Some((a, v, width)) = self.stores.get(m).cloned()
            && a == *addr
            && bytes <= width
        {
            return self.zext(&v, 8 * bytes);
        }
        let parts: Vec<String> = (0..bytes)
            .rev()
            .map(|k| format!("(select {m} (bvadd {addr} #x{:016x}))", u64::from(k)))
            .collect();
        let value = if bytes == 1 { parts[0].clone() } else { format!("(concat {})", parts.join(" ")) };
        let expr = if bytes == 8 { value } else { format!("((_ zero_extend {}) {value})", 64 - 8 * bytes) };
        self.define(BV64, &expr)
    }
    fn store(&mut self, m: &String, addr: &String, v: &String, bytes: u32) -> String {
        let mut expr = m.clone();
        for k in 0..bytes {
            expr = format!(
                "(store {expr} (bvadd {addr} #x{:016x}) ((_ extract {} {}) {v}))",
                u64::from(k),
                8 * k + 7,
                8 * k
            );
        }
        let name = self.define(MEM, &expr);
        self.stores.insert(name.clone(), (addr.clone(), v.clone(), bytes));
        name
    }
}
