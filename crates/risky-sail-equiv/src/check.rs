//! Compare Risky's interpreter with the Sail traces of one instruction form.
//!
//! Each form's generated `check_*` function (see [`Prepared`]) builds an
//! opcode from the form's concrete bits and arbitrary values for its
//! symbolic fields, picks arbitrary register values and an instruction
//! address, runs Risky on a memory that returns arbitrary values and
//! records every access, and then evaluates every Sail trace. Exactly one
//! trace's path condition must hold (Sail's paths cover every input and are
//! disjoint), and that trace must agree with Risky:
//!
//! - `Retire_Success`: Risky did not trap, and the integer registers, the
//!   next PC, and the sequence of memory reads and writes (address, size,
//!   and stored value) are equal. The path writes no register outside the
//!   comparison.
//! - `Memory_Exception`: Risky raised the corresponding trap for the same
//!   address and changed no register or memory.
//! - `Illegal_Instruction` and `Trap` (`ECALL`, `EBREAK`): Risky raised the
//!   corresponding trap.
//!
//! Risky runs as `step` does after fetching: `decode` (after expanding a
//! compressed encoding), then `step_with_instr`. The decoded instruction is
//! first rebuilt with the variant the form must decode to (`narrow`),
//! which keeps Kani from encoding every instruction the interpreter
//! implements. Without Kani, `step` itself also runs on each input and must
//! give the same outcome, CPU state, and memory accesses. Under Kani the arbitrary values are symbolic and this is a
//! proof for all of them; under `cargo test` they are pseudo-random.
//!
//! Assumptions:
//!
//! - Loads, stores, and AMOs address the Sail platform's RAM
//!   (`0x8000_0000..0x1_0000_0000`). Elsewhere Sail models device memory or
//!   access faults, which Risky's memory backends decide instead.
//! - Memory writes succeed, and reads return the same value to both sides.
//! - The instruction address is 2-byte aligned.
//! - Reserved compressed encodings ([`reserved_compressed`]) must raise
//!   illegal-instruction in Risky and are not compared with Sail.

use crate::spec::{Env, Exception, Form, MAX_ACCESSES, SailResult, Source};
use risky_core::{Cpu64, GuestMemory, Instr, MemFault, StepOutcome, Trap};
use core::cell::RefCell;

// Assertions whose messages are only formatted without Kani: under Kani,
// formatting would add the formatting machinery to every proof.
macro_rules! require {
    ($cond:expr, $($msg:tt)+) => {{
        #[cfg(kani)]
        assert!($cond);
        #[cfg(not(kani))]
        assert!($cond, $($msg)+);
    }};
}
macro_rules! require_eq {
    ($a:expr, $b:expr, $($msg:tt)+) => {{
        #[cfg(kani)]
        assert!($a == $b);
        #[cfg(not(kani))]
        assert_eq!($a, $b, $($msg)+);
    }};
}
macro_rules! fail {
    ($($msg:tt)+) => {{
        #[cfg(kani)]
        panic!();
        #[cfg(not(kani))]
        panic!($($msg)+);
    }};
}

const RAM: core::ops::Range<u64> = 0x8000_0000..0x1_0000_0000;

/// Guest memory for one step: fetches return the instruction under test,
/// data reads return arbitrary values, and every data access is recorded.
struct Recorder<'a, S: Source> {
    word: u32,
    source: &'a S,
    /// Values for the reads to return instead of `source`'s, to repeat a
    /// step on the same memory contents.
    replay: Option<[u64; MAX_ACCESSES]>,
    log: RefCell<Log>,
}

#[derive(Default, PartialEq, Debug)]
struct Log {
    reads: [(u64, usize, u64); MAX_ACCESSES],
    n_reads: usize,
    writes: [(u64, u64, usize); MAX_ACCESSES],
    n_writes: usize,
    overflow: bool,
}

impl<S: Source> Recorder<'_, S> {
    fn read(&self, addr: u64, size: usize) -> Result<u64, MemFault> {
        let mut log = self.log.borrow_mut();
        let v = match self.replay {
            Some(values) => values[log.n_reads.min(MAX_ACCESSES - 1)],
            None => self.source.any() as u64,
        };
        let v = if size == 8 { v } else { v & ((1u64 << (8 * size)) - 1) };
        if log.n_reads == MAX_ACCESSES {
            log.overflow = true;
        } else {
            let k = log.n_reads;
            log.reads[k] = (addr, size, v);
            log.n_reads += 1;
        }
        Ok(v)
    }

    fn write(&self, addr: u64, value: u64, size: usize) -> Result<(), MemFault> {
        let mut log = self.log.borrow_mut();
        if log.n_writes == MAX_ACCESSES {
            log.overflow = true;
        } else {
            let k = log.n_writes;
            log.writes[k] = (addr, value, size);
            log.n_writes += 1;
        }
        Ok(())
    }
}

impl<S: Source> GuestMemory for Recorder<'_, S> {
    fn read_u8(&self, a: u64) -> Result<u8, MemFault> { self.read(a, 1).map(|v| v as u8) }
    fn read_u16(&self, a: u64) -> Result<u16, MemFault> { self.read(a, 2).map(|v| v as u16) }
    fn read_u32(&self, a: u64) -> Result<u32, MemFault> { self.read(a, 4).map(|v| v as u32) }
    fn read_u64(&self, a: u64) -> Result<u64, MemFault> { self.read(a, 8) }
    fn write_u8(&mut self, a: u64, v: u8) -> Result<(), MemFault> { self.write(a, u64::from(v), 1) }
    fn write_u16(&mut self, a: u64, v: u16) -> Result<(), MemFault> { self.write(a, u64::from(v), 2) }
    fn write_u32(&mut self, a: u64, v: u32) -> Result<(), MemFault> { self.write(a, u64::from(v), 4) }
    fn write_u64(&mut self, a: u64, v: u64) -> Result<(), MemFault> { self.write(a, v, 8) }
    // Every fetch returns the instruction under test, whatever the
    // address: `step` fetches only at `pc` (and the upper half of a 32-bit
    // instruction with `fetch_u32`). Comparing the fetch address with a
    // symbolic `pc` would make the decoded instruction symbolic for Kani.
    fn fetch_u16(&self, _a: u64) -> Result<u16, MemFault> {
        Ok(self.word as u16)
    }
    fn fetch_u32(&self, _a: u64) -> Result<u32, MemFault> {
        Ok(self.word)
    }
}

/// How a source checks an assumption: Kani assumes it; a random source
/// rejects the sample.
pub trait Assume: Source {
    /// `true` if the input should be checked.
    fn assume(&self, cond: bool) -> bool;

    /// Whether to bound the operands of multiplications and divisions (see
    /// [`Form::bounded`]): Kani cannot prove two 64-bit dividers or
    /// multipliers equal, while random inputs need no bound.
    fn bounds_arithmetic(&self) -> bool;
}

/// The bound on multiplication and division operands for Kani: the low
/// `n` bits, sign-extended, are an 8-bit value or one of the boundary values
/// `MIN`, `MIN + 1`, `MAX - 1`, `MAX`. Bits above `n` are unconstrained.
fn small_operand(v: u64, n: u32) -> bool {
    let s = 64 - n;
    let lo = ((v << s) as i64) >> s;
    let (min, max) = (i64::MIN >> s, i64::MAX >> s);
    (-128..=127).contains(&lo) || lo == min || lo == min + 1 || lo == max - 1 || lo == max
}

/// The source registers of a multiplication or division.
fn arithmetic_operands(instr: Instr) -> Option<(u8, u8)> {
    use risky_core::Instr::{Div, Divu, Divuw, Divw, Mulh, Mulhsu, Mulhu, Rem, Remu, Remuw, Remw};
    match instr {
        Mulh { rs1, rs2, .. } | Mulhsu { rs1, rs2, .. } | Mulhu { rs1, rs2, .. } | Div { rs1, rs2, .. }
        | Divu { rs1, rs2, .. } | Rem { rs1, rs2, .. } | Remu { rs1, rs2, .. } | Divw { rs1, rs2, .. }
        | Divuw { rs1, rs2, .. } | Remw { rs1, rs2, .. } | Remuw { rs1, rs2, .. } => Some((rs1, rs2)),
        _ => None,
    }
}

/// The effective address and size of a memory instruction, from Risky's own
/// decoding, used only to state the RAM assumption. (A wrong address
/// computation would show wherever Risky's address is in RAM, as a
/// difference from Sail's address for the recorded access.)
#[allow(clippy::enum_glob_use)]
fn effective_address(instr: Instr, x: &[u64; 32]) -> Option<u64> {
    use risky_core::Instr::*;
    let base_imm = match instr {
        Lb { rs1, imm, .. } | Lh { rs1, imm, .. } | Lw { rs1, imm, .. } | Ld { rs1, imm, .. }
        | Lbu { rs1, imm, .. } | Lhu { rs1, imm, .. } | Lwu { rs1, imm, .. }
        | Sb { rs1, imm, .. } | Sh { rs1, imm, .. } | Sw { rs1, imm, .. } | Sd { rs1, imm, .. } => (rs1, imm),
        AmoSwapW { rs1, .. } | AmoAddW { rs1, .. } | AmoXorW { rs1, .. } | AmoAndW { rs1, .. }
        | AmoOrW { rs1, .. } | AmoMinW { rs1, .. } | AmoMaxW { rs1, .. } | AmoMinuW { rs1, .. }
        | AmoMaxuW { rs1, .. } | AmoSwapD { rs1, .. } | AmoAddD { rs1, .. } | AmoXorD { rs1, .. }
        | AmoAndD { rs1, .. } | AmoOrD { rs1, .. } | AmoMinD { rs1, .. } | AmoMaxD { rs1, .. }
        | AmoMinuD { rs1, .. } | AmoMaxuD { rs1, .. } => (rs1, 0),
        _ => return None,
    };
    Some(x[base_imm.0 as usize].wrapping_add(base_imm.1 as u64))
}

/// Whether a compressed encoding is one the RV64C specification reserves.
/// Risky must raise illegal-instruction for these; the Sail model checked
/// here executes some of them (`C.LUI` and `C.ADDI16SP` with a zero
/// immediate) as the corresponding base instruction, so they are not
/// compared with it.
pub fn reserved_compressed(word: u32) -> bool {
    let w = word & 0xffff;
    let (op, funct3) = (w & 3, (w >> 13) & 7);
    let rd = (w >> 7) & 0x1f;
    let imm_zero = (w >> 12) & 1 == 0 && (w >> 2) & 0x1f == 0;
    match (op, funct3) {
        (0b00, 0b000) => (w >> 5) & 0xff == 0,      // C.ADDI4SPN, nzuimm = 0
        (0b01, 0b001) => rd == 0,                    // C.ADDIW, rd = x0
        (0b01, 0b011) => rd != 0 && imm_zero,        // C.ADDI16SP, C.LUI, nzimm = 0
        (0b10, 0b010 | 0b011) => rd == 0,            // C.LWSP, C.LDSP, rd = x0
        (0b10, 0b100) => w >> 12 & 1 == 0 && rd == 0 && (w >> 2) & 0x1f == 0, // C.JR, rs1 = x0
        _ => false,
    }
}

/// Risky's decoding of `word`, as `step` does it: compressed encodings are
/// expanded first.
fn decode(word: u32, bits: u32) -> Instr {
    if bits == 16 { risky_core::decode(risky_core::rvc::decompress(word as u16)) } else { risky_core::decode(word) }
}

/// `instr` rebuilt as the variant of `sample`, and whether it was
/// `Illegal` (in which case the fields are `sample`'s).
///
/// A form's encodings must all decode to the variant its sample (every
/// symbolic field set) decodes to, or to `Illegal` for reserved encodings;
/// anything else fails the check. The variant is rebuilt after the match,
/// so its discriminant is a constant and Kani encodes only that arm of the
/// interpreter. Matching on the symbolic result of `decode`, or on a value
/// that is one of two variants, makes it encode every instruction Risky
/// implements.
#[allow(clippy::unused_unit)]
fn narrow(sample: Instr, instr: Instr) -> (Instr, bool) {
    macro_rules! narrow {
        ($($v:ident { $($f:ident),* }),* $(,)?) => {
            match sample {
                $(Instr::$v { .. } => {
                    let mut illegal = false;
                    #[allow(unused_parens)]
                    let ($($f,)*) = match instr {
                        Instr::$v { $($f),* } => ($($f,)*),
                        Instr::Illegal => {
                            illegal = true;
                            let Instr::$v { $($f),* } = sample else { unreachable!() };
                            ($($f,)*)
                        }
                        other => fail!("decoded to {other:?}, expected {sample:?}"),
                    };
                    (Instr::$v { $($f),* }, illegal)
                })*
                other => fail!("the form's sample decodes to {other:?}, which the check does not cover"),
            }
        };
    }
    narrow!(
        Lui { rd, imm }, Auipc { rd, imm }, Jal { rd, imm }, Jalr { rd, rs1, imm },
        Lb { rd, rs1, imm }, Lh { rd, rs1, imm }, Lw { rd, rs1, imm }, Ld { rd, rs1, imm },
        Lbu { rd, rs1, imm }, Lhu { rd, rs1, imm }, Lwu { rd, rs1, imm },
        Beq { rs1, rs2, imm }, Bne { rs1, rs2, imm }, Blt { rs1, rs2, imm }, Bge { rs1, rs2, imm },
        Bltu { rs1, rs2, imm }, Bgeu { rs1, rs2, imm },
        Sb { rs1, rs2, imm }, Sh { rs1, rs2, imm }, Sw { rs1, rs2, imm }, Sd { rs1, rs2, imm },
        Addi { rd, rs1, imm }, Slti { rd, rs1, imm }, Sltiu { rd, rs1, imm }, Xori { rd, rs1, imm },
        Ori { rd, rs1, imm }, Andi { rd, rs1, imm },
        Slli { rd, rs1, shamt }, Srli { rd, rs1, shamt }, Srai { rd, rs1, shamt },
        Addiw { rd, rs1, imm }, Slliw { rd, rs1, shamt }, Srliw { rd, rs1, shamt }, Sraiw { rd, rs1, shamt },
        Add { rd, rs1, rs2 }, Sub { rd, rs1, rs2 }, Sll { rd, rs1, rs2 }, Slt { rd, rs1, rs2 },
        Sltu { rd, rs1, rs2 }, Xor { rd, rs1, rs2 }, Srl { rd, rs1, rs2 }, Sra { rd, rs1, rs2 },
        Or { rd, rs1, rs2 }, And { rd, rs1, rs2 },
        Addw { rd, rs1, rs2 }, Subw { rd, rs1, rs2 }, Sllw { rd, rs1, rs2 }, Srlw { rd, rs1, rs2 },
        Sraw { rd, rs1, rs2 },
        Mul { rd, rs1, rs2 }, Mulh { rd, rs1, rs2 }, Mulhsu { rd, rs1, rs2 }, Mulhu { rd, rs1, rs2 },
        Div { rd, rs1, rs2 }, Divu { rd, rs1, rs2 }, Rem { rd, rs1, rs2 }, Remu { rd, rs1, rs2 },
        Mulw { rd, rs1, rs2 }, Divw { rd, rs1, rs2 }, Divuw { rd, rs1, rs2 }, Remw { rd, rs1, rs2 },
        Remuw { rd, rs1, rs2 },
        AmoSwapW { rd, rs1, rs2 }, AmoSwapD { rd, rs1, rs2 }, AmoAddW { rd, rs1, rs2 }, AmoAddD { rd, rs1, rs2 },
        AmoXorW { rd, rs1, rs2 }, AmoXorD { rd, rs1, rs2 }, AmoAndW { rd, rs1, rs2 }, AmoAndD { rd, rs1, rs2 },
        AmoOrW { rd, rs1, rs2 }, AmoOrD { rd, rs1, rs2 }, AmoMinW { rd, rs1, rs2 }, AmoMinD { rd, rs1, rs2 },
        AmoMaxW { rd, rs1, rs2 }, AmoMaxD { rd, rs1, rs2 }, AmoMinuW { rd, rs1, rs2 }, AmoMinuD { rd, rs1, rs2 },
        AmoMaxuW { rd, rs1, rs2 }, AmoMaxuD { rd, rs1, rs2 },
        Fence {}, FenceI {}, Ecall {}, Ebreak {},
    )
}

/// Whether Risky's `trap`, raised by the instruction at `pc`, is the one
/// Sail's `sail` result describes: the same kind, address, and instruction.
fn trap_matches(trap: &Trap, sail: SailResult, pc: u64) -> bool {
    match (sail, trap) {
        (SailResult::MemoryException(a, Exception::LoadAddrAlign), &Trap::MisalignedLoad { pc: p, addr })
        | (SailResult::MemoryException(a, Exception::SamoAddrAlign), &Trap::MisalignedStore { pc: p, addr })
        | (SailResult::MemoryException(a, Exception::LoadAccessFault), &Trap::LoadFault { pc: p, addr })
        | (SailResult::MemoryException(a, Exception::SamoAccessFault), &Trap::StoreFault { pc: p, addr }) => {
            a == addr && p == pc
        }
        (SailResult::Illegal, &Trap::IllegalInstruction { pc: p, .. }) => p == pc,
        // This model's `EBREAK` returns `Memory_Exception(PC, E_Breakpoint)`.
        (SailResult::MemoryException(a, Exception::Breakpoint), &Trap::Breakpoint { pc: p }) => a == pc && p == pc,
        // `Trap(..)` comes only from `ECALL` among the covered instructions.
        (SailResult::Trap, &Trap::EnvCall { pc: p }) => p == pc,
        _ => false,
    }
}

/// Inputs for one form and Risky's result on them, against which each
/// Sail trace is judged.
pub struct Prepared<'f> {
    form: &'f Form,
    segs: [(&'static str, u128); 4],
    n_segs: usize,
    x: [u64; 32],
    pc: u64,
    cpu: Cpu64,
    outcome: StepOutcome,
    log: Log,
    /// A reserved compressed encoding, which is not compared with Sail.
    reserved: bool,
}

impl<'f> Prepared<'f> {
    /// Choose inputs from `source`, apply the form's assumptions, and run
    /// Risky's `step`. `None` if a random source rejected the inputs.
    pub fn new<S: Assume>(form: &'f Form, source: &S) -> Option<Self> {
        // The opcode.
        let mut segs: [(&'static str, u128); 4] = [("", 0); 4];
        let mut word = form.fixed;
        for (k, &(name, width, lo)) in form.fields.iter().enumerate() {
            let v = source.any() & ((1u128 << width) - 1);
            segs[k] = (name, v);
            word |= (v as u32) << lo;
        }

        // Registers and the instruction address.
        let mut x = [0u64; 32];
        for r in x.iter_mut().skip(1) {
            *r = source.any() as u64;
        }
        let pc = source.any() as u64 & !1;
        // Risky's decoding, narrowed to the form's instruction (see
        // `narrow`).
        let mut sample_word = form.fixed;
        for &(_, width, lo) in form.fields {
            sample_word |= ((1u32 << width) - 1) << lo;
        }
        let (instr, illegal) = narrow(decode(sample_word, form.bits), decode(word, form.bits));
        if let Some(ea) = effective_address(instr, &x).filter(|_| !illegal) {
            let size = form.access;
            let in_ram = ea >= RAM.start && ea.checked_add(size).is_some_and(|end| end <= RAM.end);
            if !source.assume(in_ram) {
                return None;
            }
        }
        if form.bounded != 0 && source.bounds_arithmetic() {
            if let Some((rs1, rs2)) = arithmetic_operands(instr) {
                let ok = small_operand(x[rs1 as usize], form.bounded) && small_operand(x[rs2 as usize], form.bounded);
                if !source.assume(ok) {
                    return None;
                }
            }
        }

        // Risky.
        let mut cpu = Cpu64::new();
        for (i, &v) in x.iter().enumerate().skip(1) {
            cpu.set_x(i as u8, v);
        }
        cpu.pc = pc;
        // `step` after its fetch: `execute` on the decoded instruction.
        // (`step_with_instr` re-reads the encoding only for `Illegal`.)
        let cpu_in = cpu.clone();
        let mut mem = Recorder { word, source, replay: None, log: RefCell::new(Log::default()) };
        // Two calls, so each sees a concrete variant (see `narrow`).
        let outcome = if illegal {
            risky_core::step_with_instr(&mut cpu, &mut mem, pc, Instr::Illegal, form.length)
        } else {
            risky_core::step_with_instr(&mut cpu, &mut mem, pc, instr, form.length)
        };
        let log = mem.log.into_inner();
        #[cfg(not(kani))]
        {
            // Without Kani, also run `step` itself on the same memory
            // contents, which must do exactly the same.
            let mut cpu2 = cpu_in;
            let replay = core::array::from_fn(|k| log.reads[k].2);
            let mut mem2 = Recorder { word, source, replay: Some(replay), log: RefCell::new(Log::default()) };
            let outcome2 = risky_core::step(&mut cpu2, &mut mem2);
            assert_eq!(format!("{outcome:?}"), format!("{outcome2:?}"), "{}: step and step_with_instr differ", form.name);
            assert_eq!(format!("{cpu:?}"), format!("{cpu2:?}"), "{}: step and step_with_instr differ", form.name);
            assert_eq!(log, mem2.log.into_inner(), "{}: step and step_with_instr differ", form.name);
        }
        #[cfg(kani)]
        let _ = cpu_in;
        require!(!log.overflow, "{}: Risky made more memory accesses than expected", form.name);
        let reserved = form.bits == 16 && reserved_compressed(word);
        if reserved {
            require!(
                matches!(outcome, StepOutcome::Trapped(Trap::IllegalInstruction { .. })),
                "{}: reserved encoding {word:#06x} did not trap: {outcome:?}",
                form.name
            );
        }
        Some(Self { form, segs, n_segs: form.fields.len(), x, pc, cpu, outcome, log, reserved })
    }

    /// An environment for evaluating one trace on these inputs.
    pub fn env<'a, S: Source>(&'a self, source: &'a S, read_values: &'a [u64; MAX_ACCESSES]) -> Env<'a, S> {
        Env::new(&self.segs[..self.n_segs], &self.x, self.pc, self.form.length, read_values, self.log.n_reads, source)
    }

    /// The values Risky's memory returned, for [`env`](Self::env).
    pub fn read_values(&self) -> [u64; MAX_ACCESSES] {
        let mut v = [0u64; MAX_ACCESSES];
        // Every entry: unused ones are zero. Loops and slices bounded by
        // `n_reads`, which can be symbolic, are expensive for Kani.
        for (v, r) in v.iter_mut().zip(&self.log.reads) {
            *v = r.2;
        }
        v
    }

    /// Require Risky to agree with a trace whose path condition held.
    fn judge<S: Source>(&self, e: &Env<'_, S>) {
        let (form, cpu, log, outcome) = (self.form, &self.cpu, &self.log, &self.outcome);
        if self.reserved {
            return;
        }
        require!(!e.overflow, "{}: Sail path made accesses Risky did not", form.name);
        let result = e.result.expect("trace without a result");
        match result {
            SailResult::Retire => {
                require!(matches!(outcome, StepOutcome::Ok), "{}: Sail retires, Risky trapped: {outcome:?}", form.name);
                require!(e.unmodeled.is_none(), "{}: Sail wrote {:?}", form.name, e.unmodeled);
                for i in 1..32 {
                    require_eq!(cpu.x(i as u8), e.x[i], "{}: x{i}", form.name);
                }
                let next = e.next_pc.unwrap_or(self.pc.wrapping_add(form.length));
                require_eq!(cpu.pc, next, "{}: next pc", form.name);
                require_eq!(e.n_reads, log.n_reads, "{}: number of reads", form.name);
                // Constant bounds: see `read_values`.
                for k in 0..MAX_ACCESSES {
                    if k < e.n_reads {
                        require_eq!(e.reads[k], (log.reads[k].0, log.reads[k].1), "{}: read {k}", form.name);
                    }
                }
                require_eq!(e.n_writes, log.n_writes, "{}: number of writes", form.name);
                for k in 0..MAX_ACCESSES {
                    if k < e.n_writes {
                        require_eq!(e.writes[k], log.writes[k], "{}: write {k}", form.name);
                    }
                }
            }
            other => {
                let StepOutcome::Trapped(trap) = outcome else {
                    panic!("{}: Sail returns {other:?}, Risky retired", form.name);
                };
                require!(trap_matches(trap, other, self.pc), "{}: Sail {other:?}, Risky {trap:?}", form.name);
                require_eq!(log.n_writes, 0, "{}: Risky wrote memory before trapping", form.name);
                for i in 1..32 {
                    require_eq!(cpu.x(i as u8), self.x[i], "{}: x{i} changed by a trapping instruction", form.name);
                }
            }
        }
    }

    /// Require exactly one Sail path to hold for the inputs (Sail's paths
    /// cover every input and are disjoint), and Risky to agree with it.
    pub fn finish<S: Source>(&self, held: u32, env: Option<&Env<'_, S>>) {
        require!(held <= 1, "{}: {held} Sail paths hold for one input", self.form.name);
        match env {
            Some(e) => self.judge(e),
            None => require!(self.reserved, "{}: no Sail path covers this input", self.form.name),
        }
    }
}

/// Pseudo-random inputs, for `cargo test`.
pub struct Random {
    state: core::cell::Cell<u64>,
}

impl Random {
    /// A generator seeded with `seed`.
    pub fn new(seed: u64) -> Self {
        Self { state: core::cell::Cell::new(seed | 1) }
    }

    fn next(&self) -> u64 {
        let mut x = self.state.get();
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.state.set(x);
        x
    }
}

impl Source for Random {
    fn any(&self) -> u128 {
        // Bias toward small and boundary values, which reach more paths.
        let r = self.next();
        let v = match r % 8 {
            0 => 0,
            1 => u64::MAX,
            2 => r >> 59,
            3 => 1u64 << (r >> 58),
            4 => 0x8000_0000 + ((r >> 20) & 0x7fff_fff8),
            _ => self.next(),
        };
        u128::from(v) | (u128::from(self.next()) << 64)
    }
}

impl Assume for Random {
    fn assume(&self, cond: bool) -> bool {
        cond
    }

    fn bounds_arithmetic(&self) -> bool {
        false
    }
}

/// Symbolic inputs, for Kani.
#[cfg(kani)]
pub struct Symbolic;

#[cfg(kani)]
impl Source for Symbolic {
    fn any(&self) -> u128 {
        kani::any()
    }
}

#[cfg(kani)]
impl Assume for Symbolic {
    fn assume(&self, cond: bool) -> bool {
        kani::assume(cond);
        true
    }

    fn bounds_arithmetic(&self) -> bool {
        true
    }
}

