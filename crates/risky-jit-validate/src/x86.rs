//! Validation of the x86-64 code the IR backend emits
//! (`risky_jit::x86_64::compile_ir_for`).
//!
//! The emitted code is decoded instruction by instruction, for exactly the
//! subset of x86-64 that backend produces (anything else is an error, so a
//! new encoding cannot pass unnoticed), and executed symbolically over
//! [`Bv`]: general-purpose registers, the stack frame, the `Cpu64` fields
//! the code reads and writes, and the flags of the last comparison. A
//! conditional jump forks the execution. Each path ends in a `ret` (back to
//! the runtime) or a `jmp rax` through a link-pool word (to another block).
//!
//! On every path, the block's effect must be the IR block's: `cpu.xregs`
//! hold the IR block's registers, `cpu.pc` its next PC, `cpu.instret` grows
//! by the block's instruction count, the stack pointer and the argument
//! registers are restored, and nothing else in `Cpu64` changes except the
//! link budget. Every stack access must be an aligned 64-bit access inside
//! the frame the code allocated (between the stack pointer and the return
//! address), the stack pointer may change only by 64-bit arithmetic, and
//! every `Cpu64` access must be a 64-bit one. A linked exit must go to the link site for the next PC, and
//! only while the budget allows it (the budget decreases by one); otherwise
//! the code returns `STOP_NEXT_BLOCK`.

use crate::bv::Bv;
use crate::guest::Outcome;
use risky_core::Cpu64;
use std::collections::BTreeMap;

/// An abstract value in a host register or memory slot.
#[derive(Clone, Debug)]
enum Val<V> {
    /// Data.
    Data(V),
    /// `cpu + offset` (the first argument).
    Cpu(i64),
    /// The memory argument.
    Mem,
    /// The stack pointer at entry, plus an offset.
    Stack(i64),
    /// The content of the link-pool word at this code offset.
    Pool(usize),
}

/// A memory operand or register.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rm {
    Reg(u8),
    /// `[base + disp]` with a register base.
    Mem(u8, i32),
    /// `[rip + disp]`, as the absolute code offset it refers to.
    Rip(usize),
}

/// One decoded instruction.
#[derive(Clone, Copy, Debug)]
enum Insn {
    /// `mov dst, src` (64-bit if `w`, else 32-bit with zero extension).
    Mov { w: bool, dst: Rm, src: Rm },
    /// `mov dst, imm` (sign-extended imm32, or a full 64-bit immediate).
    MovImm { w: bool, dst: Rm, imm: u64 },
    /// ALU op `dst = dst op src` (`op` is the /r digit: 0 add, 1 or, 4 and,
    /// 5 sub, 6 xor, 7 cmp).
    Alu { w: bool, op: u8, dst: Rm, src: Rm },
    AluImm { w: bool, op: u8, dst: Rm, imm: i64 },
    Test { w: bool, a: Rm, b: Rm },
    Imul { w: bool, dst: u8, src: Rm },
    /// Shift by `cl` (`count` None) or an immediate: 4 shl, 5 shr, 7 sar.
    Shift { w: bool, op: u8, dst: Rm, count: Option<u8> },
    Cdqe,
    /// `setcc al`.
    Setcc { cc: u8, dst: Rm },
    /// `movzx r32, r/m8`.
    Movzx8 { dst: u8, src: Rm },
    /// `jcc` to an absolute code offset.
    Jcc { cc: u8, target: usize },
    Jmp { target: usize },
    JmpReg(u8),
    Ret,
}

struct Decoder<'a> {
    code: &'a [u8],
    pos: usize,
}

impl Decoder<'_> {
    fn byte(&mut self) -> Result<u8, String> {
        let b = *self.code.get(self.pos).ok_or("truncated instruction")?;
        self.pos += 1;
        Ok(b)
    }
    fn i32(&mut self) -> Result<i32, String> {
        let b = self.code.get(self.pos..self.pos + 4).ok_or("truncated immediate")?;
        self.pos += 4;
        Ok(i32::from_le_bytes(b.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64, String> {
        let b = self.code.get(self.pos..self.pos + 8).ok_or("truncated immediate")?;
        self.pos += 8;
        Ok(u64::from_le_bytes(b.try_into().unwrap()))
    }

    /// ModRM (and SIB, displacement): `(reg, rm)`. The RIP-relative
    /// displacement is resolved once the instruction's end is known, by
    /// `fix_rip`.
    fn modrm(&mut self, rex: u8) -> Result<(u8, Rm, bool), String> {
        let m = self.byte()?;
        let (md, reg, rm) = (m >> 6, ((m >> 3) & 7) | ((rex & 4) << 1), m & 7);
        if md == 3 {
            return Ok((reg, Rm::Reg(rm | ((rex & 1) << 3)), false));
        }
        let base = if rm == 4 {
            // Only `[base + disp]` through a SIB byte: no index (index 100
            // with REX.X clear; with REX.X set it selects r12), no scale,
            // and a base register. Anything else would give an effective
            // address the operand does not model.
            let sib = self.byte()?;
            if sib & 0xf8 != 0x20 || rex & 2 != 0 {
                return Err(format!("unsupported SIB {sib:#04x} (REX {rex:#04x}): an indexed operand"));
            }
            if sib & 7 != 4 {
                return Err(format!("unsupported SIB base {sib:#04x}"));
            }
            4 | ((rex & 1) << 3)
        } else if rm == 5 && md == 0 {
            let disp = self.i32()?;
            return Ok((reg, Rm::Rip(disp as isize as usize), true));
        } else {
            rm | ((rex & 1) << 3)
        };
        let disp = match md {
            0 => 0,
            1 => i32::from(self.byte()? as i8),
            _ => self.i32()?,
        };
        Ok((reg, Rm::Mem(base, disp), false))
    }
}

fn fix_rip(rm: Rm, rip: bool, end: usize) -> Rm {
    match rm {
        Rm::Rip(disp) if rip => Rm::Rip(end.wrapping_add(disp)),
        other => other,
    }
}

/// Decode the instruction at `pos`; returns it and the next offset.
fn decode(code: &[u8], pos: usize) -> Result<(Insn, usize), String> {
    let mut d = Decoder { code, pos };
    let mut b = d.byte()?;
    let mut rex = 0;
    if (0x40..=0x4f).contains(&b) {
        rex = b;
        b = d.byte()?;
    }
    let w = rex & 8 != 0;
    let insn = match b {
        0x89 | 0x8b | 0x01 | 0x03 | 0x09 | 0x0b | 0x21 | 0x23 | 0x29 | 0x2b | 0x31 | 0x33 | 0x39 | 0x3b | 0x85 => {
            let (reg, rm, rip) = d.modrm(rex)?;
            let rm = fix_rip(rm, rip, d.pos);
            let (to_rm, op) = match b {
                0x89 => (true, None),
                0x8b => (false, None),
                0x85 => {
                    let i = Insn::Test { w, a: rm, b: Rm::Reg(reg) };
                    return Ok((i, d.pos));
                }
                _ => (b & 2 == 0, Some(b >> 3)),
            };
            let (dst, src) = if to_rm { (rm, Rm::Reg(reg)) } else { (Rm::Reg(reg), rm) };
            match op {
                None => Insn::Mov { w, dst, src },
                Some(op) => Insn::Alu { w, op, dst, src },
            }
        }
        0x81 | 0x83 => {
            let (op, rm, rip) = d.modrm(rex)?;
            let imm = if b == 0x81 { i64::from(d.i32()?) } else { i64::from(d.byte()? as i8) };
            Insn::AluImm { w, op: op & 7, dst: fix_rip(rm, rip, d.pos), imm }
        }
        0xc7 => {
            let (op, rm, rip) = d.modrm(rex)?;
            if op & 7 != 0 {
                return Err("c7 with a nonzero /r".into());
            }
            let imm = d.i32()?;
            let imm = if w { imm as i64 as u64 } else { u64::from(imm as u32) };
            Insn::MovImm { w, dst: fix_rip(rm, rip, d.pos), imm }
        }
        0xb8..=0xbf => {
            let r = (b - 0xb8) | ((rex & 1) << 3);
            let imm = if w { d.u64()? } else { u64::from(d.i32()? as u32) };
            Insn::MovImm { w: true, dst: Rm::Reg(r), imm }
        }
        0x98 if w => Insn::Cdqe,
        0xd3 | 0xc1 | 0xd1 => {
            let (op, rm, _) = d.modrm(rex)?;
            let count = match b {
                0xd3 => None,
                0xd1 => Some(1),
                _ => Some(d.byte()?),
            };
            Insn::Shift { w, op: op & 7, dst: rm, count }
        }
        0x0f => {
            let b2 = d.byte()?;
            match b2 {
                0xaf => {
                    let (reg, rm, rip) = d.modrm(rex)?;
                    Insn::Imul { w, dst: reg, src: fix_rip(rm, rip, d.pos) }
                }
                0x80..=0x8f => {
                    let rel = d.i32()?;
                    Insn::Jcc { cc: b2 & 0xf, target: (d.pos as i64 + i64::from(rel)) as usize }
                }
                0x90..=0x9f => {
                    let (_, rm, _) = d.modrm(rex)?;
                    Insn::Setcc { cc: b2 & 0xf, dst: rm }
                }
                0xb6 => {
                    let (reg, rm, _) = d.modrm(rex)?;
                    Insn::Movzx8 { dst: reg, src: rm }
                }
                _ => return Err(format!("unsupported opcode 0f {b2:02x}")),
            }
        }
        0x70..=0x7f => {
            let rel = i64::from(d.byte()? as i8);
            Insn::Jcc { cc: b & 0xf, target: (d.pos as i64 + rel) as usize }
        }
        0xe9 => {
            let rel = d.i32()?;
            Insn::Jmp { target: (d.pos as i64 + i64::from(rel)) as usize }
        }
        0xeb => {
            let rel = i64::from(d.byte()? as i8);
            Insn::Jmp { target: (d.pos as i64 + rel) as usize }
        }
        0xff => {
            let (op, rm, _) = d.modrm(rex)?;
            match (op & 7, rm) {
                (4, Rm::Reg(r)) => Insn::JmpReg(r),
                _ => return Err("unsupported ff form".into()),
            }
        }
        0xc3 => Insn::Ret,
        _ => return Err(format!("unsupported opcode {b:02x}")),
    };
    Ok((insn, d.pos))
}

const RAX: u8 = 0;
const RCX: u8 = 1;
const RSP: u8 = 4;
const RSI: u8 = 6;
const RDI: u8 = 7;

/// Flags as the operands of the last `cmp` (`a - b`) or `test` (`a & b`).
/// A 32-bit `cmp` stores its operands sign-extended to 64 bits: that keeps
/// equality, signed order, and unsigned order of the 32-bit values, so every
/// condition can compare the 64-bit operands.
#[derive(Clone)]
enum Flags<V> {
    None,
    Cmp(V, V),
    Test(V, V),
}

struct Machine<B: Bv> {
    regs: Vec<Val<B::V>>,
    stack: BTreeMap<i64, Val<B::V>>,
    cpu: BTreeMap<i64, B::V>,
    flags: Flags<B::V>,
    /// The 0/1 value the last `setcc al` wrote, while `rax` is otherwise
    /// unchanged: `movzx eax, al` then gives exactly this value, written as
    /// the same term the IR uses for a comparison result.
    al_bit: Option<B::V>,
    path: Vec<B::B>,
}

impl<B: Bv> Clone for Machine<B> {
    fn clone(&self) -> Self {
        Self {
            regs: self.regs.clone(),
            stack: self.stack.clone(),
            cpu: self.cpu.clone(),
            flags: self.flags.clone(),
            al_bit: self.al_bit.clone(),
            path: self.path.clone(),
        }
    }
}

/// How a path leaves the block.
pub enum Exit<B: Bv> {
    /// `ret` with `rax`.
    Return(B::V),
    /// `jmp` through the link-pool word at this code offset.
    Link(usize),
}

/// The state at the end of one path.
pub struct PathEnd<B: Bv> {
    /// The conditions the path took.
    pub path: Vec<B::B>,
    pub exit: Exit<B>,
    /// The final `Cpu64` fields the code wrote, by byte offset.
    pub cpu_writes: BTreeMap<i64, B::V>,
    /// Problems independent of the values (wrong stack pointer, clobbered
    /// arguments, writes to unexpected fields).
    pub problems: Vec<String>,
}

fn off(field: usize) -> i64 {
    field as i64
}

/// Byte offsets of the `Cpu64` fields the code may read or write.
pub struct CpuLayout {
    pub xregs: i64,
    pub pc: i64,
    pub instret: i64,
    pub budget: i64,
}

impl CpuLayout {
    #[must_use]
    pub fn new() -> Self {
        Self {
            xregs: off(core::mem::offset_of!(Cpu64, xregs)),
            pc: off(core::mem::offset_of!(Cpu64, pc)),
            instret: off(core::mem::offset_of!(Cpu64, instret)),
            budget: off(core::mem::offset_of!(Cpu64, jit_link_budget)),
        }
    }
}

impl Default for CpuLayout {
    fn default() -> Self {
        Self::new()
    }
}

/// Execute `code` from offset 0 on every path. `x` are the guest registers
/// at entry (`cpu.xregs`), `instret` and `budget` the initial counters.
///
/// # Errors
///
/// An instruction outside the decoded subset, an unsupported operand, or
/// more than 10,000 steps.
pub fn run<B: Bv>(b: &mut B, code: &[u8], x: &[B::V], instret: &B::V, budget: &B::V) -> Result<Vec<PathEnd<B>>, String> {
    let layout = CpuLayout::new();
    let mut cpu = BTreeMap::new();
    for (r, v) in x.iter().enumerate() {
        cpu.insert(layout.xregs + 8 * r as i64, v.clone());
    }
    cpu.insert(layout.instret, instret.clone());
    cpu.insert(layout.budget, budget.clone());
    let mut regs: Vec<Val<B::V>> = (0..16).map(|r| Val::Data(b.konst(0xdead_0000 + r))).collect();
    regs[RDI as usize] = Val::Cpu(0);
    regs[RSI as usize] = Val::Mem;
    regs[RSP as usize] = Val::Stack(0);
    let start = Machine::<B> { regs, stack: BTreeMap::new(), cpu, flags: Flags::None, al_bit: None, path: Vec::new() };

    let mut ends = Vec::new();
    let mut work = vec![(0usize, start)];
    let mut steps = 0;
    while let Some((mut ip, mut m)) = work.pop() {
        loop {
            steps += 1;
            if steps > 10_000 {
                return Err("too many steps".into());
            }
            let (insn, next) = decode(code, ip).map_err(|e| format!("at {ip:#x}: {e}"))?;
            match insn {
                Insn::Ret | Insn::JmpReg(_) => {
                    let exit = match insn {
                        Insn::Ret => match &m.regs[RAX as usize] {
                            Val::Data(v) => Exit::Return(v.clone()),
                            other => return Err(format!("ret with rax = {other:?}")),
                        },
                        Insn::JmpReg(r) => match m.regs[r as usize] {
                            Val::Pool(p) => Exit::Link(p),
                            ref other => return Err(format!("jmp through {other:?}")),
                        },
                        _ => unreachable!(),
                    };
                    let mut problems = Vec::new();
                    // A `ret` pops the return address, so the stack must be
                    // back at its entry value.
                    if !matches!(m.regs[RSP as usize], Val::Stack(0)) {
                        problems.push("stack pointer not restored".to_string());
                    }
                    if matches!(exit, Exit::Link(_)) {
                        if !matches!(m.regs[RDI as usize], Val::Cpu(0)) {
                            problems.push("cpu argument not restored for the linked block".to_string());
                        }
                        if !matches!(m.regs[RSI as usize], Val::Mem) {
                            problems.push("memory argument not restored for the linked block".to_string());
                        }
                    }
                    // Reads outside these fields fail in `read`, so any
                    // other offset here is a write.
                    let mut writes = BTreeMap::new();
                    for (&o, v) in &m.cpu {
                        let allowed = (o >= layout.xregs && o < layout.xregs + 256 && (o - layout.xregs) % 8 == 0)
                            || o == layout.pc
                            || o == layout.instret
                            || o == layout.budget;
                        if !allowed {
                            problems.push(format!("write to Cpu64 offset {o}"));
                        }
                        writes.insert(o, v.clone());
                    }
                    ends.push(PathEnd { path: m.path.clone(), exit, cpu_writes: writes, problems });
                    break;
                }
                Insn::Jmp { target } => {
                    ip = target;
                    continue;
                }
                Insn::Jcc { cc, target } => {
                    let c = cond(b, &m.flags, cc)?;
                    let nc = b.not(&c);
                    let mut taken = m.clone();
                    taken.path.push(c);
                    work.push((target, taken));
                    m.path.push(nc);
                    ip = next;
                    continue;
                }
                _ => step(b, &mut m, insn, &layout)?,
            }
            ip = next;
        }
    }
    Ok(ends)
}

fn cond<B: Bv>(b: &mut B, f: &Flags<B::V>, cc: u8) -> Result<B::B, String> {
    let (base, negate) = (cc & !1, cc & 1 == 1);
    let c = match (f, base) {
        (Flags::Cmp(x, y), 0x4) => b.eq(x, y),
        (Flags::Cmp(x, y), 0x2) => b.ult(x, y),
        (Flags::Cmp(x, y), 0xc) => b.slt(x, y),
        (Flags::Test(x, y), 0x4) => {
            let a = b.and(x, y);
            let z = b.konst(0);
            b.eq(&a, &z)
        }
        _ => return Err(format!("condition {cc:#x} after unsupported flags")),
    };
    Ok(if negate { b.not(&c) } else { c })
}

/// The frame offset of a stack access `[stack + s + disp]` of `width`
/// bytes. It must be an aligned 64-bit access inside the frame the code
/// allocated: from the current stack pointer up to, but not including, the
/// return address at offset 0. Slots are modeled by offset, so alignment
/// keeps them from overlapping. Anything else (the caller's frame, below
/// the stack pointer, a partial or misaligned slot) is an error.
fn stack_slot<B: Bv>(m: &Machine<B>, s: i64, disp: i32, width: u32) -> Result<i64, String> {
    let o = s + i64::from(disp);
    let Val::Stack(sp) = m.regs[RSP as usize] else { return Err("rsp is not the stack pointer".into()) };
    if width != 8 {
        return Err(format!("{width}-byte stack access at frame offset {o}"));
    }
    if o % 8 != 0 {
        return Err(format!("misaligned stack access at frame offset {o}"));
    }
    if o < sp || o + i64::from(width) > 0 {
        return Err(format!("stack access at frame offset {o} outside the frame [{sp}, 0)"));
    }
    Ok(o)
}

/// Read `width` bytes from `rm`.
fn read<B: Bv>(_b: &mut B, m: &Machine<B>, rm: Rm, width: u32, _layout: &CpuLayout) -> Result<Val<B::V>, String> {
    Ok(match rm {
        Rm::Reg(r) => m.regs[r as usize].clone(),
        Rm::Mem(base, disp) => match &m.regs[base as usize] {
            Val::Stack(s) => {
                let o = stack_slot(m, *s, disp, width)?;
                m.stack.get(&o).cloned().ok_or_else(|| format!("read of unwritten stack slot {o}"))?
            }
            Val::Cpu(c) => {
                let o = c + i64::from(disp);
                if width != 8 {
                    return Err(format!("{width}-byte access to Cpu64 offset {o}"));
                }
                Val::Data(m.cpu.get(&o).cloned().ok_or_else(|| format!("read of Cpu64 offset {o}"))?)
            }
            other => return Err(format!("load through {other:?}")),
        },
        Rm::Rip(p) => Val::Pool(p),
    })
}

/// Write `width` bytes to `rm`.
fn write<B: Bv>(m: &mut Machine<B>, rm: Rm, width: u32, v: Val<B::V>) -> Result<(), String> {
    match rm {
        Rm::Reg(r) => set_reg(m, r, v),
        Rm::Mem(base, disp) => match m.regs[base as usize].clone() {
            Val::Stack(s) => {
                let o = stack_slot(m, s, disp, width)?;
                m.stack.insert(o, v);
            }
            Val::Cpu(c) => match v {
                Val::Data(d) if width == 8 => {
                    m.cpu.insert(c + i64::from(disp), d);
                }
                Val::Data(_) => return Err(format!("{width}-byte store to Cpu64 offset {}", c + i64::from(disp))),
                other => return Err(format!("store of {other:?} into Cpu64")),
            },
            other => return Err(format!("store through {other:?}")),
        },
        Rm::Rip(_) => return Err("store to code".into()),
    }
    Ok(())
}

fn set_reg<B: Bv>(m: &mut Machine<B>, r: u8, v: Val<B::V>) {
    if r == RAX {
        m.al_bit = None;
    }
    m.regs[r as usize] = v;
}

fn data<V: Clone + std::fmt::Debug>(v: Val<V>) -> Result<V, String> {
    match v {
        Val::Data(d) => Ok(d),
        other => Err(format!("arithmetic on {other:?}")),
    }
}

fn step<B: Bv>(b: &mut B, m: &mut Machine<B>, insn: Insn, layout: &CpuLayout) -> Result<(), String>
where
    B::V: std::fmt::Debug,
{
    match insn {
        Insn::Mov { w, dst, src } => {
            let width = if w { 8 } else { 4 };
            let v = read(b, m, src, width, layout)?;
            let v = if w { v } else { Val::Data({ let d = data(v)?; b.zext(&d, 32) }) };
            write(m, dst, width, v)?;
        }
        Insn::MovImm { w, dst, imm } => {
            let k = b.konst(imm);
            write(m, dst, if w { 8 } else { 4 }, Val::Data(k))?;
        }
        Insn::Alu { w, op, dst, src } => {
            let rhs = data(read(b, m, src, if w { 8 } else { 4 }, layout)?)?;
            alu(b, m, w, op, dst, rhs, layout)?;
        }
        Insn::AluImm { w, op, dst, imm } => {
            // The frame: `sub rsp, n` / `add rsp, n`.
            if dst == Rm::Reg(RSP) {
                // A 32-bit operation on esp clears the upper half of rsp,
                // which the frame model does not represent.
                if !w {
                    return Err("32-bit stack pointer arithmetic".into());
                }
                let Val::Stack(sp) = m.regs[RSP as usize] else { return Err("rsp is not the stack pointer".into()) };
                m.regs[RSP as usize] = Val::Stack(match op {
                    0 => sp + imm,
                    5 => sp - imm,
                    _ => return Err("unsupported stack pointer arithmetic".into()),
                });
                return Ok(());
            }
            let rhs = b.konst(imm as u64);
            alu(b, m, w, op, dst, rhs, layout)?;
        }
        Insn::Test { w, a, b: rb } => {
            let width = if w { 8 } else { 4 };
            let x = data(read(b, m, a, width, layout)?)?;
            let y = data(read(b, m, rb, width, layout)?)?;
            let (x, y) = if w { (x, y) } else { (b.zext(&x, 32), b.zext(&y, 32)) };
            m.flags = Flags::Test(x, y);
        }
        Insn::Imul { w, dst, src } => {
            let x = data(m.regs[dst as usize].clone())?;
            let y = data(read(b, m, src, if w { 8 } else { 4 }, layout)?)?;
            let r = b.mul(&x, &y);
            let r = if w { r } else { b.zext(&r, 32) };
            m.flags = Flags::None;
            set_reg(m, dst, Val::Data(r));
        }
        Insn::Shift { w, op, dst, count } => {
            let x = data(read(b, m, dst, if w { 8 } else { 4 }, layout)?)?;
            let bits = if w { 6 } else { 5 };
            let n = match count {
                Some(c) => b.konst(u64::from(c) & ((1 << bits) - 1)),
                None => {
                    let c = data(m.regs[RCX as usize].clone())?;
                    let mask = b.konst((1 << bits) - 1);
                    b.and(&c, &mask)
                }
            };
            let r = match (op, w) {
                (4, true) => b.shl(&x, &n),
                (5, true) => b.lshr(&x, &n),
                (7, true) => b.ashr(&x, &n),
                (4, false) => {
                    let t = b.shl(&x, &n);
                    b.zext(&t, 32)
                }
                (5, false) => {
                    let x = b.zext(&x, 32);
                    b.lshr(&x, &n)
                }
                (7, false) => {
                    let x = b.sext(&x, 32);
                    let t = b.ashr(&x, &n);
                    b.zext(&t, 32)
                }
                _ => return Err(format!("unsupported shift /{op}")),
            };
            m.flags = Flags::None;
            write(m, dst, if w { 8 } else { 4 }, Val::Data(r))?;
        }
        Insn::Cdqe => {
            let x = data(m.regs[RAX as usize].clone())?;
            set_reg(m, RAX, Val::Data(b.sext(&x, 32)));
        }
        Insn::Setcc { cc, dst } => {
            let Rm::Reg(r) = dst else { return Err("setcc to memory".into()) };
            if r != RAX {
                return Err("setcc to a register other than al".into());
            }
            let c = cond(b, &m.flags, cc)?;
            let (one, zero) = (b.konst(1), b.konst(0));
            let bit = b.ite(&c, &one, &zero);
            let old = data(m.regs[RAX as usize].clone())?;
            let high = b.konst(!0xff);
            let kept = b.and(&old, &high);
            set_reg(m, RAX, Val::Data(b.or(&kept, &bit)));
            m.al_bit = Some(bit);
        }
        Insn::Movzx8 { dst, src } => {
            let v = match (src, &m.al_bit) {
                (Rm::Reg(RAX), Some(bit)) => bit.clone(),
                _ => {
                    let x = data(read(b, m, src, 1, layout)?)?;
                    b.zext(&x, 8)
                }
            };
            set_reg(m, dst, Val::Data(v));
        }
        Insn::Jcc { .. } | Insn::Jmp { .. } | Insn::JmpReg(_) | Insn::Ret => unreachable!(),
    }
    Ok(())
}

/// `dst = dst op rhs`, or for `cmp` (`/7`) just the flags.
fn alu<B: Bv>(b: &mut B, m: &mut Machine<B>, w: bool, op: u8, dst: Rm, rhs: B::V, layout: &CpuLayout) -> Result<(), String>
where
    B::V: std::fmt::Debug,
{
    let width = if w { 8 } else { 4 };
    let lhs = data(read(b, m, dst, width, layout)?)?;
    if op == 7 {
        // Sign extension, not zero extension: a signed condition on a
        // 32-bit compare (`cmp eax, 0; setl` with eax = -1) must see the
        // sign of the 32-bit value. See `Flags`.
        let (l, r) = if w { (lhs, rhs) } else { (b.sext(&lhs, 32), b.sext(&rhs, 32)) };
        m.flags = Flags::Cmp(l, r);
        return Ok(());
    }
    let r = match op {
        0 => b.add(&lhs, &rhs),
        1 => b.or(&lhs, &rhs),
        4 => b.and(&lhs, &rhs),
        5 => b.sub(&lhs, &rhs),
        6 => b.xor(&lhs, &rhs),
        _ => return Err(format!("unsupported ALU op /{op}")),
    };
    let r = if w { r } else { b.zext(&r, 32) };
    m.flags = Flags::None;
    write(m, dst, width, Val::Data(r))
}

/// The conditions under which one path of the native code has the IR
/// block's effect `ir` (see the module documentation). `count` is the
/// block's instruction count; `sites` maps link-pool offsets to target PCs;
/// `stop_next_block` is the runtime's code for returning between blocks.
pub fn path_agrees<B: Bv>(
    b: &mut B,
    end: &PathEnd<B>,
    ir: &Outcome<B>,
    count: u32,
    sites: &BTreeMap<usize, u64>,
    stop_next_block: u64,
    instret: &B::V,
    budget: &B::V,
) -> Result<Vec<B::B>, String> {
    if let Some(p) = end.problems.first() {
        return Err(p.clone());
    }
    let layout = CpuLayout::new();
    let mut conds = Vec::new();
    for r in 1..32 {
        let v = end.cpu_writes.get(&(layout.xregs + 8 * r)).ok_or("missing xreg")?;
        conds.push(b.eq(v, &ir.state.x[r as usize]));
    }
    let pc = end.cpu_writes.get(&layout.pc).ok_or("cpu.pc not written")?;
    conds.push(b.eq(pc, &ir.next_pc));
    let k = b.konst(u64::from(count));
    let expected = b.add(instret, &k);
    conds.push(b.eq(&end.cpu_writes[&layout.instret], &expected));
    let final_budget = &end.cpu_writes[&layout.budget];
    let zero = b.konst(0);
    let one = b.konst(1);
    match end.exit {
        Exit::Link(p) => {
            let target = *sites.get(&p).ok_or("jump through an unknown pool word")?;
            let t = b.konst(target);
            conds.push(b.eq(&t, &ir.next_pc));
            // Only while the budget allows: it was at least 2, and drops by one.
            let after = b.sub(budget, &one);
            conds.push(b.eq(final_budget, &after));
            let z = b.eq(&after, &zero);
            conds.push(b.not(&z));
            let z0 = b.eq(budget, &zero);
            conds.push(b.not(&z0));
        }
        Exit::Return(ref code) => {
            // Back to the runtime when the budget is exhausted: it was 0
            // (left as is) or 1 (decremented to 0).
            let s = b.konst(stop_next_block);
            conds.push(b.eq(code, &s));
            conds.push(b.eq(final_budget, &zero));
            let was0 = b.eq(budget, &zero);
            let was1 = b.eq(budget, &one);
            conds.push(b.or_b(&was0, &was1));
        }
    }
    Ok(conds)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bv::Concrete;
    use crate::random::{Rng, random_block};
    use crate::{Candidate, stages};
    use risky_jit::{BackendKind, ExecMem, STOP_NEXT_BLOCK};

    /// Indexed memory operands are outside the modeled subset. In particular
    /// SIB `0x24` with REX.X set is `[rsp + r12 + disp]`, not `[rsp + disp]`.
    #[test]
    fn indexed_memory_operands_are_rejected() {
        // mov rax, [rsp + 8]
        assert!(decode(&[0x48, 0x8b, 0x44, 0x24, 0x08], 0).is_ok());
        // mov rax, [rsp + r12 + 8] (REX.W | REX.X)
        let err = decode(&[0x4a, 0x8b, 0x44, 0x24, 0x08], 0).expect_err("rejected");
        assert!(err.contains("indexed"), "{err}");
        // mov rax, [rsp + rcx*2 + 8]
        assert!(decode(&[0x48, 0x8b, 0x44, 0x4c, 0x08], 0).is_err());
        // A scale with no index is also outside the subset.
        assert!(decode(&[0x48, 0x8b, 0x44, 0x64, 0x08], 0).is_err());
    }

    /// Conditions after a 32-bit `cmp` follow the 32-bit values: signed
    /// ones see the sign bit (bit 31), unsigned ones ignore it.
    #[test]
    fn conditions_after_a_32_bit_cmp_use_32_bit_order() {
        const SETL: u8 = 0x9c;
        const SETB: u8 = 0x92;
        const SETE: u8 = 0x94;
        let cases: [(u32, i8, u8, u64); 8] = [
            (u32::MAX, 0, SETL, 1), // -1 < 0
            (u32::MAX, 0, SETB, 0), // 0xffff_ffff < 0 unsigned is false
            (1, -1, SETL, 0),
            (1, -1, SETB, 1), // 1 < 0xffff_ffff unsigned
            (0x8000_0000, 1, SETL, 1),
            (0x7fff_ffff, -1, SETL, 0),
            (5, 5, SETE, 1),
            (u32::MAX, -1, SETE, 1),
        ];
        let x = vec![0u64; 32];
        for (eax, imm, cc, want) in cases {
            let mut code = vec![0xb8]; // mov eax, imm32
            code.extend_from_slice(&eax.to_le_bytes());
            code.extend_from_slice(&[0x83, 0xf8, imm as u8]); // cmp eax, imm8
            code.extend_from_slice(&[0x0f, cc, 0xc0]); // setcc al
            code.extend_from_slice(&[0x0f, 0xb6, 0xc0]); // movzx eax, al
            code.push(0xc3); // ret
            let ends = run(&mut Concrete, &code, &x, &0, &0).unwrap();
            assert_eq!(ends.len(), 1);
            let Exit::Return(got) = ends[0].exit else { panic!("not a return") };
            assert_eq!(got, want, "eax {eax:#x}, imm {imm}, cc {cc:#x}");
        }
    }

    /// A store outside the allocated frame is rejected even when the
    /// guest-visible state would be right: here `sub rsp, -120` (the short
    /// form's sign extension, a bug the emitter once had) moves the stack
    /// pointer up, so the slot store lands in the caller's frame.
    #[test]
    fn stores_outside_the_frame_are_rejected() {
        let code = [
            0x48, 0x83, 0xec, 0x88, // sub rsp, -120
            0x48, 0x89, 0x44, 0x24, 0x18, // mov [rsp + 24], rax
            0x48, 0x83, 0xc4, 0x88, // add rsp, -120
            0xc3, // ret
        ];
        let x = vec![0u64; 32];
        let err = run(&mut Concrete, &code, &x, &0, &0).err().expect("rejected");
        assert!(err.contains("outside the frame"), "{err}");

        // A 32-bit adjustment of esp, and a misaligned slot, are rejected.
        let esp = [
            0x83, 0xec, 0x28, // sub esp, 40
            0xc3,
        ];
        assert!(run(&mut Concrete, &esp, &x, &0, &0).err().expect("rejected").contains("32-bit stack pointer"));
        let misaligned = [
            0x48, 0x83, 0xec, 0x28, // sub rsp, 40
            0x48, 0x89, 0x44, 0x24, 0x14, // mov [rsp + 20], rax
            0x48, 0x83, 0xc4, 0x28, // add rsp, 40
            0xc3,
        ];
        assert!(run(&mut Concrete, &misaligned, &x, &0, &0).err().expect("rejected").contains("misaligned"));

        let ok = [
            0x48, 0x83, 0xec, 0x28, // sub rsp, 40
            0x48, 0x89, 0x44, 0x24, 0x18, // mov [rsp + 24], rax
            0x48, 0x83, 0xc4, 0x28, // add rsp, 40
            0xc3, // ret
        ];
        assert!(run(&mut Concrete, &ok, &x, &0, &0).is_ok(), "a store inside the frame is accepted");
    }

    /// The decoder and the symbolic execution agree with the processor:
    /// running the emitted code natively gives the effect of the path whose
    /// conditions hold.
    #[test]
    fn symbolic_execution_matches_the_processor() {
        let mut rng = Rng::new(0xc0de);
        let mut compiled_blocks = 0;
        for _ in 0..20_000 {
            let c = Candidate::from_block(&random_block(&mut rng));
            let Some(st) = stages(&c) else { continue };
            let Some(compiled) = risky_jit::x86_64::compile_ir_for(&st[2].1, BackendKind::ContigArena) else { continue };
            compiled_blocks += 1;
            let mut exec = ExecMem::alloc(compiled.bytes.len()).unwrap();
            exec.write(&compiled.bytes);
            exec.finalize();
            // SAFETY: IR-path code reads and writes only `*cpu` (it never
            // touches guest memory), and its link-pool words hold
            // `jit_exit_to_runtime`, which returns at once.
            let f: extern "C" fn(*mut Cpu64, *mut u8) -> u64 = unsafe { exec.as_fn() };
            for _ in 0..4 {
                let mut cpu = Cpu64::new();
                let x: Vec<u64> = (0..32).map(|r| if r == 0 { 0 } else { rng.value() }).collect();
                for r in 1..32 {
                    cpu.set_x(r as u8, x[r]);
                }
                cpu.instret = rng.next_u64();
                cpu.jit_link_budget = [0, 1, 2, 5][rng.below(4) as usize];
                let (instret, budget) = (cpu.instret, cpu.jit_link_budget as u64);
                let ret = f(&raw mut cpu, std::ptr::null_mut());

                let ends = run(&mut Concrete, &compiled.bytes, &x, &instret, &budget).unwrap();
                let taken: Vec<_> = ends.iter().filter(|e| e.path.iter().all(|&ok| ok)).collect();
                assert_eq!(taken.len(), 1, "exactly one path holds");
                let end = taken[0];
                let l = CpuLayout::new();
                for r in 1..32 {
                    assert_eq!(end.cpu_writes[&(l.xregs + 8 * r)], cpu.x(r as u8), "x{r}");
                }
                assert_eq!(end.cpu_writes[&l.pc], cpu.pc);
                assert_eq!(end.cpu_writes[&l.instret], cpu.instret);
                assert_eq!(end.cpu_writes[&l.budget], cpu.jit_link_budget as u64);
                match end.exit {
                    Exit::Return(code) => assert_eq!(code, ret),
                    // The pool word holds `jit_exit_to_runtime`.
                    Exit::Link(_) => assert_eq!(ret, STOP_NEXT_BLOCK),
                }
            }
        }
        assert!(compiled_blocks > 1000, "only {compiled_blocks} blocks compiled");
    }
}
