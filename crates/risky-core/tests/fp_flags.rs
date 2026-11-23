//! Floating-point results and accrued exception flags.
//!
//! Every expected `expect` and `fflags` value below was produced by running the
//! same instruction word on the Sail RISC-V 0.16 reference model
//! (`sail_riscv_sim`, M-mode, `mstatus.FS` enabled, `fflags` cleared before
//! each instruction). Arithmetic and float-to-float conversions are encoded
//! with `rm = rne` and float-to-integer conversions with `rm = rtz`, which are
//! the rounding modes the interpreter implements. `expect` is the full 64-bit
//! destination: `x10` for integer results, `f3` (NaN-boxed for single
//! precision) for floating-point results.

use risky_core::{Cpu64, StepOutcome, decode, step_with_instr};
use risky_memory::ContigArena;

/// A source operand: a double in `f[reg]`, a single (NaN-boxed) in `f[reg]`,
/// or an integer in `x[reg]`.
enum In {
    D(u8, u64),
    S(u8, u32),
    X(u8, u64),
}
use In::{D, S, X};

/// Where the instruction writes its result.
#[derive(Clone, Copy)]
enum Out {
    X10,
    F3,
}
use Out::{F3, X10};

struct Case {
    name: &'static str,
    word: u32,
    inputs: &'static [In],
    out: Out,
    expect: u64,
    fflags: u32,
}

/// Execute each case on a fresh hart and collect every mismatch, so a failure
/// lists all affected vectors instead of only the first.
fn check(cases: &[Case]) {
    let mut mem = ContigArena::new(0, 0x1000);
    let mut failures = Vec::new();
    for case in cases {
        let mut cpu = Cpu64::new();
        for input in case.inputs {
            match *input {
                D(reg, bits) => cpu.write_f64_bits(reg, bits),
                S(reg, bits) => cpu.write_f32_bits(reg, bits),
                X(reg, val) => cpu.set_x(reg, val),
            }
        }
        let outcome = step_with_instr(&mut cpu, &mut mem, 0, decode(case.word), 4);
        assert!(matches!(outcome, StepOutcome::Ok), "{}: {outcome:?}", case.name);
        let got = match case.out {
            X10 => cpu.x(10),
            F3 => cpu.read_f64_bits(3),
        };
        let flags = cpu.fcsr & 0x1f;
        if got != case.expect || flags != case.fflags {
            failures.push(format!(
                "{}: result {got:#018x} (want {:#018x}), fflags {flags:#07b} (want {:#07b})",
                case.name, case.expect, case.fflags
            ));
        }
    }
    assert!(failures.is_empty(), "{} mismatches:\n{}", failures.len(), failures.join("\n"));
}

/// FDIV by zero raises only DZ, and only for a finite non-zero dividend;
/// overflow in FMUL/FADD raises OF and NX.
#[test]
fn divide_by_zero_and_overflow_flags() {
    check(ARITH);
}

/// FCVT.W.D / FCVT.WU.D compute NV and NX from the exact double value, not
/// from the value rounded to single precision.
#[test]
fn double_to_word_conversion_flags_use_exact_value() {
    check(CVT_D_TO_W);
}

/// Inputs exactly at 2^31, 2^32, 2^63, or 2^64 are out of range for the
/// corresponding conversion and raise NV.
#[test]
fn float_to_integer_range_bounds_raise_nv() {
    check(CVT_TO_INT_BOUNDS);
}

/// ∞ − ∞ in the addition step of an FMA raises NV, as does 0 × ∞ even with a
/// quiet-NaN addend.
#[test]
fn fused_multiply_add_invalid_operations_raise_nv() {
    check(FMA);
}

/// Integer-to-float conversions raise NX when the integer is not exactly
/// representable.
#[test]
fn integer_to_float_inexact_raises_nx() {
    check(INT_TO_FLOAT);
}

/// FCVT.S.D raises NX, OF, and UF (tininess detected after rounding);
/// FCVT.D.S raises only NV for a signaling NaN.
#[test]
fn double_to_single_conversion_flags() {
    check(CVT_S_D);
}

const ARITH: &[Case] = &[
    Case { name: "fdiv.d 1/0", word: 0x1a2081d3, inputs: &[D(1, 0x3ff0000000000000), D(2, 0x0)], out: F3, expect: 0x7ff0000000000000, fflags: 0b01000 },
    Case { name: "fdiv.d -1/0", word: 0x1a2081d3, inputs: &[D(1, 0xbff0000000000000), D(2, 0x0)], out: F3, expect: 0xfff0000000000000, fflags: 0b01000 },
    Case { name: "fdiv.d 0/0", word: 0x1a2081d3, inputs: &[D(1, 0x0), D(2, 0x0)], out: F3, expect: 0x7ff8000000000000, fflags: 0b10000 },
    Case { name: "fdiv.d inf/0", word: 0x1a2081d3, inputs: &[D(1, 0x7ff0000000000000), D(2, 0x0)], out: F3, expect: 0x7ff0000000000000, fflags: 0b00000 },
    Case { name: "fdiv.d 1/3", word: 0x1a2081d3, inputs: &[D(1, 0x3ff0000000000000), D(2, 0x4008000000000000)], out: F3, expect: 0x3fd5555555555555, fflags: 0b00001 },
    Case { name: "fmul.d max*2", word: 0x122081d3, inputs: &[D(1, 0x7fefffffffffffff), D(2, 0x4000000000000000)], out: F3, expect: 0x7ff0000000000000, fflags: 0b00101 },
    Case { name: "fadd.d max+max", word: 0x022081d3, inputs: &[D(1, 0x7fefffffffffffff), D(2, 0x7fefffffffffffff)], out: F3, expect: 0x7ff0000000000000, fflags: 0b00101 },
    Case { name: "fdiv.s 1/0", word: 0x182081d3, inputs: &[S(1, 0x3f800000), S(2, 0x0)], out: F3, expect: 0xffffffff7f800000, fflags: 0b01000 },
    Case { name: "fdiv.s 0/0", word: 0x182081d3, inputs: &[S(1, 0x0), S(2, 0x0)], out: F3, expect: 0xffffffff7fc00000, fflags: 0b10000 },
];

const FMA: &[Case] = &[
    Case { name: "fmadd.d inf*1 + -inf", word: 0x222081c3, inputs: &[D(1, 0x7ff0000000000000), D(2, 0x3ff0000000000000), D(4, 0xfff0000000000000)], out: F3, expect: 0x7ff8000000000000, fflags: 0b10000 },
    Case { name: "fmadd.s inf*1 vs -inf", word: 0x202081c3, inputs: &[S(1, 0x7f800000), S(2, 0x3f800000), S(4, 0xff800000)], out: F3, expect: 0xffffffff7fc00000, fflags: 0b10000 },
    Case { name: "fmsub.d inf*1 - inf", word: 0x222081c7, inputs: &[D(1, 0x7ff0000000000000), D(2, 0x3ff0000000000000), D(4, 0x7ff0000000000000)], out: F3, expect: 0x7ff8000000000000, fflags: 0b10000 },
    Case { name: "fmsub.s inf*1 vs inf", word: 0x202081c7, inputs: &[S(1, 0x7f800000), S(2, 0x3f800000), S(4, 0x7f800000)], out: F3, expect: 0xffffffff7fc00000, fflags: 0b10000 },
    Case { name: "fnmadd.d inf*1 + -inf", word: 0x222081cf, inputs: &[D(1, 0x7ff0000000000000), D(2, 0x3ff0000000000000), D(4, 0xfff0000000000000)], out: F3, expect: 0x7ff8000000000000, fflags: 0b10000 },
    Case { name: "fnmadd.s inf*1 vs -inf", word: 0x202081cf, inputs: &[S(1, 0x7f800000), S(2, 0x3f800000), S(4, 0xff800000)], out: F3, expect: 0xffffffff7fc00000, fflags: 0b10000 },
    Case { name: "fnmsub.d inf*1 - inf", word: 0x222081cb, inputs: &[D(1, 0x7ff0000000000000), D(2, 0x3ff0000000000000), D(4, 0x7ff0000000000000)], out: F3, expect: 0x7ff8000000000000, fflags: 0b10000 },
    Case { name: "fnmsub.s inf*1 vs inf", word: 0x202081cb, inputs: &[S(1, 0x7f800000), S(2, 0x3f800000), S(4, 0x7f800000)], out: F3, expect: 0xffffffff7fc00000, fflags: 0b10000 },
    Case { name: "fmadd.d 0*inf+qnan", word: 0x222081c3, inputs: &[D(1, 0x0), D(2, 0x7ff0000000000000), D(4, 0x7ff8000000000000)], out: F3, expect: 0x7ff8000000000000, fflags: 0b10000 },
    Case { name: "fmadd.d inf*1+inf", word: 0x222081c3, inputs: &[D(1, 0x7ff0000000000000), D(2, 0x3ff0000000000000), D(4, 0x7ff0000000000000)], out: F3, expect: 0x7ff0000000000000, fflags: 0b00000 },
    Case { name: "fmadd.d 1*1+1", word: 0x222081c3, inputs: &[D(1, 0x3ff0000000000000), D(2, 0x3ff0000000000000), D(4, 0x3ff0000000000000)], out: F3, expect: 0x4000000000000000, fflags: 0b00000 },
    Case { name: "fmadd.d 1*1+1e-30", word: 0x222081c3, inputs: &[D(1, 0x3ff0000000000000), D(2, 0x3ff0000000000000), D(4, 0x39b4484bfeebc2a0)], out: F3, expect: 0x3ff0000000000000, fflags: 0b00001 },
    Case { name: "fmadd.d qnan*1+1", word: 0x222081c3, inputs: &[D(1, 0x7ff8000000000000), D(2, 0x3ff0000000000000), D(4, 0x3ff0000000000000)], out: F3, expect: 0x7ff8000000000000, fflags: 0b00000 },
];

const CVT_D_TO_W: &[Case] = &[
    Case { name: "fcvt.w.d 1.0000000001", word: 0xc2009553, inputs: &[D(1, 0x3ff000000006df38)], out: X10, expect: 0x0000000000000001, fflags: 0b00001 },
    Case { name: "fcvt.w.d 2147483647.4", word: 0xc2009553, inputs: &[D(1, 0x41dfffffffd9999a)], out: X10, expect: 0x000000007fffffff, fflags: 0b00001 },
    Case { name: "fcvt.w.d 2147483647.9", word: 0xc2009553, inputs: &[D(1, 0x41dffffffff9999a)], out: X10, expect: 0x000000007fffffff, fflags: 0b00001 },
    Case { name: "fcvt.w.d 2147483648.0", word: 0xc2009553, inputs: &[D(1, 0x41e0000000000000)], out: X10, expect: 0x000000007fffffff, fflags: 0b10000 },
    Case { name: "fcvt.w.d -2147483648.0", word: 0xc2009553, inputs: &[D(1, 0xc1e0000000000000)], out: X10, expect: 0xffffffff80000000, fflags: 0b00000 },
    Case { name: "fcvt.w.d -2147483648.5", word: 0xc2009553, inputs: &[D(1, 0xc1e0000000100000)], out: X10, expect: 0xffffffff80000000, fflags: 0b00001 },
    Case { name: "fcvt.w.d -2147483649.0", word: 0xc2009553, inputs: &[D(1, 0xc1e0000000200000)], out: X10, expect: 0xffffffff80000000, fflags: 0b10000 },
    Case { name: "fcvt.w.d 1e-50", word: 0xc2009553, inputs: &[D(1, 0x358dee7a4ad4b81f)], out: X10, expect: 0x0000000000000000, fflags: 0b00001 },
    Case { name: "fcvt.w.d nan", word: 0xc2009553, inputs: &[D(1, 0x7ff8000000000000)], out: X10, expect: 0x000000007fffffff, fflags: 0b10000 },
    Case { name: "fcvt.w.d inf", word: 0xc2009553, inputs: &[D(1, 0x7ff0000000000000)], out: X10, expect: 0x000000007fffffff, fflags: 0b10000 },
    Case { name: "fcvt.w.d -inf", word: 0xc2009553, inputs: &[D(1, 0xfff0000000000000)], out: X10, expect: 0xffffffff80000000, fflags: 0b10000 },
    Case { name: "fcvt.w.d -0.5", word: 0xc2009553, inputs: &[D(1, 0xbfe0000000000000)], out: X10, expect: 0x0000000000000000, fflags: 0b00001 },
    Case { name: "fcvt.wu.d -0.5", word: 0xc2109553, inputs: &[D(1, 0xbfe0000000000000)], out: X10, expect: 0x0000000000000000, fflags: 0b00001 },
    Case { name: "fcvt.wu.d -1.0", word: 0xc2109553, inputs: &[D(1, 0xbff0000000000000)], out: X10, expect: 0x0000000000000000, fflags: 0b10000 },
    Case { name: "fcvt.wu.d 4294967295.5", word: 0xc2109553, inputs: &[D(1, 0x41effffffff00000)], out: X10, expect: 0xffffffffffffffff, fflags: 0b00001 },
    Case { name: "fcvt.wu.d 4294967296.0", word: 0xc2109553, inputs: &[D(1, 0x41f0000000000000)], out: X10, expect: 0xffffffffffffffff, fflags: 0b10000 },
    Case { name: "fcvt.wu.d 1e-50", word: 0xc2109553, inputs: &[D(1, 0x358dee7a4ad4b81f)], out: X10, expect: 0x0000000000000000, fflags: 0b00001 },
    Case { name: "fcvt.wu.d 3.0", word: 0xc2109553, inputs: &[D(1, 0x4008000000000000)], out: X10, expect: 0x0000000000000003, fflags: 0b00000 },
];

const CVT_TO_INT_BOUNDS: &[Case] = &[
    Case { name: "fcvt.l.d 9.223372036854776e+18", word: 0xc2209553, inputs: &[D(1, 0x43e0000000000000)], out: X10, expect: 0x7fffffffffffffff, fflags: 0b10000 },
    Case { name: "fcvt.l.d 9.223372036854775e+18", word: 0xc2209553, inputs: &[D(1, 0x43dfffffffffffff)], out: X10, expect: 0x7ffffffffffffc00, fflags: 0b00000 },
    Case { name: "fcvt.l.d -9.223372036854776e+18", word: 0xc2209553, inputs: &[D(1, 0xc3e0000000000000)], out: X10, expect: 0x8000000000000000, fflags: 0b00000 },
    Case { name: "fcvt.l.d -9.223372036854778e+18", word: 0xc2209553, inputs: &[D(1, 0xc3e0000000000001)], out: X10, expect: 0x8000000000000000, fflags: 0b10000 },
    Case { name: "fcvt.l.d 1.5", word: 0xc2209553, inputs: &[D(1, 0x3ff8000000000000)], out: X10, expect: 0x0000000000000001, fflags: 0b00001 },
    Case { name: "fcvt.l.d 1e-50", word: 0xc2209553, inputs: &[D(1, 0x358dee7a4ad4b81f)], out: X10, expect: 0x0000000000000000, fflags: 0b00001 },
    Case { name: "fcvt.l.d nan", word: 0xc2209553, inputs: &[D(1, 0x7ff8000000000000)], out: X10, expect: 0x7fffffffffffffff, fflags: 0b10000 },
    Case { name: "fcvt.lu.d 1.8446744073709552e+19", word: 0xc2309553, inputs: &[D(1, 0x43f0000000000000)], out: X10, expect: 0xffffffffffffffff, fflags: 0b10000 },
    Case { name: "fcvt.lu.d 1.844674407370955e+19", word: 0xc2309553, inputs: &[D(1, 0x43efffffffffffff)], out: X10, expect: 0xfffffffffffff800, fflags: 0b00000 },
    Case { name: "fcvt.lu.d -0.5", word: 0xc2309553, inputs: &[D(1, 0xbfe0000000000000)], out: X10, expect: 0x0000000000000000, fflags: 0b00001 },
    Case { name: "fcvt.lu.d -1.0", word: 0xc2309553, inputs: &[D(1, 0xbff0000000000000)], out: X10, expect: 0x0000000000000000, fflags: 0b10000 },
    Case { name: "fcvt.lu.d 1e-50", word: 0xc2309553, inputs: &[D(1, 0x358dee7a4ad4b81f)], out: X10, expect: 0x0000000000000000, fflags: 0b00001 },
    Case { name: "fcvt.w.s 2147483648.0", word: 0xc0009553, inputs: &[S(1, 0x4f000000)], out: X10, expect: 0x000000007fffffff, fflags: 0b10000 },
    Case { name: "fcvt.w.s -2147483648.0", word: 0xc0009553, inputs: &[S(1, 0xcf000000)], out: X10, expect: 0xffffffff80000000, fflags: 0b00000 },
    Case { name: "fcvt.w.s 1.5", word: 0xc0009553, inputs: &[S(1, 0x3fc00000)], out: X10, expect: 0x0000000000000001, fflags: 0b00001 },
    Case { name: "fcvt.w.s -2147483904.0", word: 0xc0009553, inputs: &[S(1, 0xcf000001)], out: X10, expect: 0xffffffff80000000, fflags: 0b10000 },
    Case { name: "fcvt.wu.s -0.5", word: 0xc0109553, inputs: &[S(1, 0xbf000000)], out: X10, expect: 0x0000000000000000, fflags: 0b00001 },
    Case { name: "fcvt.wu.s -1.0", word: 0xc0109553, inputs: &[S(1, 0xbf800000)], out: X10, expect: 0x0000000000000000, fflags: 0b10000 },
    Case { name: "fcvt.wu.s 4294967296.0", word: 0xc0109553, inputs: &[S(1, 0x4f800000)], out: X10, expect: 0xffffffffffffffff, fflags: 0b10000 },
    Case { name: "fcvt.wu.s 4294967040.0", word: 0xc0109553, inputs: &[S(1, 0x4f7fffff)], out: X10, expect: 0xffffffffffffff00, fflags: 0b00000 },
    Case { name: "fcvt.l.s 9.223372036854776e+18", word: 0xc0209553, inputs: &[S(1, 0x5f000000)], out: X10, expect: 0x7fffffffffffffff, fflags: 0b10000 },
    Case { name: "fcvt.l.s -9.223372036854776e+18", word: 0xc0209553, inputs: &[S(1, 0xdf000000)], out: X10, expect: 0x8000000000000000, fflags: 0b00000 },
    Case { name: "fcvt.l.s 1.5", word: 0xc0209553, inputs: &[S(1, 0x3fc00000)], out: X10, expect: 0x0000000000000001, fflags: 0b00001 },
    Case { name: "fcvt.lu.s 1.8446744073709552e+19", word: 0xc0309553, inputs: &[S(1, 0x5f800000)], out: X10, expect: 0xffffffffffffffff, fflags: 0b10000 },
    Case { name: "fcvt.lu.s 9.223372036854776e+18", word: 0xc0309553, inputs: &[S(1, 0x5f000000)], out: X10, expect: 0x8000000000000000, fflags: 0b00000 },
    Case { name: "fcvt.lu.s -0.5", word: 0xc0309553, inputs: &[S(1, 0xbf000000)], out: X10, expect: 0x0000000000000000, fflags: 0b00001 },
];

const INT_TO_FLOAT: &[Case] = &[
    Case { name: "fcvt.s.w 0x1000001", word: 0xd00581d3, inputs: &[X(11, 0x1000001)], out: F3, expect: 0xffffffff4b800000, fflags: 0b00001 },
    Case { name: "fcvt.s.w 0x1000000", word: 0xd00581d3, inputs: &[X(11, 0x1000000)], out: F3, expect: 0xffffffff4b800000, fflags: 0b00000 },
    Case { name: "fcvt.s.w -0x1000001", word: 0xd00581d3, inputs: &[X(11, 0xfffffffffeffffff)], out: F3, expect: 0xffffffffcb800000, fflags: 0b00001 },
    Case { name: "fcvt.s.wu 0xffffffff", word: 0xd01581d3, inputs: &[X(11, 0xffffffff)], out: F3, expect: 0xffffffff4f800000, fflags: 0b00001 },
    Case { name: "fcvt.s.l 0x7fffffffffffffff", word: 0xd02581d3, inputs: &[X(11, 0x7fffffffffffffff)], out: F3, expect: 0xffffffff5f000000, fflags: 0b00001 },
    Case { name: "fcvt.s.l 0x10000000000", word: 0xd02581d3, inputs: &[X(11, 0x10000000000)], out: F3, expect: 0xffffffff53800000, fflags: 0b00000 },
    Case { name: "fcvt.s.lu 0xffffffffffffffff", word: 0xd03581d3, inputs: &[X(11, 0xffffffffffffffff)], out: F3, expect: 0xffffffff5f800000, fflags: 0b00001 },
    Case { name: "fcvt.s.lu 0x8000000000000000", word: 0xd03581d3, inputs: &[X(11, 0x8000000000000000)], out: F3, expect: 0xffffffff5f000000, fflags: 0b00000 },
    Case { name: "fcvt.d.l 0x7fffffffffffffff", word: 0xd22581d3, inputs: &[X(11, 0x7fffffffffffffff)], out: F3, expect: 0x43e0000000000000, fflags: 0b00001 },
    Case { name: "fcvt.d.l 0x20000000000001", word: 0xd22581d3, inputs: &[X(11, 0x20000000000001)], out: F3, expect: 0x4340000000000000, fflags: 0b00001 },
    Case { name: "fcvt.d.l -0x20000000000000", word: 0xd22581d3, inputs: &[X(11, 0xffe0000000000000)], out: F3, expect: 0xc340000000000000, fflags: 0b00000 },
    Case { name: "fcvt.d.lu 0xffffffffffffffff", word: 0xd23581d3, inputs: &[X(11, 0xffffffffffffffff)], out: F3, expect: 0x43f0000000000000, fflags: 0b00001 },
    Case { name: "fcvt.d.w -0x5", word: 0xd20581d3, inputs: &[X(11, 0xfffffffffffffffb)], out: F3, expect: 0xc014000000000000, fflags: 0b00000 },
    Case { name: "fcvt.d.wu 0xffffffff", word: 0xd21581d3, inputs: &[X(11, 0xffffffff)], out: F3, expect: 0x41efffffffe00000, fflags: 0b00000 },
];

const CVT_S_D: &[Case] = &[
    Case { name: "fcvt.s.d 1.0", word: 0x401081d3, inputs: &[D(1, 0x3ff0000000000000)], out: F3, expect: 0xffffffff3f800000, fflags: 0b00000 },
    Case { name: "fcvt.s.d 0.1", word: 0x401081d3, inputs: &[D(1, 0x3fb999999999999a)], out: F3, expect: 0xffffffff3dcccccd, fflags: 0b00001 },
    Case { name: "fcvt.s.d 1e300", word: 0x401081d3, inputs: &[D(1, 0x7e37e43c8800759c)], out: F3, expect: 0xffffffff7f800000, fflags: 0b00101 },
    Case { name: "fcvt.s.d -1e300", word: 0x401081d3, inputs: &[D(1, 0xfe37e43c8800759c)], out: F3, expect: 0xffffffffff800000, fflags: 0b00101 },
    Case { name: "fcvt.s.d f32max", word: 0x401081d3, inputs: &[D(1, 0x47efffffe0000000)], out: F3, expect: 0xffffffff7f7fffff, fflags: 0b00000 },
    Case { name: "fcvt.s.d f32max+2^103 (tie->inf)", word: 0x401081d3, inputs: &[D(1, 0x47effffff0000000)], out: F3, expect: 0xffffffff7f800000, fflags: 0b00101 },
    Case { name: "fcvt.s.d f32max+2^102", word: 0x401081d3, inputs: &[D(1, 0x47efffffe8000000)], out: F3, expect: 0xffffffff7f7fffff, fflags: 0b00001 },
    Case { name: "fcvt.s.d 2^-130", word: 0x401081d3, inputs: &[D(1, 0x37d0000000000000)], out: F3, expect: 0xffffffff00080000, fflags: 0b00000 },
    Case { name: "fcvt.s.d 2^-130*(1+2^-30)", word: 0x401081d3, inputs: &[D(1, 0x37d0000000400000)], out: F3, expect: 0xffffffff00080000, fflags: 0b00011 },
    Case { name: "fcvt.s.d 1e-50", word: 0x401081d3, inputs: &[D(1, 0x358dee7a4ad4b81f)], out: F3, expect: 0xffffffff00000000, fflags: 0b00011 },
    Case { name: "fcvt.s.d 2^-126", word: 0x401081d3, inputs: &[D(1, 0x3810000000000000)], out: F3, expect: 0xffffffff00800000, fflags: 0b00000 },
    Case { name: "fcvt.s.d 2^-126-2^-152", word: 0x401081d3, inputs: &[D(1, 0x380ffffff8000000)], out: F3, expect: 0xffffffff00800000, fflags: 0b00001 },
    Case { name: "fcvt.s.d 2^-126-3*2^-152", word: 0x401081d3, inputs: &[D(1, 0x380fffffe8000000)], out: F3, expect: 0xffffffff00800000, fflags: 0b00011 },
    Case { name: "fcvt.s.d -(2^-126-3*2^-152)", word: 0x401081d3, inputs: &[D(1, 0xb80fffffe8000000)], out: F3, expect: 0xffffffff80800000, fflags: 0b00011 },
    Case { name: "fcvt.s.d 2^-150", word: 0x401081d3, inputs: &[D(1, 0x3690000000000000)], out: F3, expect: 0xffffffff00000000, fflags: 0b00011 },
    Case { name: "fcvt.s.d 2^-149*1.5", word: 0x401081d3, inputs: &[D(1, 0x36a8000000000000)], out: F3, expect: 0xffffffff00000002, fflags: 0b00011 },
    Case { name: "fcvt.s.d snan", word: 0x401081d3, inputs: &[D(1, 0x7ff4000000000000)], out: F3, expect: 0xffffffff7fc00000, fflags: 0b10000 },
    Case { name: "fcvt.s.d qnan", word: 0x401081d3, inputs: &[D(1, 0x7ff8000000000000)], out: F3, expect: 0xffffffff7fc00000, fflags: 0b00000 },
    Case { name: "fcvt.s.d inf", word: 0x401081d3, inputs: &[D(1, 0x7ff0000000000000)], out: F3, expect: 0xffffffff7f800000, fflags: 0b00000 },
    Case { name: "fcvt.s.d -0", word: 0x401081d3, inputs: &[D(1, 0x8000000000000000)], out: F3, expect: 0xffffffff80000000, fflags: 0b00000 },
    Case { name: "fcvt.d.s snan", word: 0x420081d3, inputs: &[S(1, 0x7fa00000)], out: F3, expect: 0x7ff8000000000000, fflags: 0b10000 },
];

/// FNMADD is -(a*b) - c and FNMSUB is -(a*b) + c, so an exact zero result
/// takes its sign from that sum rather than from negating a rounded
/// a*b + c. Vectors are from riscv-arch-test (`fnmadd.d_b1-01`,
/// `fnmadd_b1-01`, `fnmsub.d_b15-032`); expected values are Sail's.
#[test]
fn negated_fma_exact_zero_has_the_sign_of_the_specified_sum() {
    check(NEGATED_FMA_ZERO);
}

const NEGATED_FMA_ZERO: &[Case] = &[
    Case { name: "fnmadd.d -(+0*2^-1022) - -0", word: 0x222081cf, inputs: &[D(1, 0x0), D(2, 0x0010000000000000), D(4, 0x8000000000000000)], out: F3, expect: 0x0, fflags: 0 },
    Case { name: "fnmadd.s -(+0*2^-126) - -0", word: 0x202081cf, inputs: &[S(1, 0x0), S(2, 0x00800000), S(4, 0x80000000)], out: F3, expect: 0xffffffff00000000, fflags: 0 },
    Case { name: "fnmsub.d -(x*+0) + +0", word: 0x222081cb, inputs: &[D(1, 0x5f8e759ff97b7507), D(2, 0x0), D(4, 0x0)], out: F3, expect: 0x0, fflags: 0 },
];
