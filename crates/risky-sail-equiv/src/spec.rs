//! Runtime support for the generated Sail specifications.
//!
//! Each trace function in [`crate::generated`] evaluates one path of the Sail
//! model's `execute` for an instruction form: it reads the opcode's symbolic
//! fields and the initial registers from an [`Env`], returns `None` as soon
//! as its path condition fails, and otherwise records the path's effects in
//! the [`Env`]. Bit-vectors are `u128` values masked to their width; the
//! helpers below give SMT-LIB semantics for the operations whose Rust
//! counterparts differ (shifts by the width or more, division by zero,
//! signed operations).

/// What a Sail path returns from `execute`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SailResult {
    /// `Retire_Success`.
    Retire,
    /// `Illegal_Instruction`.
    Illegal,
    /// `Memory_Exception(vaddr, kind)`.
    MemoryException(u64, Exception),
    /// `Trap(..)`, which `ECALL` and `EBREAK` return.
    Trap,
    /// Any other result.
    Other(&'static str),
}

/// The Sail `ExceptionType` of a `Memory_Exception`. (An enum rather than
/// the constructor's name: comparing strings makes Kani unroll `memcmp`.)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exception {
    /// `E_Load_Addr_Align`.
    LoadAddrAlign,
    /// `E_SAMO_Addr_Align`.
    SamoAddrAlign,
    /// `E_Load_Access_Fault`.
    LoadAccessFault,
    /// `E_SAMO_Access_Fault`.
    SamoAccessFault,
    /// `E_Breakpoint`.
    Breakpoint,
    /// Any other exception type.
    Other,
}

/// One instruction form: concrete opcode bits and symbolic fields. The
/// traces Isla found for it are called directly by the form's generated
/// `check_*` function: Kani handles direct calls far better than calls
/// through function pointers.
pub struct Form {
    /// Name, with a suffix for the register pattern (`_rd0`, `_alias`).
    pub name: &'static str,
    /// The opcode with every symbolic field zero.
    pub fixed: u32,
    /// Width of the encoding in bits (16 or 32).
    pub bits: u32,
    /// Length in bytes.
    pub length: u64,
    /// `(name, width, lowest bit)` of each symbolic field.
    pub fields: &'static [(&'static str, u32, u32)],
    /// Bytes a load, store, or AMO accesses (for the RAM assumption); 0
    /// for other instructions.
    pub access: u64,
    /// For multiplications and divisions whose proof needs the high half of
    /// a product or a quotient: the operand width (64, or 32 for the word
    /// forms) whose values Kani bounds (see `check::small_operand`). 0 for
    /// other forms, which are proved for all values.
    pub bounded: u32,
}

/// Source of values the specification does not determine: symbolic under
/// Kani, pseudo-random in tests.
pub trait Source {
    /// A value with arbitrary bits.
    fn any(&self) -> u128;
}

/// Most memory accesses one instruction makes (an AMO reads and writes).
pub const MAX_ACCESSES: usize = 2;

/// Inputs and recorded effects for evaluating one trace.
pub struct Env<'a, S: Source> {
    pub(crate) segs: &'a [(&'static str, u128)],
    pub(crate) x_in: &'a [u64; 32],
    pub(crate) pc_in: u64,
    pub(crate) length: u64,
    /// The values Risky's memory returned for its reads, in order. The
    /// k-th Sail read takes the k-th value, so both sides see the same data.
    pub(crate) risky_read_values: &'a [u64; MAX_ACCESSES],
    /// How many of `risky_read_values` Risky read.
    pub(crate) risky_reads: usize,
    pub(crate) source: &'a S,

    /// Final integer registers.
    pub x: [u64; 32],
    /// `nextPC` if the path wrote it.
    pub next_pc: Option<u64>,
    /// `(address, size)` of each read, in order.
    pub reads: [(u64, usize); MAX_ACCESSES],
    pub n_reads: usize,
    /// `(address, value, size)` of each write, in order.
    pub writes: [(u64, u64, usize); MAX_ACCESSES],
    pub n_writes: usize,
    /// The path's `ExecutionResult`.
    pub result: Option<SailResult>,
    /// A register outside the comparison that the path wrote, if any.
    pub unmodeled: Option<&'static str>,
    /// The path made more memory accesses than [`MAX_ACCESSES`], or more
    /// reads than Risky did.
    pub overflow: bool,
}

impl<'a, S: Source> Env<'a, S> {
    pub(crate) fn new(
        segs: &'a [(&'static str, u128)],
        x_in: &'a [u64; 32],
        pc_in: u64,
        length: u64,
        risky_read_values: &'a [u64; MAX_ACCESSES],
        risky_reads: usize,
        source: &'a S,
    ) -> Self {
        Self {
            segs,
            x_in,
            pc_in,
            length,
            risky_read_values,
            risky_reads,
            source,
            x: *x_in,
            next_pc: None,
            reads: [(0, 0); MAX_ACCESSES],
            n_reads: 0,
            writes: [(0, 0, 0); MAX_ACCESSES],
            n_writes: 0,
            result: None,
            unmodeled: None,
            overflow: false,
        }
    }

    /// The value of the form's `k`-th opcode field.
    pub fn seg(&self, k: usize) -> u128 {
        self.segs[k].1
    }

    /// The initial value of `x<n>`.
    pub fn x(&self, n: usize) -> u128 {
        u128::from(self.x_in[n])
    }

    /// The address of the instruction.
    pub fn pc(&self) -> u128 {
        u128::from(self.pc_in)
    }

    /// `nextPC` as the Sail model's step sets it before `execute`: the
    /// address of the following instruction.
    pub fn next_pc(&self) -> u128 {
        u128::from(self.pc_in.wrapping_add(self.length))
    }

    /// A value the trace leaves unconstrained, `width` bits wide.
    pub fn free(&self, width: u32) -> u128 {
        let v = self.source.any();
        if width >= 128 { v } else { v & ((1u128 << width) - 1) }
    }

    /// An unconstrained boolean.
    pub fn free_bool(&self) -> bool {
        self.source.any() & 1 == 1
    }

    pub fn write_x(&mut self, n: usize, value: u64) {
        self.x[n] = value;
    }

    pub fn write_next_pc(&mut self, value: u64) {
        self.next_pc = Some(value);
    }

    pub fn result(&mut self, r: SailResult) {
        self.result = Some(r);
    }

    pub fn unmodeled(&mut self, name: &'static str) {
        self.unmodeled.get_or_insert(name);
    }

    pub fn read_mem(&mut self, addr: u64, size: usize) -> u128 {
        if self.n_reads == MAX_ACCESSES {
            self.overflow = true;
            return self.free(64);
        }
        self.reads[self.n_reads] = (addr, size);
        let k = self.n_reads;
        self.n_reads += 1;
        // (`risky_reads` may be symbolic for Kani; indexing with the
        // concrete `k` keeps the array access cheap.)
        if k < self.risky_reads {
            u128::from(self.risky_read_values[k])
        } else {
            self.overflow = true;
            self.free((8 * size) as u32)
        }
    }

    pub fn write_mem(&mut self, addr: u64, value: u64, size: usize) {
        if self.n_writes == MAX_ACCESSES {
            self.overflow = true;
            return;
        }
        self.writes[self.n_writes] = (addr, value, size);
        self.n_writes += 1;
    }
}

#[inline]
pub(crate) fn m(w: u32) -> u128 {
    if w >= 128 { u128::MAX } else { (1u128 << w) - 1 }
}

/// Sign-extend the low `from` bits of `x` to `to` bits.
#[inline]
pub fn sext(x: u128, from: u32, to: u32) -> u128 {
    let s = 128 - from;
    ((((x << s) as i128) >> s) as u128) & m(to)
}

/// `x` as a signed `w`-bit value.
#[inline]
pub fn signed(x: u128, w: u32) -> i128 {
    let s = 128 - w;
    ((x << s) as i128) >> s
}

#[inline]
pub fn shl(x: u128, y: u128, w: u32) -> u128 {
    if y >= u128::from(w) { 0 } else { (x << y) & m(w) }
}

#[inline]
pub fn lshr(x: u128, y: u128, w: u32) -> u128 {
    if y >= u128::from(w) { 0 } else { x >> y }
}

#[inline]
pub fn ashr(x: u128, y: u128, w: u32) -> u128 {
    let s = signed(x, w);
    let r = if y >= u128::from(w) { s >> (w - 1) } else { s >> y };
    (r as u128) & m(w)
}

/// SMT-LIB `bvudiv`: division by zero gives all ones.
#[inline]
pub fn udiv(x: u128, y: u128, w: u32) -> u128 {
    x.checked_div(y).unwrap_or(m(w))
}

/// SMT-LIB `bvurem`: remainder by zero gives the dividend.
#[inline]
pub fn urem(x: u128, y: u128, _w: u32) -> u128 {
    if y == 0 { x } else { x % y }
}

/// SMT-LIB `bvsdiv`.
#[inline]
pub fn sdiv(x: u128, y: u128, w: u32) -> u128 {
    let (a, b) = (signed(x, w), signed(y, w));
    let r = if b == 0 {
        if a < 0 { 1 } else { -1 }
    } else {
        a.wrapping_div(b)
    };
    (r as u128) & m(w)
}

/// SMT-LIB `bvsrem`: the sign follows the dividend.
#[inline]
pub fn srem(x: u128, y: u128, w: u32) -> u128 {
    let (a, b) = (signed(x, w), signed(y, w));
    let r = if b == 0 { a } else { a.wrapping_rem(b) };
    (r as u128) & m(w)
}

/// SMT-LIB `bvsrem` by `2^k` (`0 < k < w`), without a divider: the
/// remainder of the magnitude, with the dividend's sign.
#[inline]
pub fn srem_pow2(x: u128, k: u32, w: u32) -> u128 {
    let low = (1u128 << k) - 1;
    let r = if signed(x, w) < 0 {
        let mag = (0u128.wrapping_sub(x)) & m(w);
        0u128.wrapping_sub(mag & low)
    } else {
        x & low
    };
    r & m(w)
}

macro_rules! narrow_division {
    ($n:literal, $u:ty, $i:ty, $udiv:ident, $urem:ident, $sdiv:ident, $srem:ident) => {
        #[doc = concat!("SMT-LIB `bvudiv` at width `w > ", $n, "` of operands below `2^", $n, "`, dividing at ", $n, " bits. Also `bvsdiv` of such operands, which are non-negative.")]
        #[inline]
        pub fn $udiv(x: u128, y: u128, w: u32) -> u128 {
            if y == 0 { m(w) } else { u128::from(x as $u / y as $u) }
        }

        #[doc = concat!("SMT-LIB `bvurem` at width `w > ", $n, "` of operands below `2^", $n, "`, dividing at ", $n, " bits. Also `bvsrem` and `bvsmod` of such operands.")]
        #[inline]
        pub fn $urem(x: u128, y: u128, _w: u32) -> u128 {
            if y == 0 { x } else { u128::from(x as $u % y as $u) }
        }

        #[doc = concat!("SMT-LIB `bvsdiv` at width `w > ", $n, "` of operands that are sign extensions of ", $n, "-bit values, dividing at ", $n, " bits. The one quotient that does not fit, `MIN / -1`, is `2^", $n, " / 2`.")]
        #[inline]
        pub fn $sdiv(x: u128, y: u128, w: u32) -> u128 {
            let (a, b) = (x as $u as $i, y as $u as $i);
            if b == 0 {
                if a < 0 { 1 } else { m(w) }
            } else if a == <$i>::MIN && b == -1 {
                1 << ($n - 1)
            } else {
                sext(u128::from(a.wrapping_div(b) as $u), $n, w)
            }
        }

        #[doc = concat!("SMT-LIB `bvsrem` at width `w > ", $n, "` of operands that are sign extensions of ", $n, "-bit values, dividing at ", $n, " bits.")]
        #[inline]
        pub fn $srem(x: u128, y: u128, w: u32) -> u128 {
            let (a, b) = (x as $u as $i, y as $u as $i);
            if b == 0 { x } else { sext(u128::from(a.wrapping_rem(b) as $u), $n, w) }
        }
    };
}

narrow_division!(32, u32, i32, udiv_u32, urem_u32, sdiv_i32, srem_i32);
narrow_division!(64, u64, i64, udiv_u64, urem_u64, sdiv_i64, srem_i64);

/// SMT-LIB `bvsmod`: the sign follows the divisor.
#[inline]
pub fn smod(x: u128, y: u128, w: u32) -> u128 {
    let (a, b) = (signed(x, w), signed(y, w));
    let r = if b == 0 {
        a
    } else {
        let r = a.wrapping_rem(b);
        if r != 0 && (r < 0) != (b < 0) { r + b } else { r }
    };
    (r as u128) & m(w)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The 64-bit division helpers equal the wide operations they replace,
    /// on boundary and pseudo-random operands.
    #[test]
    fn narrow_division_matches_wide() {
        let mut vals: Vec<u64> = vec![0, 1, 2, 3, 7, 0x7fff_ffff, 0x8000_0000, 0xffff_ffff, i64::MAX as u64, i64::MIN as u64, u64::MAX, u64::MAX - 1];
        let mut x: u64 = 0x0123_4567_89ab_cdef;
        for _ in 0..200 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            vals.push(x);
            vals.push(x >> (x % 64));
        }
        type Helpers = [fn(u128, u128, u32) -> u128; 4];
        let sets: [(u32, Helpers); 2] = [
            (32, [udiv_u32, urem_u32, sdiv_i32, srem_i32]),
            (64, [udiv_u64, urem_u64, sdiv_i64, srem_i64]),
        ];
        for (n, [ud, ur, sd, sr]) in sets {
            for w in [n + 1, 128] {
                for &a in &vals {
                    for &b in &vals {
                        let (za, zb) = (u128::from(a) & m(n), u128::from(b) & m(n));
                        assert_eq!(ud(za, zb, w), udiv(za, zb, w));
                        assert_eq!(ud(za, zb, w), sdiv(za, zb, w));
                        assert_eq!(ur(za, zb, w), urem(za, zb, w));
                        assert_eq!(ur(za, zb, w), srem(za, zb, w));
                        assert_eq!(ur(za, zb, w), smod(za, zb, w));
                        let (sa, sb) = (sext(za, n, w), sext(zb, n, w));
                        assert_eq!(sd(sa, sb, w), sdiv(sa, sb, w), "{n}: {a:#x} / {b:#x} at {w}");
                        assert_eq!(sr(sa, sb, w), srem(sa, sb, w), "{n}: {a:#x} % {b:#x} at {w}");
                    }
                }
            }
        }
    }

    #[test]
    fn srem_pow2_matches_srem() {
        let mut x: u64 = 0x1234_5678_9abc_def1;
        for _ in 0..10_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            for w in [32u32, 64, 128] {
                let v = u128::from(x).wrapping_mul(0x9e37_79b9_7f4a_7c15) & m(w);
                for k in 1..6 {
                    assert_eq!(srem_pow2(v, k, w), srem(v, 1 << k, w), "{v:#x} {k} {w}");
                }
            }
        }
    }
}
