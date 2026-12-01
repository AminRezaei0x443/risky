//! Experimental Cranelift trace and region tier.

use risky_core::{Cpu64, Instr, Predecoded, StepOutcome, step};
use risky_jit::ExecMem;
use risky_jit::ir::Cond;
use risky_jit::trace::{
    RecordedRegion, RecordedTrace, RegionBlock, RegionTerm, TRACE_EXIT_BRANCH, TRACE_EXIT_INDIRECT,
    TraceBlock, TraceTerm, body_supported, compile_region_with_memory_hoist, compile_trace,
    note_background_queued, note_background_ready, note_compiled, note_deoptimized, note_entry,
    note_installed, note_persistent_hit, note_persistent_write, note_record_and_compile_ns,
    note_record_attempt, note_record_failure,
};
use risky_memory::ContigArena;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Instant;

struct Installed {
    fnptr: usize,
    instrs_per_iteration: u64,
    low_value_streak: u32,
    _mem: ExecMem,
}

struct PreparedRegion {
    region: RecordedRegion,
    instrs_per_iteration: u64,
    memory_hoist: bool,
    cache_key: [u8; 32],
}

struct CompiledRegion {
    bytes: Vec<u8>,
    instrs_per_iteration: u64,
}

struct PendingCompile {
    receiver: Receiver<Option<CompiledRegion>>,
}

enum RegionFormation {
    Installed(Installed),
    Pending(PendingCompile),
    Rejected,
}

#[derive(Clone, Copy)]
enum RegionCompileMode {
    Synchronous,
    Background { cpu: Option<usize> },
}

#[derive(Clone, Copy)]
enum RegionMemoryMode {
    Checked,
    Hoisted,
}

const REGION_SAMPLE_SLOTS: usize = 256;

#[derive(Clone, Copy)]
struct SampleHead {
    pc: u64,
    count: u32,
}

pub(super) struct TraceEngine {
    enabled: bool,
    region_enabled: bool,
    region_record_iters: usize,
    region_sample_threshold: u32,
    region_min_instrs: u64,
    region_compile_mode: RegionCompileMode,
    region_cache_dir: Option<PathBuf>,
    region_memory_mode: RegionMemoryMode,
    threshold: u32,
    max_blocks: usize,
    max_record_instrs: u64,
    max_trace_iters: u64,
    deopt_after: u32,
    exact_fuel_tail: bool,
    hits: HashMap<u64, u32>,
    sampled_heads: [SampleHead; REGION_SAMPLE_SLOTS],
    last_edge_sequence: u64,
    installed_count: usize,
    cache: HashMap<u64, Option<Installed>>,
    pending: Option<(u64, PendingCompile)>,
    handoff_head: Option<u64>,
}

impl TraceEngine {
    pub(super) fn new() -> Self {
        let enabled = std::env::var_os("RISKY_TRACE").is_some();
        let region_enabled = std::env::var_os("RISKY_REGION").is_some();
        let region_record_iters = std::env::var("RISKY_REGION_RECORD_ITERS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(16);
        let region_sample_threshold = std::env::var("RISKY_REGION_SAMPLE_THRESHOLD")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(8);
        let region_min_instrs = std::env::var("RISKY_REGION_MIN_INSTRS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(128);
        let region_background = std::env::var_os("RISKY_REGION_BACKGROUND").is_some();
        let region_background_cpu = std::env::var("RISKY_REGION_BACKGROUND_CPU")
            .ok()
            .and_then(|value| value.parse().ok());
        let region_compile_mode = if region_background {
            RegionCompileMode::Background {
                cpu: region_background_cpu,
            }
        } else {
            RegionCompileMode::Synchronous
        };
        let region_cache_dir = std::env::var_os("RISKY_REGION_CACHE_DIR").map(PathBuf::from);
        let region_memory_mode = if std::env::var_os("RISKY_REGION_MEM_HOIST").is_some() {
            RegionMemoryMode::Hoisted
        } else {
            RegionMemoryMode::Checked
        };
        let threshold = std::env::var("RISKY_TRACE_THRESHOLD")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(50);
        let max_record_instrs = std::env::var("RISKY_TRACE_RECORD_BUDGET")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(65_536);
        let max_blocks = std::env::var("RISKY_TRACE_MAX_BLOCKS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(512);
        let max_trace_iters = std::env::var("RISKY_TRACE_ITER_BUDGET")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(65_536);
        // 0 keeps compiled regions installed permanently.
        let deopt_after = std::env::var("RISKY_TRACE_DEOPT_AFTER")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(if region_enabled { 2 } else { 16 });
        if std::env::var_os("RISKY_TRACE_DEBUG").is_some() {
            eprintln!(
                "trace engine new: trace={enabled} region={region_enabled} threshold={threshold}"
            );
        }
        TraceEngine {
            enabled: enabled || region_enabled,
            region_enabled,
            region_record_iters,
            region_sample_threshold,
            region_min_instrs,
            region_compile_mode,
            region_cache_dir,
            region_memory_mode,
            threshold,
            max_blocks,
            max_record_instrs,
            max_trace_iters,
            deopt_after,
            exact_fuel_tail: false,
            hits: HashMap::new(),
            sampled_heads: [SampleHead { pc: 0, count: 0 }; REGION_SAMPLE_SLOTS],
            last_edge_sequence: 0,
            installed_count: 0,
            cache: HashMap::new(),
            pending: None,
            handoff_head: None,
        }
    }

    /// Keep the region-disabled and no-candidate hot path outside the
    /// large recorder/dispatcher function. LLVM can inline this pair of
    /// comparisons into `run_jit`, avoiding a call on every baseline JIT
    /// dispatch for workloads whose native-edge sampler never nominates a
    /// region.
    #[inline]
    pub(super) fn should_poll(&self, cpu: &Cpu64) -> bool {
        self.enabled
            && (!self.region_enabled
                || self.installed_count != 0
                || self.pending.is_some()
                || cpu.jit_edge_seq != self.last_edge_sequence)
    }

    fn sample_slot(pc: u64) -> usize {
        ((pc >> 1) as usize) & (REGION_SAMPLE_SLOTS - 1)
    }

    fn note_sample(&mut self, pc: u64) {
        let slot = &mut self.sampled_heads[Self::sample_slot(pc)];
        if slot.pc != pc {
            *slot = SampleHead { pc, count: 1 };
        } else {
            slot.count = slot.count.saturating_add(1);
        }
    }

    fn sample_count(&self, pc: u64) -> u32 {
        let slot = self.sampled_heads[Self::sample_slot(pc)];
        if slot.pc == pc { slot.count } else { 0 }
    }

    /// If a trace covers `pc`, run it and return its stop code. Otherwise
    /// bump hotness and, at the threshold, record + compile a trace (which
    /// interprets one loop iteration — real guest work). Returns
    /// `Some(code)` whenever it advanced guest state (ran a trace, or
    /// executed recording steps), `None` to defer to per-block dispatch.
    pub(super) fn run_or_form(
        &mut self,
        cpu: &mut Cpu64,
        mem: &mut ContigArena,
        pre: &Predecoded,
        pc: u64,
        remaining_fuel: u64,
    ) -> Option<u64> {
        if !self.enabled {
            return None;
        }
        let new_region_sample = self.region_enabled && cpu.jit_edge_seq != self.last_edge_sequence;
        if new_region_sample {
            self.last_edge_sequence = cpu.jit_edge_seq;
            self.note_sample(cpu.jit_edge_to);
        }
        if self.exact_fuel_tail {
            return Some(risky_jit::STOP_UNSUPPORTED);
        }
        if let Some((head, pending)) = self.pending.take() {
            match pending.receiver.try_recv() {
                Ok(Some(compiled)) => {
                    let installed = install_compiled(compiled)?;
                    self.installed_count += 1;
                    note_background_ready();
                    note_installed();
                    self.cache.insert(head, Some(installed));
                    self.handoff_head = Some(head);
                }
                Ok(None) | Err(TryRecvError::Disconnected) => {
                    note_record_failure();
                    self.cache.insert(head, None);
                }
                Err(TryRecvError::Empty) => {
                    self.pending = Some((head, pending));
                    return None;
                }
            }
        }
        if let Some(head) = self.handoff_head {
            if pc != head {
                // A baseline linked chain may have returned at an
                // arbitrary block while compilation ran. Single-step to
                // the region head once, then hand off to the installed
                // wide unit.
                return Some(risky_jit::STOP_UNSUPPORTED);
            }
            self.handoff_head = None;
        }
        // With no installed region and no newly sampled edge, the common
        // baseline-only path is two integer comparisons—no HashMap
        // lookup. This matters for recursive CPython workloads whose IBC
        // collisions return to Runtime frequently but never form a
        // profitable region.
        if self.region_enabled && !new_region_sample && self.installed_count == 0 {
            return None;
        }
        if let Some(entry) = self.cache.get_mut(&pc) {
            let Some(t) = entry else {
                return None; // blacklisted: not a compilable loop
            };
            let fuel_iters = remaining_fuel / t.instrs_per_iteration.max(1);
            let allowed_iters = self.max_trace_iters.min(fuel_iters);
            if std::env::var_os("RISKY_TRACE_DEBUG").is_some() {
                eprintln!(
                    "region/trace entry pc={pc:#x} remaining={remaining_fuel} per_iter={} allowed={allowed_iters}",
                    t.instrs_per_iteration
                );
            }
            if allowed_iters == 0 {
                // Preserve exact instruction fuel: the baseline JIT can
                // execute a linked chain after the trace-head instruction
                // and still overshoot. Keep the remainder of this run in
                // single-step mode, not just the first tail instruction.
                self.exact_fuel_tail = true;
                return Some(risky_jit::STOP_UNSUPPORTED);
            }
            let f: extern "C" fn(*mut Cpu64, *mut ContigArena, u64) -> u64 =
                unsafe { std::mem::transmute::<usize, _>(t.fnptr) };
            let before = cpu.instret;
            let raw_code = f(&raw mut *cpu, &raw mut *mem, allowed_iters);
            let retired = cpu.instret.wrapping_sub(before);
            let guard_exit = matches!(raw_code, TRACE_EXIT_BRANCH | TRACE_EXIT_INDIRECT);
            let low_value = guard_exit && retired < t.instrs_per_iteration.saturating_mul(8);
            if low_value {
                t.low_value_streak = t.low_value_streak.saturating_add(1);
            } else {
                t.low_value_streak = 0;
            }
            note_entry(retired, raw_code, low_value);
            let deopt = self.deopt_after != 0 && t.low_value_streak >= self.deopt_after;
            if deopt {
                *entry = None;
                self.installed_count = self.installed_count.saturating_sub(1);
                note_deoptimized();
            }
            let normalized = match raw_code {
                TRACE_EXIT_BRANCH | TRACE_EXIT_INDIRECT => risky_jit::STOP_NEXT_BLOCK,
                code => code,
            };
            return Some(normalized);
        }
        if self.region_enabled {
            if self.sample_count(pc) < self.region_sample_threshold {
                // Run the baseline JIT so the recorder can sample hot linked
                // edges. Region formation is driven by those samples,
                // not by a callback/counter at every block entry.
                return None;
            }
        } else {
            let count = self.hits.entry(pc).or_insert(0);
            *count += 1;
            if *count >= self.threshold {
                // Fall through and form the linear trace.
            } else {
                // Warm candidates with one precise interpreter step. Falling
                // through to the baseline JIT here can execute an entire
                // 4,096-linked-block chain with the inline JALR cache,
                // skipping both the requested hotness threshold and an exact
                // instruction-fuel boundary.
                return Some(risky_jit::STOP_UNSUPPORTED);
            }
        }
        note_record_attempt();
        let record_budget = remaining_fuel.min(self.max_record_instrs);
        let attempt_started = Instant::now();
        if self.region_enabled {
            let prepared = record_region(
                cpu,
                mem,
                pre,
                pc,
                RegionRecordConfig {
                    max_blocks: self.max_blocks,
                    max_record_instrs: record_budget,
                    record_iters: self.region_record_iters,
                    min_region_instrs: self.region_min_instrs,
                    memory_hoist: matches!(self.region_memory_mode, RegionMemoryMode::Hoisted),
                },
            );
            let formation = prepared.map_or(RegionFormation::Rejected, |prepared| {
                if let Some(dir) = &self.region_cache_dir
                    && let Some(compiled) = load_persistent(dir, &prepared)
                    && let Some(installed) = install_compiled(compiled)
                {
                    note_persistent_hit();
                    return RegionFormation::Installed(installed);
                }
                if let RegionCompileMode::Background {
                    cpu: background_cpu,
                } = self.region_compile_mode
                {
                    let (sender, receiver) = mpsc::sync_channel(1);
                    let cache_dir = self.region_cache_dir.clone();
                    std::thread::Builder::new()
                        .name(format!("risky-clif-{pc:x}"))
                        .spawn(move || {
                            if let Some(cpu) = background_cpu {
                                pin_background_thread(cpu);
                            }
                            let _ = sender.send(compile_prepared(prepared, cache_dir.as_deref()));
                        })
                        .ok()
                        .map_or(RegionFormation::Rejected, |_| {
                            note_background_queued();
                            RegionFormation::Pending(PendingCompile { receiver })
                        })
                } else {
                    let cache_dir = self.region_cache_dir.clone();
                    compile_prepared(prepared, cache_dir.as_deref())
                        .and_then(install_compiled)
                        .map_or(RegionFormation::Rejected, RegionFormation::Installed)
                }
            });
            note_record_and_compile_ns(
                u64::try_from(attempt_started.elapsed().as_nanos()).unwrap_or(u64::MAX),
            );
            match formation {
                RegionFormation::Installed(installed) => {
                    self.installed_count += 1;
                    note_installed();
                    self.cache.insert(pc, Some(installed));
                }
                RegionFormation::Pending(pending) => {
                    self.pending = Some((pc, pending));
                }
                RegionFormation::Rejected => {
                    note_record_failure();
                    self.cache.insert(pc, None);
                }
            }
        } else {
            let installed = record_and_compile(cpu, mem, pre, pc, self.max_blocks, record_budget);
            note_record_and_compile_ns(
                u64::try_from(attempt_started.elapsed().as_nanos()).unwrap_or(u64::MAX),
            );
            if installed.is_some() {
                self.installed_count += 1;
                note_installed();
            } else {
                note_record_failure();
            }
            self.cache.insert(pc, installed);
        }
        // Recording executed guest work (advanced cpu.pc/instret), so the
        // run loop must NOT re-dispatch the (now stale) `pc`.
        Some(risky_jit::STOP_NEXT_BLOCK)
    }
}

fn is_terminator(i: &Instr) -> bool {
    matches!(
        i,
        Instr::Beq { .. }
            | Instr::Bne { .. }
            | Instr::Blt { .. }
            | Instr::Bge { .. }
            | Instr::Bltu { .. }
            | Instr::Bgeu { .. }
            | Instr::Jal { .. }
            | Instr::Jalr { .. }
            | Instr::FusedAuipcJalr { .. }
            | Instr::Ecall
            | Instr::Ebreak
            | Instr::Mret
            | Instr::Sret
            | Instr::Wfi
    )
}

fn build_term(i: Instr, pc: u64, len: u64, succ: u64) -> Option<TraceTerm> {
    let br = |cond: Cond, rs1: u8, rs2: u8, imm: i64| {
        let taken_pc = pc.wrapping_add(imm as u64);
        let fall_pc = pc + len;
        TraceTerm::Branch {
            cond,
            rs1,
            rs2,
            taken_pc,
            fall_pc,
            recorded_taken: succ == taken_pc,
        }
    };
    Some(match i {
        Instr::Beq { rs1, rs2, imm } => br(Cond::EQ, rs1, rs2, imm),
        Instr::Bne { rs1, rs2, imm } => br(Cond::NE, rs1, rs2, imm),
        Instr::Blt { rs1, rs2, imm } => br(Cond::LT, rs1, rs2, imm),
        Instr::Bge { rs1, rs2, imm } => br(Cond::GE, rs1, rs2, imm),
        Instr::Bltu { rs1, rs2, imm } => br(Cond::LO, rs1, rs2, imm),
        Instr::Bgeu { rs1, rs2, imm } => br(Cond::HS, rs1, rs2, imm),
        Instr::Jal { rd, imm } => TraceTerm::Jump {
            target_pc: pc.wrapping_add(imm as u64),
            link_reg: rd,
            link_pc: pc + len,
        },
        Instr::Jalr { rd, rs1, imm } => TraceTerm::Indirect {
            rs1,
            imm,
            link_reg: rd,
            link_pc: pc + len,
            recorded_target: succ,
        },
        // Ecall/Ebreak/system/fused-jalr: not traceable.
        _ => return None,
    })
}

fn step_n(cpu: &mut Cpu64, mem: &mut ContigArena, n: u32) -> bool {
    for _ in 0..n {
        if !matches!(step(cpu, mem), StepOutcome::Ok) {
            return false;
        }
    }
    true
}

/// Interpret from `head` block-by-block, capturing the linear trace until
/// it loops back to `head` (compile it) or aborts (unmapped/unsupported/
/// too long/not a simple loop). Executing here is real guest progress.
fn record_and_compile(
    cpu: &mut Cpu64,
    mem: &mut ContigArena,
    pre: &Predecoded,
    head: u64,
    max_blocks: usize,
    max_record_instrs: u64,
) -> Option<Installed> {
    let mut blocks: Vec<TraceBlock> = Vec::new();
    let mut recorded_instrs = 0u64;
    loop {
        let start = cpu.pc;
        let mut body: Vec<(u64, Instr, u64)> = Vec::new();
        let mut count: u32 = 0;
        let term = loop {
            let pc = cpu.pc;
            let slot = *pre.slot(pc)?;
            let len = u64::from(slot.length);
            if len == 0 {
                return None; // mid-instruction sentinel
            }
            let delta = if slot.length == 8 { 2 } else { 1 };
            if is_terminator(&slot.instr) {
                if recorded_instrs.saturating_add(u64::from(delta)) > max_record_instrs {
                    return None;
                }
                if !step_n(cpu, mem, delta) {
                    return None; // trapped stepping the terminator
                }
                recorded_instrs += u64::from(delta);
                count += delta;
                break build_term(slot.instr, pc, len, cpu.pc)?;
            }
            if !body_supported(&slot.instr) {
                return None;
            }
            body.push((pc, slot.instr, len));
            count += delta;
            if recorded_instrs.saturating_add(u64::from(delta)) > max_record_instrs {
                return None;
            }
            if !step_n(cpu, mem, delta) {
                return None; // trapped in body (e.g. real fault)
            }
            recorded_instrs += u64::from(delta);
            if body.len() > 8192 {
                return None;
            }
        };
        let succ = term.recorded_succ();
        blocks.push(TraceBlock {
            start_pc: start,
            body,
            instr_count: count,
            term,
        });
        if succ == head {
            let tr = RecordedTrace {
                head_pc: head,
                blocks,
            };
            let instrs_per_iteration = tr.blocks.iter().map(|b| u64::from(b.instr_count)).sum();
            let compile_started = Instant::now();
            let cb = compile_trace(&tr)?;
            note_compiled(
                u64::try_from(compile_started.elapsed().as_nanos()).unwrap_or(u64::MAX),
                tr.blocks.len() as u64,
                instrs_per_iteration,
                cb.bytes.len() as u64,
            );
            let mut exec = ExecMem::alloc(cb.bytes.len()).ok()?;
            exec.write(&cb.bytes);
            exec.finalize();
            let fnptr = exec.as_ptr() as usize;
            return Some(Installed {
                fnptr,
                instrs_per_iteration,
                low_value_streak: 0,
                _mem: exec,
            });
        }
        if blocks.len() >= max_blocks {
            return None;
        }
    }
}

/// Record several complete head-to-head iterations, merge their observed
/// blocks/indirect targets into one subgraph, reject any newly-created
/// cycle that bypasses the region head, then compile the whole graph.
struct RegionRecordConfig {
    max_blocks: usize,
    max_record_instrs: u64,
    record_iters: usize,
    min_region_instrs: u64,
    memory_hoist: bool,
}

const REGION_CACHE_MAGIC: &[u8; 8] = b"RCLIF001";
/// 3: the key also covers [`risky_jit::layout_fingerprint`], since region
/// code embeds `Cpu64` and `ContigArena` field offsets.
const REGION_CACHE_ABI: &[u8] = b"risky-region-x86_64-v3-memhoist-cranelift-0.116";
const MAX_PERSISTED_REGION_BYTES: usize = 16 * 1024 * 1024;

#[cfg(target_os = "linux")]
fn pin_background_thread(cpu: usize) {
    // SAFETY: `set` is initialized before use; libc validates the CPU
    // index against the fixed-size set and the kernel validates the final
    // affinity mask. Failure is deliberately best-effort.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_ZERO(&mut set);
        libc::CPU_SET(cpu, &mut set);
        let _ = libc::sched_setaffinity(0, std::mem::size_of_val(&set), &raw const set);
    }
}

#[cfg(not(target_os = "linux"))]
fn pin_background_thread(_cpu: usize) {}

fn region_cache_key(
    region: &RecordedRegion,
    instrs_per_iteration: u64,
    memory_hoist: bool,
) -> [u8; 32] {
    region_cache_key_for(risky_jit::layout_fingerprint(), region, instrs_per_iteration, memory_hoist)
}

/// The cache key for code compiled against the data layout `layout` (see
/// [`risky_jit::layout_fingerprint`]): a region compiled against another
/// layout is a cache miss.
fn region_cache_key_for(
    layout: u64,
    region: &RecordedRegion,
    instrs_per_iteration: u64,
    memory_hoist: bool,
) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(REGION_CACHE_ABI);
    hash.update(layout.to_le_bytes());
    hash.update(instrs_per_iteration.to_le_bytes());
    hash.update([u8::from(memory_hoist)]);
    hash.update(format!("{region:?}").as_bytes());
    hash.finalize().into()
}

fn region_cache_path(dir: &Path, key: &[u8; 32]) -> PathBuf {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut name = String::with_capacity(64 + 6);
    for &byte in key {
        name.push(HEX[(byte >> 4) as usize] as char);
        name.push(HEX[(byte & 0xf) as usize] as char);
    }
    name.push_str(".rclif");
    dir.join(name)
}

fn load_persistent(dir: &Path, prepared: &PreparedRegion) -> Option<CompiledRegion> {
    let bytes = std::fs::read(region_cache_path(dir, &prepared.cache_key)).ok()?;
    if bytes.len() < 88 || &bytes[..8] != REGION_CACHE_MAGIC || bytes[8..40] != prepared.cache_key {
        return None;
    }
    let instrs = u64::from_le_bytes(bytes[40..48].try_into().ok()?);
    let code_len = usize::try_from(u64::from_le_bytes(bytes[48..56].try_into().ok()?)).ok()?;
    if instrs != prepared.instrs_per_iteration
        || code_len > MAX_PERSISTED_REGION_BYTES
        || bytes.len() != 88 + code_len
    {
        return None;
    }
    let code = &bytes[88..];
    let code_hash: [u8; 32] = Sha256::digest(code).into();
    if bytes[56..88] != code_hash {
        return None;
    }
    Some(CompiledRegion {
        bytes: code.to_vec(),
        instrs_per_iteration: instrs,
    })
}

fn write_persistent(dir: &Path, key: &[u8; 32], compiled: &CompiledRegion) -> bool {
    if compiled.bytes.len() > MAX_PERSISTED_REGION_BYTES || std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    let path = region_cache_path(dir, key);
    let temp = path.with_extension(format!("tmp-{}", std::process::id()));
    let mut bytes = Vec::with_capacity(88 + compiled.bytes.len());
    bytes.extend_from_slice(REGION_CACHE_MAGIC);
    bytes.extend_from_slice(key);
    bytes.extend_from_slice(&compiled.instrs_per_iteration.to_le_bytes());
    bytes.extend_from_slice(&(compiled.bytes.len() as u64).to_le_bytes());
    bytes.extend_from_slice(&Sha256::digest(&compiled.bytes));
    bytes.extend_from_slice(&compiled.bytes);
    if std::fs::write(&temp, bytes).is_err() {
        return false;
    }
    if std::fs::rename(&temp, path).is_err() {
        let _ = std::fs::remove_file(temp);
        return false;
    }
    true
}

fn compile_prepared(prepared: PreparedRegion, cache_dir: Option<&Path>) -> Option<CompiledRegion> {
    let blocks = prepared.region.blocks.len() as u64;
    let compile_started = Instant::now();
    let compiled = compile_region_with_memory_hoist(&prepared.region, prepared.memory_hoist)?;
    note_compiled(
        u64::try_from(compile_started.elapsed().as_nanos()).unwrap_or(u64::MAX),
        blocks,
        prepared.instrs_per_iteration,
        compiled.bytes.len() as u64,
    );
    let compiled = CompiledRegion {
        bytes: compiled.bytes,
        instrs_per_iteration: prepared.instrs_per_iteration,
    };
    if let Some(dir) = cache_dir
        && write_persistent(dir, &prepared.cache_key, &compiled)
    {
        note_persistent_write();
    }
    Some(compiled)
}

fn install_compiled(compiled: CompiledRegion) -> Option<Installed> {
    let mut exec = ExecMem::alloc(compiled.bytes.len()).ok()?;
    exec.write(&compiled.bytes);
    exec.finalize();
    let fnptr = exec.as_ptr() as usize;
    Some(Installed {
        fnptr,
        instrs_per_iteration: compiled.instrs_per_iteration,
        low_value_streak: 0,
        _mem: exec,
    })
}

fn record_region(
    cpu: &mut Cpu64,
    mem: &mut ContigArena,
    pre: &Predecoded,
    head: u64,
    config: RegionRecordConfig,
) -> Option<PreparedRegion> {
    use std::collections::BTreeMap;

    let mut merged: BTreeMap<u64, RegionBlock> = BTreeMap::new();
    let mut total_recorded = 0u64;
    let mut max_iteration_instrs = 0u64;
    for _ in 0..config.record_iters.max(1) {
        if cpu.pc != head || total_recorded >= config.max_record_instrs {
            break;
        }
        let remaining = config.max_record_instrs - total_recorded;
        let (blocks, retired) =
            record_one_iteration(cpu, mem, pre, head, config.max_blocks, remaining)?;
        total_recorded = total_recorded.saturating_add(retired);
        max_iteration_instrs = max_iteration_instrs.max(retired);
        for block in blocks {
            merge_region_block(&mut merged, block)?;
            if merged.len() > config.max_blocks {
                return None;
            }
        }
    }
    if merged.is_empty() || max_iteration_instrs == 0 {
        return None;
    }
    let region = RecordedRegion {
        head_pc: head,
        blocks: merged.into_values().collect(),
    };
    if !cycles_flow_through_head(&region) {
        return None;
    }
    let max_region_instrs = max_region_iteration_instrs(&region)?;
    if max_region_instrs < config.min_region_instrs {
        return None;
    }
    let cache_key = region_cache_key(&region, max_region_instrs, config.memory_hoist);
    Some(PreparedRegion {
        region,
        instrs_per_iteration: max_region_instrs,
        memory_hoist: config.memory_hoist,
        cache_key,
    })
}

fn record_one_iteration(
    cpu: &mut Cpu64,
    mem: &mut ContigArena,
    pre: &Predecoded,
    head: u64,
    max_blocks: usize,
    max_record_instrs: u64,
) -> Option<(Vec<TraceBlock>, u64)> {
    let mut blocks = Vec::new();
    let mut recorded_instrs = 0u64;
    loop {
        let start = cpu.pc;
        let mut body = Vec::new();
        let mut count = 0u32;
        let term = loop {
            let pc = cpu.pc;
            let slot = *pre.slot(pc)?;
            let len = u64::from(slot.length);
            if len == 0 {
                return None;
            }
            let delta = if slot.length == 8 { 2 } else { 1 };
            if recorded_instrs.saturating_add(u64::from(delta)) > max_record_instrs {
                return None;
            }
            if is_terminator(&slot.instr) {
                if !step_n(cpu, mem, delta) {
                    return None;
                }
                recorded_instrs += u64::from(delta);
                count += delta;
                break build_term(slot.instr, pc, len, cpu.pc)?;
            }
            if !body_supported(&slot.instr) {
                return None;
            }
            body.push((pc, slot.instr, len));
            count += delta;
            if !step_n(cpu, mem, delta) {
                return None;
            }
            recorded_instrs += u64::from(delta);
            if body.len() > 8192 {
                return None;
            }
        };
        let successor = term.recorded_succ();
        blocks.push(TraceBlock {
            start_pc: start,
            body,
            instr_count: count,
            term,
        });
        if successor == head {
            return Some((blocks, recorded_instrs));
        }
        if blocks.len() >= max_blocks {
            return None;
        }
    }
}

fn merge_region_block(
    blocks: &mut std::collections::BTreeMap<u64, RegionBlock>,
    observed: TraceBlock,
) -> Option<()> {
    use std::collections::btree_map::Entry;

    match blocks.entry(observed.start_pc) {
        Entry::Vacant(entry) => {
            let term = match observed.term {
                TraceTerm::Branch {
                    cond,
                    rs1,
                    rs2,
                    taken_pc,
                    fall_pc,
                    ..
                } => RegionTerm::Branch {
                    cond,
                    rs1,
                    rs2,
                    taken_pc,
                    fall_pc,
                },
                TraceTerm::Jump {
                    target_pc,
                    link_reg,
                    link_pc,
                } => RegionTerm::Jump {
                    target_pc,
                    link_reg,
                    link_pc,
                },
                TraceTerm::Indirect {
                    rs1,
                    imm,
                    link_reg,
                    link_pc,
                    recorded_target,
                } => RegionTerm::Indirect {
                    rs1,
                    imm,
                    link_reg,
                    link_pc,
                    targets: vec![recorded_target],
                },
            };
            entry.insert(RegionBlock {
                start_pc: observed.start_pc,
                body: observed.body,
                instr_count: observed.instr_count,
                term,
            });
        }
        Entry::Occupied(mut entry) => {
            let existing = entry.get_mut();
            if existing.body != observed.body || existing.instr_count != observed.instr_count {
                return None;
            }
            match (&mut existing.term, observed.term) {
                (
                    RegionTerm::Branch {
                        cond: left_cond,
                        rs1: left_rs1,
                        rs2: left_rs2,
                        taken_pc: left_taken,
                        fall_pc: left_fall,
                    },
                    TraceTerm::Branch {
                        cond,
                        rs1,
                        rs2,
                        taken_pc,
                        fall_pc,
                        ..
                    },
                ) if *left_cond == cond
                    && *left_rs1 == rs1
                    && *left_rs2 == rs2
                    && *left_taken == taken_pc
                    && *left_fall == fall_pc => {}
                (
                    RegionTerm::Jump {
                        target_pc: left_target,
                        link_reg: left_reg,
                        link_pc: left_link,
                    },
                    TraceTerm::Jump {
                        target_pc,
                        link_reg,
                        link_pc,
                    },
                ) if *left_target == target_pc
                    && *left_reg == link_reg
                    && *left_link == link_pc => {}
                (
                    RegionTerm::Indirect {
                        rs1: left_rs1,
                        imm: left_imm,
                        link_reg: left_reg,
                        link_pc: left_link,
                        targets,
                    },
                    TraceTerm::Indirect {
                        rs1,
                        imm,
                        link_reg,
                        link_pc,
                        recorded_target,
                    },
                ) if *left_rs1 == rs1
                    && *left_imm == imm
                    && *left_reg == link_reg
                    && *left_link == link_pc =>
                {
                    if !targets.contains(&recorded_target) {
                        targets.push(recorded_target);
                        targets.sort_unstable();
                    }
                }
                _ => return None,
            }
        }
    }
    Some(())
}

/// Unioning individually cyclic traces can theoretically create a novel
/// cycle that never revisits the budgeted head. Reject such a graph.
fn cycles_flow_through_head(region: &RecordedRegion) -> bool {
    let blocks: std::collections::HashMap<_, _> = region
        .blocks
        .iter()
        .map(|block| (block.start_pc, block))
        .collect();
    fn successors(term: &RegionTerm) -> Vec<u64> {
        match term {
            RegionTerm::Branch {
                taken_pc, fall_pc, ..
            } => vec![*taken_pc, *fall_pc],
            RegionTerm::Jump { target_pc, .. } => vec![*target_pc],
            RegionTerm::Indirect { targets, .. } => targets.clone(),
        }
    }
    fn visit(
        pc: u64,
        head: u64,
        blocks: &std::collections::HashMap<u64, &RegionBlock>,
        colors: &mut std::collections::HashMap<u64, u8>,
    ) -> bool {
        if pc == head || !blocks.contains_key(&pc) {
            return true;
        }
        match colors.get(&pc).copied().unwrap_or(0) {
            1 => return false,
            2 => return true,
            _ => {}
        }
        colors.insert(pc, 1);
        let block = blocks[&pc];
        for next in successors(&block.term) {
            if !visit(next, head, blocks, colors) {
                return false;
            }
        }
        colors.insert(pc, 2);
        true
    }

    let mut colors = std::collections::HashMap::new();
    region
        .blocks
        .iter()
        .filter(|block| block.start_pc != region.head_pc)
        .all(|block| visit(block.start_pc, region.head_pc, &blocks, &mut colors))
}

/// Maximum instructions on any in-region path from the head back to the
/// head (or to a side exit). The graph is acyclic after removing the head,
/// as checked above. Using an observed-path maximum is insufficient:
/// merging several traces can create a longer legal combination of their
/// branches than any one recording happened to take.
fn max_region_iteration_instrs(region: &RecordedRegion) -> Option<u64> {
    let blocks: std::collections::HashMap<_, _> = region
        .blocks
        .iter()
        .map(|block| (block.start_pc, block))
        .collect();
    fn successors(term: &RegionTerm) -> Vec<u64> {
        match term {
            RegionTerm::Branch {
                taken_pc, fall_pc, ..
            } => vec![*taken_pc, *fall_pc],
            RegionTerm::Jump { target_pc, .. } => vec![*target_pc],
            RegionTerm::Indirect { targets, .. } => targets.clone(),
        }
    }
    fn cost(
        pc: u64,
        head: u64,
        blocks: &std::collections::HashMap<u64, &RegionBlock>,
        memo: &mut std::collections::HashMap<u64, u64>,
    ) -> Option<u64> {
        if let Some(&known) = memo.get(&pc) {
            return Some(known);
        }
        let block = blocks.get(&pc)?;
        let tail = successors(&block.term)
            .into_iter()
            .map(|next| {
                if next == head || !blocks.contains_key(&next) {
                    Some(0)
                } else {
                    cost(next, head, blocks, memo)
                }
            })
            .collect::<Option<Vec<_>>>()?
            .into_iter()
            .max()
            .unwrap_or(0);
        let total = u64::from(block.instr_count).saturating_add(tail);
        memo.insert(pc, total);
        Some(total)
    }
    cost(
        region.head_pc,
        region.head_pc,
        &blocks,
        &mut std::collections::HashMap::new(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn region() -> RecordedRegion {
        RecordedRegion { head_pc: 0x1000, blocks: Vec::new() }
    }

    /// An entry written before the key covered the layout (ABI v2) is a
    /// miss, and so is one compiled against another layout.
    #[test]
    fn region_cache_keys_depend_on_the_abi_and_layout() {
        let current = region_cache_key(&region(), 64, true);
        let mut old = Sha256::new();
        old.update(b"risky-region-x86_64-v2-memhoist-cranelift-0.116");
        old.update(64u64.to_le_bytes());
        old.update([1u8]);
        old.update(format!("{:?}", region()).as_bytes());
        let old: [u8; 32] = old.finalize().into();
        assert_ne!(current, old);
        let other = region_cache_key_for(risky_jit::layout_fingerprint() ^ 1, &region(), 64, true);
        assert_ne!(current, other);
        assert_eq!(current, region_cache_key_for(risky_jit::layout_fingerprint(), &region(), 64, true));
    }
}
