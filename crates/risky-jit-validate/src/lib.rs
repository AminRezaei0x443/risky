//! Translation validation of the JIT's IR path.
//!
//! For a guest basic block, the JIT's IR path lowers the body and
//! terminator to an IR block (`risky_jit::lower::lower_to_ir`), then runs
//! common-subexpression elimination with store-to-load forwarding
//! (`risky_jit::cse::run`) and dead-code elimination (`risky_jit::dce::run`).
//! This crate checks with Z3, block by block, that each of the three IR
//! blocks has the guest block's effect on every input: the same integer
//! registers, memory, and next PC, and the same memory accesses (by
//! instruction, width, and address) except for loads that store-to-load
//! forwarding removed, each of which must read what the store before it
//! wrote.
//!
//! The guest semantics ([`guest`]) and the IR semantics ([`ir`]) are
//! written once over [`bv::Bv`] and run either on concrete values or as
//! SMT-LIB terms. The tests compare the concrete guest semantics with
//! Risky's interpreter, and the concrete IR semantics of every stage with
//! the guest semantics, on random blocks.
//!
//! Blocks come from [`random::random_block`] and from the executable
//! segments of RISC-V ELF files ([`elf_blocks`]). For ELF blocks the guest
//! semantics use the instructions decoded from the raw bytes, while
//! lowering gets the predecoded (possibly fused) instructions, as in the
//! JIT, so predecode's macro-op fusion is checked too.
//!
//! See `tools/jit-validation/README.md`.

// The semantics are tables over instruction variants and register numbers:
// glob imports of the variants and index loops over registers read best.
#![allow(clippy::enum_glob_use, clippy::needless_range_loop, clippy::single_match_else, clippy::too_many_arguments)]

pub mod bv;
pub mod guest;
pub mod ir;
pub mod random;
#[cfg(target_arch = "x86_64")]
pub mod x86;

use bv::{Bv, Smt};
use guest::{Access, Outcome, State};
use random::GuestBlock;
use risky_core::{Instr, Predecoded, PredecodedRegion, decode};
use risky_jit::ir::Block;
use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Write as _};
use std::process::{Command, Stdio};

/// A block to validate: the guest instructions that define its meaning,
/// and the (predecoded) instructions the JIT lowers.
#[derive(Clone, Debug)]
pub struct Candidate {
    /// Guest instructions, unfused: `(pc, instr)` for the body.
    pub guest_body: Vec<(u64, Instr)>,
    /// The unfused terminator `(pc, instr, length)`.
    pub guest_term: (u64, Instr, u64),
    /// What the JIT lowers: body and terminator as predecoded.
    pub jit: GuestBlock,
}

impl Candidate {
    /// A block whose guest and JIT instructions are the same.
    #[must_use]
    pub fn from_block(b: &GuestBlock) -> Self {
        Self { guest_body: b.body.iter().map(|&(pc, i, _)| (pc, i)).collect(), guest_term: b.term, jit: b.clone() }
    }
}

/// The three IR blocks the JIT produces for a candidate: after lowering,
/// after CSE, and after DCE. `None` if lowering rejects the block.
#[must_use]
pub fn stages(c: &Candidate) -> Option<[(&'static str, Block); 3]> {
    let (term_pc, term_instr, term_len) = c.jit.term;
    let spec = risky_jit::lower::terminator_spec(term_instr, term_pc, term_len)?;
    let retired = |i: &Instr| if matches!(i, Instr::FusedAuipcAddi { .. } | Instr::FusedLuiAddi { .. }
        | Instr::FusedAuipcJalr { .. } | Instr::FusedZext32 { .. } | Instr::FusedSext32 { .. }) { 2 } else { 1 };
    let count = c.jit.body.iter().map(|(_, i, _)| retired(i)).sum::<u32>() + retired(&term_instr);
    let start = c.jit.body.first().map_or(term_pc, |b| b.0);
    let end = term_pc.wrapping_add(term_len);
    // `Block` is not `Clone`; lower once per stage.
    let lower = || risky_jit::lower::lower_to_ir(start, end, &c.jit.body, spec, count);
    let lowered = lower()?;
    let mut cse = lower()?;
    risky_jit::cse::run(&mut cse);
    let mut dce = lower()?;
    risky_jit::cse::run(&mut dce);
    risky_jit::dce::run(&mut dce);
    Some([("lowered", lowered), ("cse", cse), ("dce", dce)])
}

/// Conditions under which an IR outcome equals the guest outcome: equal
/// registers, memory, and next PC, and matching memory accesses. `Err` if
/// the accesses cannot match whatever the values (a structural mismatch).
pub fn agree<B: Bv>(
    b: &mut B,
    guest: &Outcome<B>,
    ir: &Outcome<B>,
    mem_eq: impl FnOnce(&mut B, &B::M, &B::M) -> B::B,
) -> Result<Vec<B::B>, String> {
    let mut conds = Vec::new();
    for r in 1..32 {
        conds.push(b.eq(&guest.state.x[r], &ir.state.x[r]));
    }
    conds.push(b.eq(&guest.next_pc, &ir.next_pc));
    conds.push(mem_eq(b, &guest.state.mem, &ir.state.mem));
    conds.extend(accesses_match(b, &guest.accesses, &ir.accesses)?);
    Ok(conds)
}

/// The IR's accesses must be the guest's, in order, except that a guest
/// load may be missing if the store before it (in guest order) has the
/// same width and address: store-to-load forwarding assumes such a load
/// cannot fault once the store succeeded.
fn accesses_match<B: Bv>(b: &mut B, g: &[Access<B::V>], i: &[Access<B::V>]) -> Result<Vec<B::B>, String> {
    let mut conds = Vec::new();
    let mut gi = 0;
    let mut last_store: Option<&Access<B::V>> = None;
    let skip = |b: &mut B, a: &Access<B::V>, last: Option<&Access<B::V>>, conds: &mut Vec<B::B>| {
        if a.store {
            return Err(format!("store at {:#x} is missing", a.pc));
        }
        match last {
            Some(s) if s.bytes == a.bytes => {
                conds.push(b.eq(&s.addr, &a.addr));
                Ok(())
            }
            _ => Err(format!("load at {:#x} is missing without a store of its width before it", a.pc)),
        }
    };
    for ia in i {
        loop {
            let Some(ga) = g.get(gi) else {
                return Err(format!("access at {:#x} has no guest counterpart", ia.pc));
            };
            gi += 1;
            if ga.pc == ia.pc && ga.store == ia.store && ga.bytes == ia.bytes {
                conds.push(b.eq(&ga.addr, &ia.addr));
                if ga.store {
                    last_store = Some(ga);
                }
                break;
            }
            skip(b, ga, last_store, &mut conds)?;
        }
    }
    for ga in &g[gi..] {
        skip(b, ga, last_store, &mut conds)?;
        if ga.store {
            last_store = Some(ga);
        }
    }
    Ok(conds)
}

/// The result of validating one candidate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Lowering rejected the block (the JIT compiles it another way).
    NotLowered,
    /// The guest semantics do not cover an instruction.
    Unsupported(String),
    /// A structural mismatch, found without the solver.
    Mismatch { stage: &'static str, reason: String },
    /// Every stage is equivalent to the guest block, and so is each of
    /// `native_paths` paths through the x86-64 code (0 if that backend
    /// does not compile the block, or on other hosts).
    Equivalent { native_paths: usize },
    /// Z3 found an input on which `stage` differs, or could not decide.
    Differs { stage: &'static str, answer: String },
}

/// SMT-LIB text for one candidate: `(push)`, the definitions, one
/// `(check-sat)` per stage (each asserting that the stage differs), and
/// `(pop)`. `Err` carries a verdict decided without the solver.
pub fn query(c: &Candidate) -> Result<(String, Vec<&'static str>), Verdict> {
    let Some(stages) = stages(c) else { return Err(Verdict::NotLowered) };
    let mut smt = Smt::new();
    let mut x = vec![smt.konst(0)];
    for r in 1..32 {
        x.push(smt.var(&format!("x{r}")));
    }
    let mem = smt.memory("m0");
    let init = State::<Smt> { x, mem };
    let guest = guest::block(&mut smt, init.clone(), &c.guest_body, c.guest_term)
        .map_err(|u| Verdict::Unsupported(format!("{:?}", u.0)))?;
    // (stage, path conditions, conditions for agreement)
    let mut checks: Vec<(&'static str, String, String)> = Vec::new();
    let mut last = None;
    for (name, blk) in &stages {
        let out = ir::block(&mut smt, init.clone(), blk).ok_or(Verdict::Unsupported("branch condition".into()))?;
        let conds = agree(&mut smt, &guest, &out, |s, a, b| s.mem_eq(a, b))
            .map_err(|reason| Verdict::Mismatch { stage: name, reason })?;
        checks.push((name, "true".into(), smt.all(&conds)));
        last = Some(out);
    }
    #[cfg(target_arch = "x86_64")]
    if let Some(out) = last {
        native_checks(&mut smt, &stages[2].1, &init, &out, &mut checks)?;
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = last;
    let mut text = String::from("(push)\n");
    text.push_str(smt.text());
    let mut names = Vec::new();
    for (name, path, chk) in checks {
        let _ = writeln!(text, "(push)\n(assert {path})\n(assert (not {chk}))\n(check-sat)\n(pop)");
        names.push(name);
    }
    text.push_str("(pop)\n");
    Ok((text, names))
}

/// Checks that the x86-64 code `compile_ir_for` emits for `blk` has the IR
/// block's effect `out` on every path (see [`x86`]). Nothing if the backend
/// does not compile the block.
#[cfg(target_arch = "x86_64")]
fn native_checks(
    smt: &mut Smt,
    blk: &Block,
    init: &State<Smt>,
    out: &Outcome<Smt>,
    checks: &mut Vec<(&'static str, String, String)>,
) -> Result<(), Verdict> {
    let Some(compiled) = risky_jit::x86_64::compile_ir_for(blk, risky_jit::BackendKind::ContigArena) else {
        return Ok(());
    };
    let instret = smt.var("instret0");
    let budget = smt.var("budget0");
    let ends = x86::run(smt, &compiled.bytes, &init.x, &instret, &budget)
        .map_err(|reason| Verdict::Mismatch { stage: "x86-64", reason })?;
    let sites: std::collections::BTreeMap<usize, u64> =
        compiled.link_sites.iter().map(|l| (l.pool_offset, l.target_pc)).collect();
    for end in &ends {
        let conds = x86::path_agrees(smt, end, out, blk.instr_count, &sites, risky_jit::STOP_NEXT_BLOCK, &instret, &budget)
            .map_err(|reason| Verdict::Mismatch { stage: "x86-64", reason })?;
        let path = smt.all(&end.path);
        let agree = smt.all(&conds);
        checks.push(("x86-64", path, agree));
    }
    Ok(())
}

/// Validate `candidates` with the Z3 binary `z3` (one process for all of
/// them) and return a verdict for each.
///
/// # Errors
///
/// If Z3 cannot be started or its output ends early.
pub fn validate(z3: &str, candidates: &[Candidate]) -> std::io::Result<Vec<Verdict>> {
    let mut verdicts: Vec<Option<Verdict>> = vec![None; candidates.len()];
    // A check that takes longer than a minute answers `unknown`, which
    // counts as a failure.
    let mut script = String::from("(set-logic QF_ABV)\n(set-option :timeout 60000)\n");
    let mut pending: Vec<(usize, Vec<&'static str>)> = Vec::new();
    for (k, c) in candidates.iter().enumerate() {
        match query(c) {
            Ok((text, names)) => {
                script.push_str(&text);
                pending.push((k, names));
            }
            Err(v) => verdicts[k] = Some(v),
        }
    }
    if !pending.is_empty() {
        let mut child = Command::new(z3)
            .args(["-in", "-smt2"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let mut stdin = child.stdin.take().expect("piped stdin");
        let writer = std::thread::spawn(move || stdin.write_all(script.as_bytes()));
        let mut lines = BufReader::new(child.stdout.take().expect("piped stdout")).lines();
        let slow = std::env::var("RISKY_JIT_VALIDATE_SLOW").ok().and_then(|v| v.parse::<f64>().ok());
        let mut last = std::time::Instant::now();
        for (k, names) in pending {
            let native_paths = names.iter().filter(|n| **n == "x86-64").count();
            let mut verdict = Verdict::Equivalent { native_paths };
            for name in names {
                let answer = lines.next().transpose()?.ok_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "z3 output ended early")
                })?;
                if let Some(limit) = slow {
                    let t = last.elapsed().as_secs_f64();
                    if t > limit {
                        eprintln!("slow ({t:.1}s, {name}): {:?}", candidates[k]);
                    }
                }
                last = std::time::Instant::now();
                if answer.trim() != "unsat" && matches!(verdict, Verdict::Equivalent { .. }) {
                    verdict = Verdict::Differs { stage: name, answer };
                }
            }
            verdicts[k] = Some(verdict);
        }
        writer.join().expect("writer thread")?;
        child.wait()?;
    }
    Ok(verdicts.into_iter().map(|v| v.expect("every candidate decided")).collect())
}

/// Every block the JIT's IR path could compile in the executable segments
/// of the ELF image `bytes`: from each instruction address, the
/// instructions up to the first terminator (at most 256), if they lower.
///
/// # Errors
///
/// If `bytes` is not a valid ELF file.
pub fn elf_blocks(bytes: &[u8]) -> Result<Vec<Candidate>, risky_elf::ElfError> {
    let elf = risky_elf::Elf64::parse(bytes)?;
    let mut out = Vec::new();
    for ph in elf.program_headers()? {
        // PT_LOAD with PF_X.
        if ph.p_type != 1 || ph.p_flags & 1 == 0 {
            continue;
        }
        let Some(code) = usize::try_from(ph.p_offset)
            .ok()
            .and_then(|o| bytes.get(o..o.checked_add(usize::try_from(ph.p_filesz).ok()?)?))
        else {
            continue;
        };
        let base = ph.p_vaddr;
        let mut pre = Predecoded::new();
        pre.push_region(PredecodedRegion::from_bytes(base, code));
        let raw = |pc: u64| -> Option<u32> {
            let o = usize::try_from(pc.checked_sub(base)?).ok()?;
            Some(u32::from_le_bytes(code.get(o..o + 4)?.try_into().ok()?))
        };
        let mut pc = base;
        while pc < base + code.len() as u64 {
            if let Some(c) = scan(&pre, &raw, pc) {
                out.push(c);
            }
            pc += 2;
        }
    }
    Ok(out)
}

fn scan(pre: &Predecoded, raw: &dyn Fn(u64) -> Option<u32>, start: u64) -> Option<Candidate> {
    let mut pc = start;
    let mut body = Vec::new();
    let mut guest_body = Vec::new();
    for _ in 0..256 {
        let slot = pre.slot(pc)?;
        let len = u64::from(slot.length);
        // The instructions as written: a fused pair is two 4-byte words.
        let unfused: Vec<(u64, Instr, u64)> = if len == 8 {
            vec![(pc, decode(raw(pc)?), 4), (pc + 4, decode(raw(pc + 4)?), 4)]
        } else {
            vec![(pc, slot.instr, len)]
        };
        if risky_jit::lower::terminator_spec(slot.instr, pc, len).is_some() {
            let (&term, before) = unfused.split_last()?;
            guest_body.extend(before.iter().map(|&(p, i, _)| (p, i)));
            return Some(Candidate {
                guest_body,
                guest_term: term,
                jit: GuestBlock { body, term: (pc, slot.instr, len) },
            });
        }
        if matches!(slot.instr, Instr::Illegal) {
            return None;
        }
        guest_body.extend(unfused.iter().map(|&(p, i, _)| (p, i)));
        body.push((pc, slot.instr, len));
        pc += len;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bv::{Concrete, Memory};
    use crate::random::{Rng, random_block};

    /// Every IR stage computes what the guest block computes, on random
    /// blocks and inputs (the concrete counterpart of the Z3 check).
    #[test]
    fn ir_stages_match_the_guest_on_random_inputs() {
        let mut rng = Rng::new(0x1234_5678);
        let mut lowered = 0;
        for _ in 0..20_000 {
            let blk = random_block(&mut rng);
            let c = Candidate::from_block(&blk);
            let Some(stages) = stages(&c) else { continue };
            lowered += 1;
            for _ in 0..4 {
                let x: Vec<u64> = (0..32).map(|r| if r == 0 { 0 } else { rng.value() }).collect();
                let init = State::<Concrete> { x, mem: Memory::new(rng.next_u64()) };
                let mut b = Concrete;
                let g = guest::block(&mut b, init.clone(), &c.guest_body, c.guest_term).unwrap();
                for (name, blk) in &stages {
                    let o = ir::block(&mut b, init.clone(), blk).unwrap();
                    let conds = agree(&mut b, &g, &o, |_, x, y| x == y)
                        .unwrap_or_else(|e| panic!("{name}: {e}\n{c:?}\n{blk:?}"));
                    assert!(conds.iter().all(|&ok| ok), "{name} differs\n{c:?}\n{blk:?}");
                }
            }
        }
        assert!(lowered > 15_000, "only {lowered} random blocks lowered");
    }
}

#[cfg(test)]
mod z3_tests {
    use super::*;
    use risky_core::Instr;

    fn z3() -> Option<String> {
        std::env::var("RISKY_Z3").ok()
    }

    /// `sw x5, 0(x10); lw x6, 0(x10); jal x0, 8`: CSE forwards the stored
    /// word to the load.
    fn forwarding_block() -> Candidate {
        let pc = 0x1_0000;
        Candidate::from_block(&GuestBlock {
            body: vec![
                (pc, Instr::Sw { rs1: 10, rs2: 5, imm: 0 }, 4),
                (pc + 4, Instr::Lw { rd: 6, rs1: 10, imm: 0 }, 4),
            ],
            term: (pc + 8, Instr::Jal { rd: 0, imm: 8 }, 4),
        })
    }

    #[test]
    fn z3_proves_store_to_load_forwarding() {
        let Some(z3) = z3() else { return };
        let v = validate(&z3, &[forwarding_block()]).unwrap();
        assert!(matches!(v[..], [Verdict::Equivalent { .. }]), "{v:?}");
    }
}
