//! IEEE 754 arithmetic for the F and D extensions, in software.
//!
//! Every operation that rounds goes through [`rustc_apfloat`], a port of
//! LLVM's `APFloat`, so results and exception flags do not depend on the host
//! FPU or its rounding mode. This module adapts it to RISC-V:
//!
//! - NaN results are the canonical quiet NaN.
//! - Status bits map to `fflags` (NV, DZ, OF, UF, NX).
//! - UF and OF follow IEEE 754 with tininess detected after rounding: they
//!   depend on the result rounded to full precision with an unbounded
//!   exponent. `APFloat` misses both at the edges of the finite range. It
//!   rounds a tiny result straight to subnormal precision and reports no
//!   underflow when that rounds up to the smallest normal number, and when a
//!   directed rounding mode saturates an overflow to the largest finite value
//!   it reports only inexact. When an inexact result is the smallest normal or
//!   the largest finite magnitude, the operation is repeated in a format with
//!   the same precision and a wider exponent to decide UF and OF.
//! - Square root, which `APFloat` lacks, is computed from an integer square
//!   root of the significand and rounded once.

use rustc_apfloat::ieee::{Double, DoubleS, IeeeFloat, Semantics, Single, SingleS};
use rustc_apfloat::{Float, FloatConvert, Round, Status, StatusAnd};

/// `fflags` bit: inexact.
pub(crate) const NX: u32 = 0x01;
/// `fflags` bit: underflow.
pub(crate) const UF: u32 = 0x02;
/// `fflags` bit: overflow.
pub(crate) const OF: u32 = 0x04;
/// `fflags` bit: divide by zero.
pub(crate) const DZ: u32 = 0x08;
/// `fflags` bit: invalid operation.
pub(crate) const NV: u32 = 0x10;

/// The canonical single-precision quiet NaN.
pub(crate) const CANONICAL_NAN_F32: u32 = 0x7fc0_0000;
/// The canonical double-precision quiet NaN.
pub(crate) const CANONICAL_NAN_F64: u64 = 0x7ff8_0000_0000_0000;

/// Single precision with an 11-bit exponent: rounding into it rounds to 24
/// bits with, for single-precision operands, an unbounded exponent.
pub(crate) struct SingleWideS;
impl Semantics for SingleWideS {
    const BITS: usize = 35;
    const EXP_BITS: usize = 11;
}

/// Double precision with a 15-bit exponent: see [`SingleWideS`].
pub(crate) struct DoubleWideS;
impl Semantics for DoubleWideS {
    const BITS: usize = 68;
    const EXP_BITS: usize = 15;
}

/// A RISC-V floating-point format: its `APFloat` type, the matching
/// wide-exponent type, and its canonical NaN.
pub(crate) trait Format {
    type S: Semantics;
    type W: Semantics;
    const CANONICAL_NAN: u128;

    /// `op` rounded to nearest, ties to even, when the operands and result
    /// are well inside the normal range; `None` otherwise. See [`fast`].
    fn fast(op: Op, a: u128, b: u128, c: u128) -> Option<(u128, u32)>;

    /// Square root rounded to nearest, ties to even, for in-band positive
    /// operands; `None` otherwise. See [`fast`].
    fn fast_sqrt(a: u128) -> Option<(u128, u32)>;

    /// `v` converted with round to nearest, ties to even.
    fn from_int_rne(v: i128) -> (u128, u32);

    /// The bit pattern `a` converted toward zero to an integer of `width`
    /// bits, when it is finite and in range; `None` otherwise.
    fn to_int_rtz(a: u128, signed: bool, width: usize) -> Option<(u64, u32)>;
}

/// Single precision (F).
pub(crate) struct F32;
impl Format for F32 {
    type S = SingleS;
    type W = SingleWideS;
    const CANONICAL_NAN: u128 = CANONICAL_NAN_F32 as u128;

    #[inline]
    fn fast(op: Op, a: u128, b: u128, c: u128) -> Option<(u128, u32)> {
        fast::f32(op, a as u32, b as u32, c as u32).map(|(r, f)| (u128::from(r), f))
    }

    #[inline]
    fn fast_sqrt(a: u128) -> Option<(u128, u32)> {
        fast::f32_sqrt(a as u32).map(|(r, f)| (u128::from(r), f))
    }

    #[inline]
    fn from_int_rne(v: i128) -> (u128, u32) {
        // Rust's integer-to-float `as` rounds to nearest, ties to even, and
        // the float-to-integer `as` of the result is exact here.
        let r = v as f32;
        (u128::from(r.to_bits()), if r as i128 == v { 0 } else { NX })
    }

    #[inline]
    fn to_int_rtz(a: u128, signed: bool, width: usize) -> Option<(u64, u32)> {
        let x = f32::from_bits(a as u32);
        // Strictly inside (lo - 1, hi + 1), so truncation is in range.
        let (lo, hi) = if signed {
            (-((1u64 << (width - 1)) as f32) - 1.0, (1u64 << (width - 1)) as f32)
        } else {
            (-1.0, ((1u128 << width) as f32))
        };
        if !(x > lo && x < hi) {
            return None;
        }
        let t = if signed { x as i64 as u64 } else { x as u64 };
        let back = if signed { t as i64 as f32 } else { t as f32 };
        let t = if width == 32 { t as u32 as i32 as i64 as u64 } else { t };
        Some((t, if back == x { 0 } else { NX }))
    }
}

/// Double precision (D).
pub(crate) struct F64;
impl Format for F64 {
    type S = DoubleS;
    type W = DoubleWideS;
    const CANONICAL_NAN: u128 = CANONICAL_NAN_F64 as u128;

    #[inline]
    fn fast(op: Op, a: u128, b: u128, c: u128) -> Option<(u128, u32)> {
        fast::f64(op, a as u64, b as u64, c as u64).map(|(r, f)| (u128::from(r), f))
    }

    #[inline]
    fn fast_sqrt(a: u128) -> Option<(u128, u32)> {
        fast::f64_sqrt(a as u64).map(|(r, f)| (u128::from(r), f))
    }

    #[inline]
    fn from_int_rne(v: i128) -> (u128, u32) {
        // Rust's integer-to-float `as` rounds to nearest, ties to even, and
        // the float-to-integer `as` of the result is exact here.
        let r = v as f64;
        (u128::from(r.to_bits()), if r as i128 == v { 0 } else { NX })
    }

    #[inline]
    fn to_int_rtz(a: u128, signed: bool, width: usize) -> Option<(u64, u32)> {
        let x = f64::from_bits(a as u64);
        // Strictly inside (lo - 1, hi + 1), so truncation is in range.
        let (lo, hi) = if signed {
            (-((1u64 << (width - 1)) as f64) - 1.0, (1u64 << (width - 1)) as f64)
        } else {
            (-1.0, ((1u128 << width) as f64))
        };
        if !(x > lo && x < hi) {
            return None;
        }
        let t = if signed { x as i64 as u64 } else { x as u64 };
        let back = if signed { t as i64 as f64 } else { t as f64 };
        let t = if width == 32 { t as u32 as i32 as i64 as u64 } else { t };
        Some((t, if back == x { 0 } else { NX }))
    }
}

/// The `APFloat` rounding mode for a static `rm` value, or `None` for the
/// reserved values 5 and 6 and for 7, which callers resolve through `frm`.
#[inline]
pub(crate) fn rounding(rm: u32) -> Option<Round> {
    match rm {
        0 => Some(Round::NearestTiesToEven),
        1 => Some(Round::TowardZero),
        2 => Some(Round::TowardNegative),
        3 => Some(Round::TowardPositive),
        4 => Some(Round::NearestTiesToAway),
        _ => None,
    }
}

#[inline]
fn flags(status: Status) -> u32 {
    let mut f = 0;
    if status.contains(Status::INVALID_OP) { f |= NV; }
    if status.contains(Status::DIV_BY_ZERO) { f |= DZ; }
    if status.contains(Status::OVERFLOW) { f |= OF; }
    if status.contains(Status::UNDERFLOW) { f |= UF; }
    if status.contains(Status::INEXACT) { f |= NX; }
    f
}

/// Result bits (NaN canonicalized) and `fflags` for a rounded result.
#[inline]
fn finish<T: Format>(r: StatusAnd<IeeeFloat<T::S>>) -> (u128, u32) {
    let bits = if r.value.is_nan() { T::CANONICAL_NAN } else { r.value.to_bits() };
    (bits, flags(r.status))
}

/// Whether `r` needs the range check described in the module
/// documentation: an inexact result whose magnitude is the smallest normal or
/// the largest finite number.
#[inline]
fn range_unsettled<S: Semantics>(r: &StatusAnd<IeeeFloat<S>>) -> bool {
    let m = r.value.abs();
    r.status.contains(Status::INEXACT)
        && (m.bitwise_eq(IeeeFloat::<S>::smallest_normalized()) || m.bitwise_eq(IeeeFloat::<S>::largest()))
}

/// Add UF or OF to `r` according to `w`, the same result rounded to the
/// same precision with an unbounded exponent.
#[inline]
fn settle_range<S: Semantics, W: Semantics>(r: &mut StatusAnd<IeeeFloat<S>>, w: IeeeFloat<W>)
where
    IeeeFloat<S>: FloatConvert<IeeeFloat<W>>,
{
    let m = w.abs();
    if m < widen::<S, W>(IeeeFloat::<S>::smallest_normalized()) {
        r.status |= Status::UNDERFLOW;
    }
    if m > widen::<S, W>(IeeeFloat::<S>::largest()) {
        r.status |= Status::OVERFLOW;
    }
}

/// Exact conversion of `x` to the wide-exponent format.
#[inline]
fn widen<S: Semantics, W: Semantics>(x: IeeeFloat<S>) -> IeeeFloat<W>
where
    IeeeFloat<S>: FloatConvert<IeeeFloat<W>>,
{
    x.convert(&mut false).value
}

/// A two- or three-operand arithmetic operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Op {
    Add,
    Sub,
    Mul,
    Div,
    /// `a * b + c`, rounded once. FMSUB, FNMSUB, and FNMADD negate operands
    /// before calling this.
    MulAdd,
}

#[inline]
fn apply<X: Float>(op: Op, a: X, b: X, c: X, round: Round) -> StatusAnd<X> {
    match op {
        Op::Add => a.add_r(b, round),
        Op::Sub => a.sub_r(b, round),
        Op::Mul => a.mul_r(b, round),
        Op::Div => a.div_r(b, round),
        Op::MulAdd => a.mul_add_r(b, c, round),
    }
}

/// `op` on the bit patterns `a`, `b`, and `c` (`c` is used only by
/// [`Op::MulAdd`]), rounded as `round`. Returns the result bits and `fflags`.
#[inline]
pub(crate) fn arith<T: Format>(op: Op, a: u128, b: u128, c: u128, round: Round) -> (u128, u32)
where
    IeeeFloat<T::S>: FloatConvert<IeeeFloat<T::W>>,
{
    if round == Round::NearestTiesToEven
        && let Some(r) = T::fast(op, a, b, c)
    {
        return r;
    }
    soft::<T>(op, a, b, c, round)
}

/// [`arith`] without the fast path.
pub(crate) fn soft<T: Format>(op: Op, a: u128, b: u128, c: u128, round: Round) -> (u128, u32)
where
    IeeeFloat<T::S>: FloatConvert<IeeeFloat<T::W>>,
{
    let a = IeeeFloat::<T::S>::from_bits(a);
    let b = IeeeFloat::<T::S>::from_bits(b);
    let c = IeeeFloat::<T::S>::from_bits(c);
    let mut r = apply(op, a, b, c, round);
    if op == Op::MulAdd
        && ((a.is_zero() && b.is_infinite()) || (a.is_infinite() && b.is_zero()))
    {
        // 0 × ∞ is invalid even when the addend is a quiet NaN, which
        // `APFloat` would otherwise propagate without raising NV.
        r.status |= Status::INVALID_OP;
    }
    if range_unsettled(&r) {
        let w = apply(op, widen::<T::S, T::W>(a), widen(b), widen(c), round);
        settle_range(&mut r, w.value);
    }
    finish::<T>(r)
}

/// Square root of the bit pattern `a`, rounded as `round`.
pub(crate) fn sqrt<T: Format>(a: u128, round: Round) -> (u128, u32) {
    if round == Round::NearestTiesToEven
        && let Some(r) = T::fast_sqrt(a)
    {
        return r;
    }
    soft_sqrt::<T>(a, round)
}

/// [`sqrt`] without the fast path.
pub(crate) fn soft_sqrt<T: Format>(a: u128, round: Round) -> (u128, u32) {
    let x = IeeeFloat::<T::S>::from_bits(a);
    if x.is_nan() {
        let f = if x.is_signaling() { NV } else { 0 };
        return (T::CANONICAL_NAN, f);
    }
    if x.is_zero() {
        return (x.to_bits(), 0); // sqrt(±0) = ±0
    }
    if x.is_negative() {
        return (T::CANONICAL_NAN, NV);
    }
    if x.is_infinite() {
        return (x.to_bits(), 0);
    }
    let p = IeeeFloat::<T::S>::PRECISION as i32;
    // x = m × 2^e with the integer significand m in [2^(p-1), 2^p).
    let e = x.ilogb() - (p - 1);
    let mut exact = false;
    let m = x.scalbn(-e).to_u128_r(p as usize, Round::TowardZero, &mut exact).value;
    debug_assert!(exact);
    // Scale m by 2^k, with e - k even, so its integer square root q has at
    // least p + 2 bits: sqrt(x) = sqrt(m × 2^k) × 2^((e - k) / 2).
    let mut k = p + 4;
    if (e - k) % 2 != 0 {
        k += 1;
    }
    let n = m << k;
    let q = n.isqrt();
    let sticky = u128::from(q * q != n);
    // sqrt(n) lies in [q, q + 1), strictly above q when the remainder is
    // non-zero. With a sticky bit below q, `2q + sticky` rounds exactly as
    // the true value does, because no rounding boundary of a p-bit result
    // lies strictly between 2q and 2q + 2 when 2q has at least p + 3 bits.
    let r = IeeeFloat::<T::S>::from_u128_r((q << 1) | sticky, round);
    // The square root of any finite value is a normal number, so scaling by
    // a power of two is exact and no result is tiny or overflows.
    let v = r.value.scalbn((e - k) / 2 - 1);
    (v.to_bits(), flags(r.status))
}

/// Convert the bit pattern `a` to an integer of `width` bits (32 or 64),
/// signed or not, rounded as `round`. Returns the result sign-extended from
/// `width` bits to 64 bits, and `fflags`.
///
/// NaN gives the largest integer; out-of-range values saturate. Both raise
/// NV only.
pub(crate) fn to_int<T: Format>(a: u128, signed: bool, width: usize, round: Round) -> (u64, u32) {
    if round == Round::TowardZero
        && let Some(r) = T::to_int_rtz(a, signed, width)
    {
        return r;
    }
    soft_to_int::<T>(a, signed, width, round)
}

/// [`to_int`] without the fast path.
pub(crate) fn soft_to_int<T: Format>(a: u128, signed: bool, width: usize, round: Round) -> (u64, u32) {
    let x = IeeeFloat::<T::S>::from_bits(a);
    let mut exact = false;
    let (v, status): (i128, Status) = if x.is_nan() {
        let max = if signed { (1i128 << (width - 1)) - 1 } else { (1i128 << width) - 1 };
        (max, Status::INVALID_OP)
    } else if signed {
        let r = x.to_i128_r(width, round, &mut exact);
        (r.value, r.status)
    } else {
        let r = x.to_u128_r(width, round, &mut exact);
        (r.value as i128, r.status)
    };
    // Invalid conversions raise NV alone.
    let f = if status.contains(Status::INVALID_OP) { NV } else { flags(status) };
    let v = v as u64;
    let v = if width == 32 { v as u32 as i32 as i64 as u64 } else { v };
    (v, f)
}

/// Convert the integer `v` to the format `T`, rounded as `round`. Returns
/// the result bits and `fflags` (NX at most).
pub(crate) fn from_int<T: Format>(v: i128, round: Round) -> (u128, u32) {
    if round == Round::NearestTiesToEven {
        return T::from_int_rne(v);
    }
    finish::<T>(IeeeFloat::<T::S>::from_i128_r(v, round))
}

/// `FCVT.S.D`: narrow the double-precision bit pattern `a`, rounded as
/// `round`. Returns the single-precision bits and `fflags`.
pub(crate) fn f64_to_f32(a: u64, round: Round) -> (u32, u32) {
    if round == Round::NearestTiesToEven {
        // Normal single-precision results well inside the range: the host
        // cast rounds to nearest, ties to even, and only NX can arise.
        let x = f64::from_bits(a);
        let m = if x < 0.0 { -x } else { x };
        if m >= 4.0 * f64::from(f32::MIN_POSITIVE) && m < f64::from(f32::MAX) / 4.0 {
            let r = x as f32;
            return (r.to_bits(), if f64::from(r) == x { 0 } else { NX });
        }
    }
    let x = Double::from_bits(u128::from(a));
    let mut loses = false;
    let mut r: StatusAnd<Single> = x.convert_r(round, &mut loses);
    if range_unsettled(&r) {
        let w: StatusAnd<IeeeFloat<SingleWideS>> = x.convert_r(round, &mut false);
        settle_range(&mut r, w.value);
    }
    let (bits, f) = finish::<F32>(r);
    (bits as u32, f)
}

/// `FCVT.D.S`: widen the single-precision bit pattern `a` (exact). Returns
/// the double-precision bits and `fflags` (NV for a signaling NaN).
pub(crate) fn f32_to_f64(a: u32) -> (u64, u32) {
    let v = f32::from_bits(a);
    if !v.is_nan() {
        return (f64::from(v).to_bits(), 0); // exact
    }
    let x = Single::from_bits(u128::from(a));
    let r: StatusAnd<Double> = x.convert(&mut false);
    let (bits, f) = finish::<F64>(r);
    (bits as u64, f)
}

/// Round-to-nearest-even fast path for [`arith`].
///
/// It accepts an operation only when every operand is finite, non-zero, and
/// within a band of exponents around 1 (|x| in [2^-60, 2^60) for single
/// precision, [2^-500, 2^500) for double), and the result is a normal number
/// at least 4 times the smallest normal and below a quarter of the largest
/// finite value. In that region no operation can be invalid, divide by zero,
/// overflow, or be tiny, so NX is the only possible flag, and it is computed
/// exactly:
///
/// - add and subtract: the host result, which IEEE 754 makes correctly
///   rounded, and Knuth's TwoSum error term, which is exact without overflow;
/// - multiply and divide: the host result, and an integer comparison of
///   significands (`a × b` is exact when its 2p-bit significand product has
///   no bits below the result's precision; `a / b` is exact when `r × b`
///   equals `a`);
/// - FMA: the sum of the exact 2p-bit product and the aligned addend in a
///   128-bit integer, rounded once; a term too small to align exactly is
///   shifted right with a sticky bit, as hardware does.
///
/// This relies on the host FPU being in its default mode (round to nearest,
/// no flush-to-zero), as Rust itself assumes, and is compiled only for
/// x86-64 and AArch64, where Rust's floating-point operations are IEEE 754
/// binary32 and binary64 operations. Everything else returns `None`.
mod fast {
    use super::{NX, Op};

    macro_rules! format_fast {
        ($name:ident, $f:ty, $u:ty, $mant:expr, $ebits:expr, $band:expr) => {
            #[inline]
            pub(crate) fn $name(op: Op, a: $u, b: $u, c: $u) -> Option<($u, u32)> {
                if !cfg!(any(target_arch = "x86_64", target_arch = "aarch64")) {
                    return None;
                }
                const MANT: u32 = $mant;
                const EMAX: i32 = (1 << ($ebits - 1)) - 1; // also the bias
                const MASK: $u = (1 << MANT) - 1;
                /// Biased exponent field.
                #[inline]
                fn exp(x: $u) -> i32 {
                    ((x >> MANT) as i32) & ((1 << $ebits) - 1)
                }
                #[inline]
                fn in_band(x: $u) -> bool {
                    let e = exp(x) - EMAX;
                    (-$band..$band).contains(&e)
                }
                /// The result is normal and well away from both ends of the
                /// finite range.
                #[inline]
                fn result_ok(r: $u) -> bool {
                    let e = exp(r);
                    (3..(2 * EMAX) - 1).contains(&e)
                }
                /// Integer significand (with the implicit bit) and the
                /// exponent of its least significant bit.
                #[inline]
                fn split(x: $u) -> (u128, i32) {
                    (u128::from((x & MASK) | (1 << MANT)), exp(x) - EMAX - MANT as i32)
                }
                if !in_band(a) || !in_band(b) || (op == Op::MulAdd && !in_band(c)) {
                    return None;
                }
                let (fa, fb) = (<$f>::from_bits(a), <$f>::from_bits(b));
                let (r, exact) = match op {
                    Op::Add | Op::Sub => {
                        let fb = if op == Op::Sub { -fb } else { fb };
                        let s = fa + fb;
                        let bb = s - fa;
                        let err = (fa - (s - bb)) + (fb - bb);
                        (s.to_bits(), err == 0.0)
                    }
                    Op::Mul => {
                        let r = (fa * fb).to_bits();
                        let (ma, _) = split(a);
                        let (mb, _) = split(b);
                        let p = ma * mb;
                        let bits = 128 - p.leading_zeros();
                        (r, p.trailing_zeros() + MANT + 1 >= bits)
                    }
                    Op::Div => {
                        let r = (fa / fb).to_bits();
                        if !result_ok(r) {
                            return None;
                        }
                        // r × b == a: mr·mb·2^(er+eb) == ma·2^ea.
                        let (ma, ea) = split(a);
                        let (mb, eb) = split(b);
                        let (mr, er) = split(r);
                        let shift = ea - er - eb;
                        // mr·mb has 2p - 1 or 2p bits, so only these shifts can match.
                        let exact = (MANT as i32..=MANT as i32 + 1).contains(&shift) && ma << shift == mr * mb;
                        (r, exact)
                    }
                    Op::MulAdd => return fma(a, b, c),
                };
                if !result_ok(r) {
                    return None;
                }
                Some((r, if exact { 0 } else { NX }))
            }
        };
    }

    format_fast!(f32_basic, f32, u32, 23, 8, 60);
    format_fast!(f64_basic, f64, u64, 52, 11, 500);

    macro_rules! format_fma {
        ($name:ident, $u:ty, $mant:expr, $ebits:expr) => {
            /// `a × b + c` for in-band operands, from the exact integer sum.
            #[inline]
            fn $name(a: $u, b: $u, c: $u) -> Option<($u, u32)> {
                const MANT: u32 = $mant;
                const EMAX: i32 = (1 << ($ebits - 1)) - 1;
                const MASK: $u = (1 << MANT) - 1;
                const SIGN: u32 = MANT + $ebits;
                let exp = |x: $u| ((x >> MANT) as i32) & ((1 << $ebits) - 1);
                let split = |x: $u| (u128::from((x & MASK) | (1 << MANT)), exp(x) - EMAX - MANT as i32, (x >> SIGN) & 1 == 1);
                let (ma, ea, sa) = split(a);
                let (mb, eb, sb) = split(b);
                let (mc, ec, sc) = split(c);
                let (p, ep, sp) = (ma * mb, ea + eb, sa != sb);
                // Place the term with the higher top bit so that its top is
                // bit 124 and the other relative to it. The leading term then
                // has at least 19 zero low bits. A trailing term that falls
                // below bit 0 is at least 2^19 times smaller and is shifted
                // right with its lost bits ORed into bit 0 ("jamming"), so
                // the sum keeps at least 123 significant bits, the rounding
                // point lies far above bit 0, and the jammed bit decides
                // only inexactness and ties, as the exact sum would.
                let pbits = 128 - p.leading_zeros() as i32;
                let cbits = MANT as i32 + 1;
                let top = (ep + pbits).max(ec + cbits);
                let base = top - 125;
                let place = |m: u128, e: i32| -> u128 {
                    let sh = e - base;
                    if sh >= 0 {
                        m << sh
                    } else if sh <= -128 {
                        u128::from(m != 0)
                    } else {
                        let k = (-sh) as u32;
                        (m >> k) | u128::from(m & ((1u128 << k) - 1) != 0)
                    }
                };
                let (tp, tc) = (place(p, ep), place(mc, ec));
                let (mag, neg) = if sp == sc {
                    (tp + tc, sp)
                } else if tp >= tc {
                    (tp - tc, sp)
                } else {
                    (tc - tp, sc)
                };
                if mag == 0 {
                    return None;
                }
                // Round to MANT + 1 bits, ties to even.
                let n = 128 - mag.leading_zeros() as i32;
                let prec = MANT as i32 + 1;
                let (mut m, mut e, inexact) = if n <= prec {
                    (mag << (prec - n), base - (prec - n), false)
                } else {
                    let k = (n - prec) as u32;
                    let m = mag >> k;
                    let rem = mag & ((1u128 << k) - 1);
                    let half = 1u128 << (k - 1);
                    let up = rem > half || (rem == half && m & 1 == 1);
                    (m + u128::from(up), base + k as i32, rem != 0)
                };
                if m == 1u128 << prec {
                    m >>= 1;
                    e += 1;
                }
                let biased = e + EMAX + MANT as i32;
                if !(3..(2 * EMAX) - 1).contains(&biased) {
                    return None;
                }
                let bits = (<$u>::from(neg) << SIGN) | ((biased as $u) << MANT) | (m as $u & MASK);
                Some((bits, if inexact { NX } else { 0 }))
            }
        };
    }

    format_fma!(f32_fma, u32, 23, 8);
    format_fma!(f64_fma, u64, 52, 11);

    #[inline]
    fn fma<U: Fma>(a: U, b: U, c: U) -> Option<(U, u32)> {
        U::fma(a, b, c)
    }

    trait Fma: Sized {
        fn fma(a: Self, b: Self, c: Self) -> Option<(Self, u32)>;
    }
    impl Fma for u32 {
        #[inline]
        fn fma(a: u32, b: u32, c: u32) -> Option<(u32, u32)> {
            f32_fma(a, b, c)
        }
    }
    impl Fma for u64 {
        #[inline]
        fn fma(a: u64, b: u64, c: u64) -> Option<(u64, u32)> {
            f64_fma(a, b, c)
        }
    }

    pub(crate) use f32_basic as f32;
    pub(crate) use f64_basic as f64;

    macro_rules! format_sqrt {
        ($name:ident, $f:ty, $u:ty, $mant:expr, $ebits:expr, $band:expr, $hw:ident) => {
            /// Square root of an in-band positive operand: the hardware
            /// square root (correctly rounded by IEEE 754), inexact unless
            /// `r × r == a` exactly.
            #[inline]
            pub(crate) fn $name(a: $u) -> Option<($u, u32)> {
                const MANT: u32 = $mant;
                const EMAX: i32 = (1 << ($ebits - 1)) - 1;
                const MASK: $u = (1 << MANT) - 1;
                if a >> (MANT + $ebits) != 0 {
                    return None; // negative
                }
                let e = ((a >> MANT) as i32) - EMAX;
                if !(-$band..$band).contains(&e) {
                    return None;
                }
                let r = $hw(<$f>::from_bits(a))?.to_bits();
                let split = |x: $u| (u128::from((x & MASK) | (1 << MANT)), ((x >> MANT) as i32) - EMAX - MANT as i32);
                let (ma, ea) = split(a);
                let (mr, er) = split(r);
                // r × r == a: mr²·2^(2er) == ma·2^ea, where mr² has 2p - 1
                // or 2p bits.
                let shift = ea - 2 * er;
                let exact = (MANT as i32..=MANT as i32 + 1).contains(&shift) && ma << shift == mr * mr;
                Some((r, if exact { 0 } else { NX }))
            }
        };
    }

    format_sqrt!(f32_sqrt, f32, u32, 23, 8, 60, hw_sqrt_f32);
    format_sqrt!(f64_sqrt, f64, u64, 52, 11, 500, hw_sqrt_f64);

    /// The host's IEEE square root instruction, where `core` exposes one.
    #[inline]
    #[allow(unreachable_code)]
    fn hw_sqrt_f64(x: f64) -> Option<f64> {
        #[cfg(target_arch = "x86_64")]
        {
            use core::arch::x86_64::{_mm_cvtsd_f64, _mm_set_sd, _mm_sqrt_pd};
            // SAFETY: these intrinsics need SSE2, which is part of the
            // x86-64 baseline, and only operate on values in registers.
            return Some(unsafe { _mm_cvtsd_f64(_mm_sqrt_pd(_mm_set_sd(x))) });
        }
        #[cfg(target_arch = "aarch64")]
        {
            use core::arch::aarch64::{vdup_n_f64, vget_lane_f64, vsqrt_f64};
            // SAFETY: these intrinsics need NEON, which is part of the
            // AArch64 baseline, and only operate on values in registers.
            return Some(unsafe { vget_lane_f64::<0>(vsqrt_f64(vdup_n_f64(x))) });
        }
        let _ = x;
        None
    }

    #[inline]
    #[allow(unreachable_code)]
    fn hw_sqrt_f32(x: f32) -> Option<f32> {
        #[cfg(target_arch = "x86_64")]
        {
            use core::arch::x86_64::{_mm_cvtss_f32, _mm_set_ss, _mm_sqrt_ss};
            // SAFETY: as in `hw_sqrt_f64`.
            return Some(unsafe { _mm_cvtss_f32(_mm_sqrt_ss(_mm_set_ss(x))) });
        }
        #[cfg(target_arch = "aarch64")]
        {
            use core::arch::aarch64::{vdup_n_f32, vget_lane_f32, vsqrt_f32};
            // SAFETY: as in `hw_sqrt_f64`.
            return Some(unsafe { vget_lane_f32::<0>(vsqrt_f32(vdup_n_f32(x))) });
        }
        let _ = x;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RNE: Round = Round::NearestTiesToEven;
    const RTZ: Round = Round::TowardZero;
    const RDN: Round = Round::TowardNegative;
    const RUP: Round = Round::TowardPositive;
    const RMM: Round = Round::NearestTiesToAway;

    /// Iterations for the randomized tests; Miri runs far fewer.
    const ITERS: usize = if cfg!(miri) { 100 } else { 20_000 };

    /// 2^e exactly, for normal results (`powi` is not exact under Miri).
    fn p2(e: i32) -> f64 { f64::from_bits(((1023 + e) as u64) << 52) }

    fn s(x: f32) -> u128 { u128::from(x.to_bits()) }
    fn d(x: f64) -> u128 { u128::from(x.to_bits()) }

    #[test]
    fn canonical_nans() {
        assert_eq!(arith::<F32>(Op::Sub, s(f32::INFINITY), s(f32::INFINITY), 0, RNE), (u128::from(CANONICAL_NAN_F32), NV));
        assert_eq!(arith::<F64>(Op::Div, d(0.0), d(0.0), 0, RNE), (u128::from(CANONICAL_NAN_F64), NV));
        // A quiet NaN operand propagates as the canonical NaN without NV.
        assert_eq!(arith::<F32>(Op::Add, 0x7fc1_2345, s(1.0), 0, RNE), (u128::from(CANONICAL_NAN_F32), 0));
        // A signaling NaN operand raises NV.
        assert_eq!(arith::<F32>(Op::Add, 0x7f80_0001, s(1.0), 0, RNE), (u128::from(CANONICAL_NAN_F32), NV));
    }

    #[test]
    fn rounding_modes_on_one_third() {
        let third = |r| arith::<F32>(Op::Div, s(1.0), s(3.0), 0, r);
        // 1/3 = 0x3eaaaaaa.aaa... (in units of the last place), so round to
        // nearest rounds up.
        assert_eq!(third(RNE), (0x3eaa_aaab, NX));
        assert_eq!(third(RMM), (0x3eaa_aaab, NX));
        assert_eq!(third(RUP), (0x3eaa_aaab, NX));
        assert_eq!(third(RTZ), (0x3eaa_aaaa, NX));
        assert_eq!(third(RDN), (0x3eaa_aaaa, NX));
        let neg = |r| arith::<F32>(Op::Div, s(-1.0), s(3.0), 0, r).0;
        assert_eq!(neg(RDN), 0xbeaa_aaab);
        assert_eq!(neg(RUP), 0xbeaa_aaaa);
        assert_eq!(neg(RTZ), 0xbeaa_aaaa);
    }

    #[test]
    fn ties_away_from_zero() {
        // 1 + 2^-24 is a tie between 1 and 1 + 2^-23 in single precision.
        let a = s(1.0);
        let b = s(f32::from_bits(0x3380_0000)); // 2^-24
        assert_eq!(arith::<F32>(Op::Add, a, b, 0, RNE), (s(1.0), NX));
        assert_eq!(arith::<F32>(Op::Add, a, b, 0, RMM), (s(f32::from_bits(0x3f80_0001)), NX));
    }

    #[test]
    fn overflow_respects_direction() {
        let big = s(f32::MAX);
        assert_eq!(arith::<F32>(Op::Mul, big, s(2.0), 0, RNE), (s(f32::INFINITY), OF | NX));
        assert_eq!(arith::<F32>(Op::Mul, big, s(2.0), 0, RTZ), (big, OF | NX));
        assert_eq!(arith::<F32>(Op::Mul, big, s(2.0), 0, RDN), (big, OF | NX));
        assert_eq!(arith::<F32>(Op::Mul, s(-f32::MAX), s(2.0), 0, RUP), (s(-f32::MAX), OF | NX));
        // Just above the largest finite value, but rounding to it with an
        // unbounded exponent: not an overflow.
        // f32::MAX has an ulp of 2^104, so adding 2^102 stays below the
        // midpoint to the next (unrepresentable) value.
        let quarter_ulp = s(p2(102) as f32);
        assert_eq!(arith::<F32>(Op::Add, big, quarter_ulp, 0, RTZ), (big, NX));
        assert_eq!(arith::<F32>(Op::Add, big, quarter_ulp, 0, RNE), (big, NX));
        assert_eq!(arith::<F32>(Op::Add, big, quarter_ulp, 0, RUP), (s(f32::INFINITY), OF | NX));
    }

    #[test]
    fn divide_by_zero() {
        assert_eq!(arith::<F64>(Op::Div, d(1.0), d(-0.0), 0, RNE), (d(f64::NEG_INFINITY), DZ));
        assert_eq!(arith::<F64>(Op::Div, d(f64::INFINITY), d(0.0), 0, RNE), (d(f64::INFINITY), 0));
    }

    #[test]
    fn exact_zero_sign_depends_on_rounding() {
        assert_eq!(arith::<F64>(Op::Sub, d(1.0), d(1.0), 0, RNE).0, d(0.0));
        assert_eq!(arith::<F64>(Op::Sub, d(1.0), d(1.0), 0, RDN).0, d(-0.0));
        assert_eq!(arith::<F64>(Op::MulAdd, d(1.0), d(1.0), d(-1.0), RDN).0, d(-0.0));
    }

    #[test]
    fn underflow_detected_after_rounding() {
        let min = f32::MIN_POSITIVE; // 2^-126
        // min × (1 - 2^-24) = 2^-126 - 2^-150. Rounded to 24 bits with an
        // unbounded exponent it is exactly representable below 2^-126, so it
        // is tiny; rounding up gives 2^-126. APFloat alone misses UF here.
        let below = f32::from_bits(0x3f7f_ffff); // 1 - 2^-24
        let (r, f) = arith::<F32>(Op::Mul, s(min), s(below), 0, RUP);
        assert_eq!((r, f), (s(min), UF | NX));
        // Round to nearest: 2^-126 - 2^-150 is a tie between the two nearest
        // subnormals 2^-126 - 2^-149 and 2^-126, and goes to even (2^-126).
        // With an unbounded exponent it is exact at 24 bits, so it is tiny.
        assert_eq!(arith::<F32>(Op::Mul, s(min), s(below), 0, RNE), (s(min), UF | NX));
        // The same in double precision: 2^-1022 × (1 - 2^-53).
        let below = 1.0 - p2(-53);
        let (r, f) = arith::<F64>(Op::Mul, d(f64::MIN_POSITIVE), d(below), 0, RUP);
        assert_eq!((r, f), (d(f64::MIN_POSITIVE), UF | NX));
        // An exact subnormal result is not an underflow.
        assert_eq!(arith::<F32>(Op::Mul, s(min), s(0.5), 0, RNE), (s(min / 2.0), 0));
        assert_eq!(arith::<F32>(Op::Mul, s(min), s(0.75), 0, RNE), (s(min * 0.75), 0));
    }

    #[test]
    fn fma_invalid_with_quiet_nan_addend() {
        let (r, f) = arith::<F64>(Op::MulAdd, d(0.0), d(f64::INFINITY), 0x7ff8_0000_0000_0001, RNE);
        assert_eq!((r, f), (u128::from(CANONICAL_NAN_F64), NV));
    }

    #[test]
    fn sqrt_rounds_correctly() {
        assert_eq!(sqrt::<F64>(d(4.0), RNE), (d(2.0), 0));
        assert_eq!(sqrt::<F64>(d(2.0), RNE), (d(2f64.sqrt()), NX));
        // sqrt(2) rounds up to nearest (0x3ff6a09e667f3bcd).
        assert_eq!(sqrt::<F64>(d(2.0), RUP), (0x3ff6_a09e_667f_3bcd, NX));
        assert_eq!(sqrt::<F64>(d(2.0), RTZ), (0x3ff6_a09e_667f_3bcc, NX));
        assert_eq!(sqrt::<F32>(s(-1.0), RNE), (u128::from(CANONICAL_NAN_F32), NV));
        assert_eq!(sqrt::<F32>(s(-0.0), RNE), (s(-0.0), 0));
        assert_eq!(sqrt::<F32>(s(f32::INFINITY), RNE), (s(f32::INFINITY), 0));
        assert_eq!(sqrt::<F64>(d(f64::from_bits(1)), RNE), (d(p2(-537)), 0)); // 2^-1074
        assert_eq!(sqrt::<F64>(d(f64::from_bits(2)), RNE), (d(f64::from_bits(2).sqrt()), NX));
        assert_eq!(sqrt::<F32>(s(f32::from_bits(1)), RNE), (s(f32::from_bits(1).sqrt()), NX));
        assert_eq!(sqrt::<F32>(s(f32::MAX), RNE), (s(f32::MAX.sqrt()), NX));
        assert_eq!(sqrt::<F32>(0x7f80_0001, RNE), (u128::from(CANONICAL_NAN_F32), NV));
    }

    /// Host `sqrt` rounds to nearest, ties to even, correctly.
    #[test]
    fn sqrt_matches_host_round_to_nearest() {
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        for _ in 0..ITERS {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let v = f64::from_bits(x & 0x7fff_ffff_ffff_ffff);
            if !v.is_finite() {
                continue;
            }
            let (r, _) = sqrt::<F64>(d(v), RNE);
            assert_eq!(r, d(v.sqrt()), "sqrt({v:e})");
            let w = f32::from_bits(x as u32 & 0x7fff_ffff);
            if w.is_finite() {
                assert_eq!(sqrt::<F32>(s(w), RNE).0, s(w.sqrt()), "sqrt({w:e})");
            }
        }
    }

    /// Directed modes bracket the round-to-nearest square root, and NX is set
    /// exactly when the result squared is not the input.
    #[test]
    fn sqrt_directed_modes_bracket() {
        let mut x: u32 = 0x1234_5678;
        for _ in 0..ITERS {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            let v = f32::from_bits(x & 0x7fff_ffff);
            if !v.is_finite() || v == 0.0 {
                continue;
            }
            let down = f32::from_bits(sqrt::<F32>(s(v), RDN).0 as u32);
            let up = f32::from_bits(sqrt::<F32>(s(v), RUP).0 as u32);
            let (_, nx) = sqrt::<F32>(s(v), RNE);
            let exact = f64::from(v).sqrt();
            assert!(f64::from(down) <= exact && exact <= f64::from(up), "{v:e}");
            if nx == 0 {
                assert_eq!(down, up);
                assert_eq!(f64::from(down) * f64::from(down), f64::from(v));
            } else {
                assert_eq!(up.to_bits(), down.to_bits() + 1, "{v:e}");
            }
        }
    }

    #[test]
    fn float_to_int() {
        assert_eq!(to_int::<F32>(s(2.5), true, 32, RNE), (2, NX));
        assert_eq!(to_int::<F32>(s(2.5), true, 32, RMM), (3, NX));
        assert_eq!(to_int::<F32>(s(-2.5), true, 32, RDN), ((-3i64) as u64, NX));
        assert_eq!(to_int::<F32>(s(-2.5), true, 32, RTZ), ((-2i64) as u64, NX));
        assert_eq!(to_int::<F32>(s(2.0), true, 32, RUP), (2, 0));
        assert_eq!(to_int::<F32>(s(f32::NAN), true, 32, RNE), (i32::MAX as u64, NV));
        assert_eq!(to_int::<F32>(s(f32::NAN), false, 32, RNE), (u64::MAX, NV));
        assert_eq!(to_int::<F64>(d(-1.0), false, 64, RNE), (0, NV));
        assert_eq!(to_int::<F64>(d(-0.25), false, 64, RTZ), (0, NX));
        assert_eq!(to_int::<F64>(d(-0.75), false, 64, RNE), (0, NV));
        assert_eq!(to_int::<F64>(d(-0.0), false, 64, RNE), (0, 0));
        assert_eq!(to_int::<F64>(d(1e300), true, 64, RNE), (i64::MAX as u64, NV));
        assert_eq!(to_int::<F64>(d(-1e300), true, 64, RNE), (i64::MIN as u64, NV));
        assert_eq!(to_int::<F64>(d(f64::NEG_INFINITY), true, 32, RNE), (i32::MIN as i64 as u64, NV));
        assert_eq!(to_int::<F64>(d(4294967295.0), false, 32, RNE), (u64::MAX, 0));
        assert_eq!(to_int::<F64>(d(4294967295.5), false, 32, RUP), (u64::MAX, NV));
        assert_eq!(to_int::<F64>(d(2147483647.5), true, 32, RTZ), (i32::MAX as u64, NX));
        assert_eq!(to_int::<F64>(d(2147483647.5), true, 32, RNE), (i32::MAX as u64, NV));
        assert_eq!(to_int::<F64>(d(-2147483648.5), true, 32, RTZ), (i32::MIN as i64 as u64, NX));
    }

    #[test]
    fn int_to_float() {
        let big = (1i128 << 24) + 1;
        assert_eq!(from_int::<F32>(big, RNE), (s(16777216.0), NX));
        assert_eq!(from_int::<F32>(big, RUP), (s(16777218.0), NX));
        assert_eq!(from_int::<F32>(-big, RDN), (s(-16777218.0), NX));
        assert_eq!(from_int::<F64>(i128::from(u64::MAX), RTZ), (d(18446744073709549568.0), NX));
        assert_eq!(from_int::<F64>(-7, RNE), (d(-7.0), 0));
    }

    #[test]
    fn narrowing() {
        assert_eq!(f64_to_f32(1e40f64.to_bits(), RNE), (f32::INFINITY.to_bits(), OF | NX));
        assert_eq!(f64_to_f32(1e40f64.to_bits(), RTZ), (f32::MAX.to_bits(), OF | NX));
        assert_eq!(f64_to_f32((1.0f64 / 3.0).to_bits(), RNE), ((1.0f32 / 3.0).to_bits(), NX));
        assert_eq!(f64_to_f32(0x7ff0_0000_0000_0001, RNE), (CANONICAL_NAN_F32, NV));
        assert_eq!(f64_to_f32(f64::from(f32::MIN_POSITIVE / 4.0).to_bits(), RNE), ((f32::MIN_POSITIVE / 4.0).to_bits(), 0));
        // 2^-126 - 2^-150 is exact at 24 bits with an unbounded exponent,
        // so it is tiny, though RUP rounds it up to 2^-126.
        let x = f64::from(f32::MIN_POSITIVE) * (1.0 - p2(-24));
        assert_eq!(f64_to_f32(x.to_bits(), RUP), (f32::MIN_POSITIVE.to_bits(), UF | NX));
        // 2^-126 - 2^-152 rounds up to 2^-126 even with an unbounded
        // exponent: not tiny.
        let x = f64::from(f32::MIN_POSITIVE) * (1.0 - p2(-26));
        assert_eq!(f64_to_f32(x.to_bits(), RUP), (f32::MIN_POSITIVE.to_bits(), NX));
        assert_eq!(f32_to_f64(0x7f80_0001), (CANONICAL_NAN_F64, NV));
        assert_eq!(f32_to_f64(1.5f32.to_bits()), (1.5f64.to_bits(), 0));
    }

    /// The fast path agrees with `APFloat` wherever it applies, and applies
    /// to most ordinary operands.
    #[test]
    fn fast_path_matches_soft() {
        let mut x: u64 = 0x2545_f491_4f6c_dd1d;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        // Operands near 1 with random or short significands, so sums,
        // products, and quotients are often exact, plus exponents across
        // and beyond the band.
        let f64v = |r: u64| -> u64 {
            let exp = match r & 3 {
                0 => 1023 + (r >> 2) % 8,
                1 => 1023 - 520 + (r >> 2) % 1040,
                2 => (r >> 2) % 2047,
                _ => 1023 + (r >> 2) % 64 - 32,
            };
            let mant = match (r >> 20) & 3 {
                0 => r >> 12,
                1 => (r >> 40) << 40,
                2 => ((r >> 58) << 48) | 1,
                _ => 0,
            } & ((1 << 52) - 1);
            ((r >> 63) << 63) | (exp << 52) | mant
        };
        let mut hits = [0usize; 5];
        let ops = [Op::Add, Op::Sub, Op::Mul, Op::Div, Op::MulAdd];
        for _ in 0..ITERS * 5 {
            let (a, b, c) = (f64v(next()), f64v(next()), f64v(next()));
            for (i, op) in ops.into_iter().enumerate() {
                if let Some(fast) = F64::fast(op, a.into(), b.into(), c.into()) {
                    hits[i] += 1;
                    assert_eq!(fast, soft::<F64>(op, a.into(), b.into(), c.into(), RNE), "{op:?} {a:#x} {b:#x} {c:#x}");
                }
                // The same operands narrowed to single precision.
                let n = |v: u64| f64_to_f32(v, RTZ).0;
                let (sa, sb, sc) = (n(a), n(b), n(c));
                if let Some(fast) = F32::fast(op, sa.into(), sb.into(), sc.into()) {
                    assert_eq!(fast, soft::<F32>(op, sa.into(), sb.into(), sc.into(), RNE), "{op:?} {sa:#x} {sb:#x} {sc:#x}");
                }
            }
        }
        for (i, op) in ops.into_iter().enumerate() {
            assert!(hits[i] > ITERS / 2, "{op:?}: fast path taken only {} times", hits[i]);
        }
    }

    /// The square root, conversion, and narrowing fast paths agree with
    /// `APFloat`.
    #[test]
    fn other_fast_paths_match_soft() {
        extern crate std;
        let mut x: u64 = 0x0bad_5eed_dead_beef;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let mut sqrt_hits = 0;
        for i in 0..ITERS * 5 {
            let r = next();
            // Doubles and singles, including perfect squares and values
            // around every boundary the fast paths check.
            let v = match i % 4 {
                0 => r,
                1 => {
                    let k = (r >> 40) as f64;
                    (k * k).to_bits()
                }
                2 => ((r >> 12) as i64 as f64).to_bits() ^ (r & 0xf),
                _ => f64::from_bits(r).to_bits() & !(0x7ff << 52) | ((1023 + (r >> 55) % 80 - 40) << 52),
            };
            let w = f64_to_f32(v, RTZ).0 ^ ((r >> 60) as u32 & 1);
            if F64::fast_sqrt(v.into()).is_some() {
                sqrt_hits += 1;
            }
            assert_eq!(sqrt::<F64>(v.into(), RNE), soft_sqrt::<F64>(v.into(), RNE), "sqrt {v:#x}");
            assert_eq!(sqrt::<F32>(w.into(), RNE), soft_sqrt::<F32>(w.into(), RNE), "sqrt {w:#x}");
            for (signed, width) in [(true, 32), (false, 32), (true, 64), (false, 64)] {
                assert_eq!(to_int::<F64>(v.into(), signed, width, RTZ), soft_to_int::<F64>(v.into(), signed, width, RTZ), "to_int {v:#x} {signed} {width}");
                assert_eq!(to_int::<F32>(w.into(), signed, width, RTZ), soft_to_int::<F32>(w.into(), signed, width, RTZ), "to_int {w:#x} {signed} {width}");
            }
            let n = (r as i64 >> (i % 64)) as i128;
            let u = i128::from(r >> (i % 64));
            for v in [n, u] {
                assert_eq!(from_int::<F64>(v, RNE), finish::<F64>(Double::from_i128_r(v, RNE)), "from_int {v}");
                assert_eq!(from_int::<F32>(v, RNE), finish::<F32>(Single::from_i128_r(v, RNE)), "from_int {v}");
            }
            let soft_narrow = {
                let x = Double::from_bits(v.into());
                let mut r: StatusAnd<Single> = x.convert_r(RNE, &mut false);
                if range_unsettled(&r) {
                    let w: StatusAnd<IeeeFloat<SingleWideS>> = x.convert_r(RNE, &mut false);
                    settle_range(&mut r, w.value);
                }
                let (b, f) = finish::<F32>(r);
                (b as u32, f)
            };
            assert_eq!(f64_to_f32(v, RNE), soft_narrow, "narrow {v:#x}");
            let soft_widen = {
                let r: StatusAnd<Double> = Single::from_bits(w.into()).convert(&mut false);
                let (b, f) = finish::<F64>(r);
                (b as u64, f)
            };
            assert_eq!(f32_to_f64(w), soft_widen, "widen {w:#x}");
        }
        assert!(sqrt_hits > ITERS, "sqrt fast path taken only {sqrt_hits} times");

        // Every integer-range boundary, nudged by an ulp and by a half.
        let mut edges = std::vec::Vec::new();
        for e in [0, 31, 32, 63, 64] {
            let p = if e == 0 { 1.0 } else { p2(e) };
            for v in [p, p - 0.5, p + 0.5, p - 1.0, p + 1.0, 0.5, 0.0] {
                for v in [v, -v] {
                    edges.push(v.to_bits());
                    edges.push(v.to_bits() + 1);
                    edges.push(v.to_bits().wrapping_sub(1));
                }
            }
        }
        for v in edges {
            let w = f64_to_f32(v, RTZ).0;
            for w in [w, w + 1, w.wrapping_sub(1)] {
                for (signed, width) in [(true, 32), (false, 32), (true, 64), (false, 64)] {
                    assert_eq!(to_int::<F64>(v.into(), signed, width, RTZ), soft_to_int::<F64>(v.into(), signed, width, RTZ), "to_int {v:#x} {signed} {width}");
                    assert_eq!(to_int::<F32>(w.into(), signed, width, RTZ), soft_to_int::<F32>(w.into(), signed, width, RTZ), "to_int {w:#x} {signed} {width}");
                }
            }
        }
    }

    #[test]
    fn fast_path_exactness_cases() {
        let f = |op, a: f64, b: f64, c: f64| F64::fast(op, d(a), d(b), d(c));
        assert_eq!(f(Op::Add, 1.0, 2.0, 0.0), Some((d(3.0), 0)));
        assert_eq!(f(Op::Add, 1.0, 1e-20, 0.0), Some((d(1.0), NX)));
        assert_eq!(f(Op::Mul, 1.5, 1.5, 0.0), Some((d(2.25), 0)));
        assert_eq!(f(Op::Mul, 0.1, 0.1, 0.0), Some((d(0.1 * 0.1), NX)));
        assert_eq!(f(Op::Div, 3.0, 4.0, 0.0), Some((d(0.75), 0)));
        assert_eq!(f(Op::Div, 1.0, 3.0, 0.0), Some((d(1.0 / 3.0), NX)));
        assert_eq!(f(Op::MulAdd, 1.5, 2.0, 0.25), Some((d(3.25), 0)));
        // Exact cancellation to zero falls back (the sign of zero is the
        // slow path's business).
        assert_eq!(f(Op::Sub, 1.0, 1.0, 0.0), None);
        assert_eq!(f(Op::MulAdd, 2.0, 3.0, -6.0), None);
        // Out of band: zeros, huge and tiny values.
        assert_eq!(f(Op::Mul, 0.0, 1.0, 0.0), None);
        assert_eq!(f(Op::Mul, 1e300, 1e300, 0.0), None);
        assert_eq!(F32::fast(Op::Add, s(1e30), s(1.0), 0), None);
    }

    /// Differential test against the host's SSE and FMA units, which follow
    /// IEEE 754 with tininess detected after rounding, as RISC-V does. MXCSR
    /// has no ties-to-away mode, so RMM is not covered here; NaN results are
    /// compared after canonicalization because x86 returns other NaNs.
    #[cfg(all(target_arch = "x86_64", not(miri)))]
    mod x86_oracle {
        use super::*;
        use core::arch::asm;
        extern crate std;
        use std::eprintln;

        /// MXCSR rounding-control field for each mode x86 supports.
        const MODES: [(Round, u32); 4] = [(RNE, 0), (RDN, 1), (RUP, 2), (RTZ, 3)];

        /// x86 exception flags (IE, ZE, OE, UE, PE) as `fflags`; DE ignored.
        fn x86_flags(mxcsr: u32) -> u32 {
            let mut f = 0;
            if mxcsr & 0x01 != 0 { f |= NV; }
            if mxcsr & 0x04 != 0 { f |= DZ; }
            if mxcsr & 0x08 != 0 { f |= OF; }
            if mxcsr & 0x10 != 0 { f |= UF; }
            if mxcsr & 0x20 != 0 { f |= NX; }
            f
        }

        /// Run `$insn` with all exceptions masked, the given rounding field,
        /// and cleared flags; return the destination and the new flags.
        macro_rules! sse {
            ($rc:expr, $insn:literal, $ty:ty, $out:ident = $init:expr $(, $name:ident = in($cls:ident) $v:expr)*) => {{
                let csr: u32 = 0x1f80 | ($rc << 13);
                let mut after: u32 = 0;
                let mut $out: $ty = $init;
                unsafe {
                    asm!(
                        "ldmxcsr [{csr}]",
                        $insn,
                        "stmxcsr [{after}]",
                        csr = in(reg) &raw const csr,
                        after = in(reg) &raw mut after,
                        $out = inout(xmm_reg) $out,
                        $($name = in($cls) $v,)*
                        options(nostack),
                    );
                }
                ($out, x86_flags(after))
            }};
        }

        /// Values biased toward the edges: zeros, subnormals, the smallest
        /// normals, the largest finite values, infinities, NaNs, and values
        /// with few significant bits.
        struct Gen(u64);
        impl Gen {
            fn next(&mut self) -> u64 {
                self.0 ^= self.0 << 13;
                self.0 ^= self.0 >> 7;
                self.0 ^= self.0 << 17;
                self.0
            }
            fn f64(&mut self) -> u64 {
                let r = self.next();
                let sign = r & (1 << 63);
                let mant = match (r >> 8) & 3 {
                    0 => r & 0xf_ffff_ffff_ffff,
                    1 => (r & 0xff) << 44, // few significant bits
                    2 => 0xf_ffff_ffff_ffff ^ (r & 0xff), // near all ones
                    _ => r & 0xff,
                };
                let exp = match (r >> 10) & 7 {
                    0 => 0,
                    1 => 1 + ((r >> 13) & 1),
                    2 => 0x7fe - ((r >> 13) & 1),
                    3 => 0x7ff,
                    4 => 0x3ff + ((r >> 13) & 0x1f) - 0x10,
                    5 => 0x3ff - 0x200 + ((r >> 13) & 0x3ff),
                    _ => (r >> 13) & 0x7ff,
                };
                sign | (exp << 52) | mant
            }
            fn f32(&mut self) -> u32 {
                let r = self.next();
                let sign = (r as u32) & (1 << 31);
                let mant = match (r >> 40) & 3 {
                    0 => (r as u32) & 0x7f_ffff,
                    1 => ((r as u32) & 0xff) << 15,
                    2 => 0x7f_ffff ^ ((r as u32) & 0xff),
                    _ => (r as u32) & 0xff,
                };
                let exp = match (r >> 42) & 7 {
                    0 => 0,
                    1 => 1 + ((r >> 45) & 1) as u32,
                    2 => 0xfe - ((r >> 45) & 1) as u32,
                    3 => 0xff,
                    4 => 0x7f + ((r >> 45) & 0x1f) as u32 - 0x10,
                    5 => 0x40 + ((r >> 45) & 0x7f) as u32,
                    _ => ((r >> 45) & 0xff) as u32,
                };
                sign | (exp << 23) | mant
            }
        }

        fn canon32(bits: u32) -> u32 {
            if f32::from_bits(bits).is_nan() { CANONICAL_NAN_F32 } else { bits }
        }
        fn canon64(bits: u64) -> u64 {
            if f64::from_bits(bits).is_nan() { CANONICAL_NAN_F64 } else { bits }
        }

        const N: usize = 20_000;

        #[test]
        fn binary_ops_match_sse() {
            let mut g = Gen(0x0123_4567_89ab_cdef);
            for _ in 0..N {
                let (a, b) = (g.f32(), g.f32());
                let (c, e) = (g.f64(), g.f64());
                for (round, rc) in MODES {
                    let (fa, fb) = (f32::from_bits(a), f32::from_bits(b));
                    let (dc, de) = (f64::from_bits(c), f64::from_bits(e));
                    let cases32 = [
                        (Op::Add, sse!(rc, "addss {x}, {y}", f32, x = fa, y = in(xmm_reg) fb)),
                        (Op::Sub, sse!(rc, "subss {x}, {y}", f32, x = fa, y = in(xmm_reg) fb)),
                        (Op::Mul, sse!(rc, "mulss {x}, {y}", f32, x = fa, y = in(xmm_reg) fb)),
                        (Op::Div, sse!(rc, "divss {x}, {y}", f32, x = fa, y = in(xmm_reg) fb)),
                    ];
                    for (op, (want, wf)) in cases32 {
                        let got = arith::<F32>(op, a.into(), b.into(), 0, round);
                        assert_eq!(got, (u128::from(canon32(want.to_bits())), wf), "{op:?} {a:#x} {b:#x} {round:?}");
                    }
                    let cases64 = [
                        (Op::Add, sse!(rc, "addsd {x}, {y}", f64, x = dc, y = in(xmm_reg) de)),
                        (Op::Sub, sse!(rc, "subsd {x}, {y}", f64, x = dc, y = in(xmm_reg) de)),
                        (Op::Mul, sse!(rc, "mulsd {x}, {y}", f64, x = dc, y = in(xmm_reg) de)),
                        (Op::Div, sse!(rc, "divsd {x}, {y}", f64, x = dc, y = in(xmm_reg) de)),
                    ];
                    for (op, (want, wf)) in cases64 {
                        let got = arith::<F64>(op, c.into(), e.into(), 0, round);
                        assert_eq!(got, (u128::from(canon64(want.to_bits())), wf), "{op:?} {c:#x} {e:#x} {round:?}");
                    }
                    let (want, wf) = sse!(rc, "sqrtss {x}, {x}", f32, x = fa);
                    assert_eq!(sqrt::<F32>(a.into(), round), (u128::from(canon32(want.to_bits())), wf), "sqrt {a:#x} {round:?}");
                    let (want, wf) = sse!(rc, "sqrtsd {x}, {x}", f64, x = dc);
                    assert_eq!(sqrt::<F64>(c.into(), round), (u128::from(canon64(want.to_bits())), wf), "sqrt {c:#x} {round:?}");
                    let (want, wf) = sse!(rc, "cvtsd2ss {x}, {y}", f32, x = 0.0f32, y = in(xmm_reg) dc);
                    assert_eq!(f64_to_f32(c, round), (canon32(want.to_bits()), wf), "cvtsd2ss {c:#x} {round:?}");
                }
            }
        }

        #[test]
        fn fma_matches_fma3() {
            if !std::arch::is_x86_feature_detected!("fma") {
                eprintln!("host has no FMA3; skipping");
                return;
            }
            let mut g = Gen(0xfeed_face_cafe_beef);
            for _ in 0..N {
                let (a, b, c) = (g.f32(), g.f32(), g.f32());
                let (x, y, z) = (g.f64(), g.f64(), g.f64());
                for (round, rc) in MODES {
                    // x86 is silent for 0 × ∞ + qNaN, where RISC-V raises NV.
                    let (fa, fb, fc) = (f32::from_bits(a), f32::from_bits(b), f32::from_bits(c));
                    if !(fc.is_nan() && ((fa == 0.0 && fb.is_infinite()) || (fa.is_infinite() && fb == 0.0))) {
                        let (want, wf) = sse!(rc, "vfmadd231ss {acc}, {p}, {q}", f32, acc = fc, p = in(xmm_reg) fa, q = in(xmm_reg) fb);
                        let got = arith::<F32>(Op::MulAdd, a.into(), b.into(), c.into(), round);
                        assert_eq!(got, (u128::from(canon32(want.to_bits())), wf), "fma {a:#x} {b:#x} {c:#x} {round:?}");
                    }
                    let (dx, dy, dz) = (f64::from_bits(x), f64::from_bits(y), f64::from_bits(z));
                    if !(dz.is_nan() && ((dx == 0.0 && dy.is_infinite()) || (dx.is_infinite() && dy == 0.0))) {
                        let (want, wf) = sse!(rc, "vfmadd231sd {acc}, {p}, {q}", f64, acc = dz, p = in(xmm_reg) dx, q = in(xmm_reg) dy);
                        let got = arith::<F64>(Op::MulAdd, x.into(), y.into(), z.into(), round);
                        assert_eq!(got, (u128::from(canon64(want.to_bits())), wf), "fma {x:#x} {y:#x} {z:#x} {round:?}");
                    }
                }
            }
        }

        #[test]
        fn integer_conversions_match_sse() {
            let mut g = Gen(0x5555_aaaa_3333_cccc);
            for i in 0..N {
                let c = g.f64();
                let a = g.f32();
                // Integers of every magnitude, so int -> float rounds.
                let n = (g.next() as i64) >> (i % 64);
                for (round, rc) in MODES {
                    let mut after: u32 = 0;
                    let csr: u32 = 0x1f80 | (rc << 13);
                    let (mut out64, mut out32): (i64, i64);
                    unsafe {
                        asm!("ldmxcsr [{csr}]", "cvtsd2si {o}, {x}", "stmxcsr [{after}]",
                            csr = in(reg) &raw const csr, after = in(reg) &raw mut after, o = out(reg) out64,
                            x = in(xmm_reg) f64::from_bits(c), options(nostack));
                    }
                    let f = x86_flags(after);
                    let got = to_int::<F64>(c.into(), true, 64, round);
                    if f & NV == 0 {
                        assert_eq!(got, (out64 as u64, f), "cvt.l.d {c:#x} {round:?}");
                    } else {
                        assert_eq!(got.1, NV, "cvt.l.d {c:#x} {round:?}");
                    }
                    unsafe {
                        asm!("ldmxcsr [{csr}]", "cvtss2si {o:e}, {x}", "stmxcsr [{after}]",
                            csr = in(reg) &raw const csr, after = in(reg) &raw mut after, o = out(reg) out32,
                            x = in(xmm_reg) f32::from_bits(a), options(nostack));
                    }
                    let f = x86_flags(after);
                    let got = to_int::<F32>(a.into(), true, 32, round);
                    if f & NV == 0 {
                        assert_eq!(got, (out32 as i32 as i64 as u64, f), "cvt.w.s {a:#x} {round:?}");
                    } else {
                        assert_eq!(got.1, NV, "cvt.w.s {a:#x} {round:?}");
                    }
                    let (want, wf) = sse!(rc, "cvtsi2ss {x}, {n}", f32, x = 0.0f32, n = in(reg) n);
                    assert_eq!(from_int::<F32>(n.into(), round), (u128::from(want.to_bits()), wf), "cvt.s.l {n} {round:?}");
                    let (want, wf) = sse!(rc, "cvtsi2sd {x}, {n}", f64, x = 0.0f64, n = in(reg) n);
                    assert_eq!(from_int::<F64>(n.into(), round), (u128::from(want.to_bits()), wf), "cvt.d.l {n} {round:?}");
                }
            }
        }
    }
}

