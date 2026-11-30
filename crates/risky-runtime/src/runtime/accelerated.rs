//! Optional native dispatch. All host calls use the parent runtime gate.
use super::*;

#[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
impl<H: SyscallHandler> Runtime<H, ContigArena> {
    /// Run with the baseline JIT until an outcome is reached, regardless of
    /// [`RuntimeConfig::engine`]. Requires the `jit` feature on x86-64 or
    /// AArch64.
    ///
    /// Blocks are compiled on first use and cached in the module, shared
    /// with every other `ContigArena` runtime built from it. When native code
    /// stops at an instruction it does not handle (including `ECALL`), or a
    /// block cannot be compiled, the runtime executes that one instruction
    /// with the reference interpreter and resumes dispatch. A memory fault
    /// in native code is reported as a [`Trap`] at the faulting
    /// instruction.
    ///
    /// Limits and `tohost` are checked before each dispatch from the run
    /// loop. Native blocks can link directly to each other for up to
    /// `risky_core::JIT_LINK_BUDGET` transfers before returning, so
    /// `instruction_limit` can be exceeded by the instructions in that chain.
    /// With `cranelift`, an installed AOT image and the trace/region tier
    /// (enabled by the `RISKY_TRACE` or `RISKY_REGION` environment variables)
    /// are tried first; they stop with an exact instruction count when fuel
    /// runs out, apart from the limitations noted in `SECURITY.md`.
    ///
    /// Returns the same [`RunOutcome`] variants as [`Runtime::run`].
    pub fn run_jit(&mut self) -> RunOutcome {
        let mut state = self.limit_state.clone();
        let pre = self.predecoded.clone();
        let mut checked_generation = None;
        let mut run_native = true;
        // The CPU state may come from another runtime (a snapshot, `reset`,
        // `cpu_mut`), whose cached entry points this runtime does not own.
        // From here on only `dispatch_jit` fills the caches, with entries
        // `jit_local` keeps alive.
        self.cpu.clear_ibc();
        // the trace JIT (opt-in via RISKY_TRACE) records hot loops and
        // runs them as one Cranelift function. Engine state is a run-local so
        // this needs no struct/constructor changes.
        #[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
        let mut tracejit = crate::tracejit::TraceEngine::new();
        loop {
            if let Some(name) = state.check(&self.cfg.limits) {
                self.finalize_run_state(&state);
                self.trace_limit(name);
                return RunOutcome::LimitReached(name);
            }
            if let Some(addr) = self.tohost_addr
                && let Ok(v) = self.mem.read_u64(addr)
                && v != 0
            {
                self.finalize_run_state(&state);
                return RunOutcome::TestSignal { raw: v };
            }

            let pc = self.cpu.pc;
            let pre_instret = self.cpu.instret;
            #[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
            let native_fuel = if self.cfg.limits.instruction_limit == 0 {
                u64::MAX
            } else {
                self.cfg
                    .limits
                    .instruction_limit
                    .saturating_sub(state.retired)
            };
            // Compiled code skips the fetch's permission check. If any
            // pre-decoded code is no longer executable (the guest removed
            // `PROT_EXEC`), step through memory like the reference
            // interpreter until it is again.
            let generation = self.mem.perm_generation();
            if checked_generation != Some(generation) {
                checked_generation = Some(generation);
                run_native = pre.executable_in(&self.mem);
            }
            let stop_code = if run_native {
                #[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
                let aot_stop = self.aot_image.as_ref().and_then(|image| {
                    // SAFETY: `run_jit` exclusively owns both mutable fields for
                    // the complete native call. The module validated and
                    // installed this image against the exact guest ELF.
                    unsafe { image.dispatch(pc, &raw mut self.cpu, &raw mut self.mem, native_fuel) }
                });
                #[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
                let native = aot_stop
                    .or_else(|| {
                        if tracejit.should_poll(&self.cpu) {
                            tracejit.run_or_form(&mut self.cpu, &mut self.mem, &pre, pc, native_fuel)
                        } else {
                            None
                        }
                    })
                    .or_else(|| self.dispatch_jit(&pre, pc));
                #[cfg(not(all(feature = "cranelift", target_arch = "x86_64")))]
                let native = self.dispatch_jit(&pre, pc);
                native
            } else {
                None
            };
            let retired_now = self.cpu.instret.wrapping_sub(pre_instret);
            state.retired = state.retired.wrapping_add(retired_now);

            match stop_code {
                Some(risky_jit::STOP_NEXT_BLOCK) => {}
                #[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
                Some(risky_jit::STOP_FUEL) => {
                    self.finalize_run_state(&state);
                    self.trace_limit("instruction_limit");
                    return RunOutcome::LimitReached("instruction_limit");
                }
                Some(risky_jit::STOP_FAULT) => {
                    // A JIT load/store helper set cpu.pending_trap.
                    // Consume it and surface as a precise trap.
                    let trap = self
                        .cpu
                        .take_pending_trap()
                        .expect("STOP_FAULT without pending_trap");
                    self.finalize_run_state(&state);
                    return RunOutcome::Trapped(trap);
                }
                Some(risky_jit::STOP_UNSUPPORTED) | None => {
                    match step(&mut self.cpu, &mut self.mem) {
                        StepOutcome::Ok => {
                            state.retired = state.retired.wrapping_add(1);
                        }
                        StepOutcome::Trapped(Trap::EnvCall { pc: epc }) => {
                            if let Some(out) = self.handle_ecall(epc, &mut state) {
                                return out;
                            }
                        }
                        StepOutcome::Trapped(t) => {
                            self.finalize_run_state(&state);
                            return RunOutcome::Trapped(t);
                        }
                    }
                }
                Some(_unknown) => return self.unknown_stop(pc, &state),
            }
        }
    }

    /// Look up or compile a block for `pc`. Returns the JIT's stop code,
    /// or `None` if compilation produced no useful block (caller falls
    /// back to interp). Hot path: read the `fn` pointer directly from
    /// the per-Runtime mirror (one HashMap lookup, no Arc deref).
    /// Cold path: shared `jit_cache` (RwLock + compile + Arc insert).
    fn dispatch_jit(&mut self, pre: &Predecoded, pc: u64) -> Option<u64> {
        let (fn_ptr, linked_fn_ptr, resident_abi, hit) = match self.jit_local.entry(pc) {
            std::collections::hash_map::Entry::Occupied(e) => {
                let local = e.into_mut().as_ref()?;
                (local.fn_ptr, local.linked_fn_ptr, local.resident_abi, true)
            }
            std::collections::hash_map::Entry::Vacant(slot) => {
                let local = self
                    .jit_cache
                    .get_or_compile(
                        pre,
                        pc,
                        risky_jit::BackendKind::ContigArena,
                        self.cfg.tracer.as_deref(),
                    )
                    .map(|arc| JitLocalEntry {
                        fn_ptr: arc.entry,
                        linked_fn_ptr: arc.linked_entry,
                        resident_abi: arc.resident_abi,
                        keepalive: arc,
                    });
                let local = slot.insert(local).as_ref()?;
                (local.fn_ptr, local.linked_fn_ptr, local.resident_abi, false)
            }
        };
        if let Some(t) = &self.cfg.tracer {
            t.on_jit_dispatch(pc, hit);
        }
        // Refill the IBC bucket for this `pc` so a subsequent JALR
        // miss to this same target finds the entry inline. The helper
        // is shared conceptually with both native emitters: discard the
        // always-zero RV64GC alignment bit before applying the mask.
        let bucket = risky_core::cpu::ibc_bucket(pc);
        self.cpu.ibc[bucket] = risky_core::cpu::IbcEntry {
            target_pc: pc,
            entry: fn_ptr as u64,
        };
        self.cpu.resident_ibc[bucket] = if resident_abi {
            risky_core::cpu::IbcEntry {
                target_pc: pc,
                entry: linked_fn_ptr as u64,
            }
        } else {
            risky_core::cpu::IbcEntry::default()
        };
        // Reset the block-linking budget so the linked-block chain
        // can run up to JIT_LINK_BUDGET tail-calls before falling
        // back to the runtime for limit/tohost/cancellation checks.
        self.cpu.jit_link_budget = risky_core::JIT_LINK_BUDGET;
        // SAFETY: `fn_ptr` is held alive by the keepalive `Arc` in
        // `self.jit_local`. The compiled code was emitted with the
        // `ContigArena` backend, matching `Self`'s `M`. Both
        // pointers are exclusive via `&mut self`.
        let cpu_ptr = &raw mut self.cpu;
        let mem_ptr = &raw mut self.mem;
        let f: extern "C" fn(*mut Cpu64, *mut ContigArena) -> u64 =
            unsafe { std::mem::transmute::<usize, _>(fn_ptr) };
        let edge_seq = self.cfg.tracer.as_ref().map(|_| self.cpu.jit_edge_seq);
        let stop = f(cpu_ptr, mem_ptr);
        if let (Some(previous), Some(tracer)) = (edge_seq, self.cfg.tracer.as_ref())
            && self.cpu.jit_edge_seq != previous
        {
            tracer.on_jit_edge_sample(self.cpu.jit_edge_from, self.cpu.jit_edge_to);
        }
        Some(stop)
    }
}

#[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
#[cfg(feature = "sparse")]
impl<H: SyscallHandler> Runtime<H, SparsePages> {
    /// Run with the baseline JIT on [`SparsePages`] memory until an
    /// outcome is reached, regardless of [`RuntimeConfig::engine`]. Requires
    /// the `jit` and `sparse` features on x86-64 or AArch64.
    ///
    /// Same behavior and limit precision as the `ContigArena` `run_jit`,
    /// except that blocks come from the module's separate in-memory
    /// `SparsePages` cache and no AOT or trace tier is used. On x86-64 every
    /// guest memory access goes through checked helpers. On AArch64 an
    /// aligned access to the page in the memory's single-page JIT cache, with
    /// the needed permission, runs inline; every other access goes through
    /// the helpers, which refill that cache.
    pub fn run_jit(&mut self) -> RunOutcome {
        let mut state = self.limit_state.clone();
        let pre = self.predecoded.clone();
        let mut checked_generation = None;
        let mut run_native = true;
        // See the ContigArena `run_jit`: cached entry points in copied CPU
        // state belong to another runtime.
        self.cpu.clear_ibc();
        loop {
            if let Some(name) = state.check(&self.cfg.limits) {
                self.finalize_run_state(&state);
                self.trace_limit(name);
                return RunOutcome::LimitReached(name);
            }
            if let Some(addr) = self.tohost_addr
                && let Ok(v) = self.mem.read_u64(addr)
                && v != 0
            {
                self.finalize_run_state(&state);
                return RunOutcome::TestSignal { raw: v };
            }

            let pc = self.cpu.pc;
            let pre_instret = self.cpu.instret;
            // See the ContigArena `run_jit`.
            let generation = self.mem.perm_generation();
            if checked_generation != Some(generation) {
                checked_generation = Some(generation);
                run_native = pre.executable_in(&self.mem);
            }
            let stop_code = if run_native { self.dispatch_jit_sparse(&pre, pc) } else { None };
            let retired_now = self.cpu.instret.wrapping_sub(pre_instret);
            state.retired = state.retired.wrapping_add(retired_now);

            match stop_code {
                Some(risky_jit::STOP_NEXT_BLOCK) => {}
                Some(risky_jit::STOP_FAULT) => {
                    let trap = self
                        .cpu
                        .take_pending_trap()
                        .expect("STOP_FAULT without pending_trap");
                    self.finalize_run_state(&state);
                    return RunOutcome::Trapped(trap);
                }
                Some(risky_jit::STOP_UNSUPPORTED) | None => {
                    match step(&mut self.cpu, &mut self.mem) {
                        StepOutcome::Ok => {
                            state.retired = state.retired.wrapping_add(1);
                        }
                        StepOutcome::Trapped(Trap::EnvCall { pc: epc }) => {
                            if let Some(out) = self.handle_ecall(epc, &mut state) {
                                return out;
                            }
                        }
                        StepOutcome::Trapped(t) => {
                            self.finalize_run_state(&state);
                            return RunOutcome::Trapped(t);
                        }
                    }
                }
                Some(_unknown) => return self.unknown_stop(pc, &state),
            }
        }
    }

    fn dispatch_jit_sparse(&mut self, pre: &Predecoded, pc: u64) -> Option<u64> {
        let (fn_ptr, linked_fn_ptr, resident_abi, hit) = match self.jit_local.entry(pc) {
            std::collections::hash_map::Entry::Occupied(e) => {
                let local = e.into_mut().as_ref()?;
                (local.fn_ptr, local.linked_fn_ptr, local.resident_abi, true)
            }
            std::collections::hash_map::Entry::Vacant(slot) => {
                let local = self
                    .jit_cache
                    .get_or_compile(
                        pre,
                        pc,
                        risky_jit::BackendKind::SparsePages,
                        self.cfg.tracer.as_deref(),
                    )
                    .map(|arc| JitLocalEntry {
                        fn_ptr: arc.entry,
                        linked_fn_ptr: arc.linked_entry,
                        resident_abi: arc.resident_abi,
                        keepalive: arc,
                    });
                let local = slot.insert(local).as_ref()?;
                (local.fn_ptr, local.linked_fn_ptr, local.resident_abi, false)
            }
        };
        if let Some(t) = &self.cfg.tracer {
            t.on_jit_dispatch(pc, hit);
        }
        let bucket = risky_core::cpu::ibc_bucket(pc);
        self.cpu.ibc[bucket] = risky_core::cpu::IbcEntry {
            target_pc: pc,
            entry: fn_ptr as u64,
        };
        self.cpu.resident_ibc[bucket] = if resident_abi {
            risky_core::cpu::IbcEntry {
                target_pc: pc,
                entry: linked_fn_ptr as u64,
            }
        } else {
            risky_core::cpu::IbcEntry::default()
        };
        self.cpu.jit_link_budget = risky_core::JIT_LINK_BUDGET;
        // SAFETY: `fn_ptr` was emitted by compile_block_for(.., SparsePages);
        // calling it with a `*mut SparsePages` matches the embedded
        // helper-address table. Kept alive by the `Arc` in `jit_local`.
        let cpu_ptr = &raw mut self.cpu;
        let mem_ptr = &raw mut self.mem;
        let f: extern "C" fn(*mut Cpu64, *mut SparsePages) -> u64 =
            unsafe { std::mem::transmute::<usize, _>(fn_ptr) };
        let edge_seq = self.cfg.tracer.as_ref().map(|_| self.cpu.jit_edge_seq);
        let stop = f(cpu_ptr, mem_ptr);
        if let (Some(previous), Some(tracer)) = (edge_seq, self.cfg.tracer.as_ref())
            && self.cpu.jit_edge_seq != previous
        {
            tracer.on_jit_edge_sample(self.cpu.jit_edge_from, self.cpu.jit_edge_to);
        }
        Some(stop)
    }
}

#[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
impl<H: SyscallHandler, M: LoaderMemory> Runtime<H, M> {
    /// End a JIT run whose native code returned a stop code the run loop
    /// does not know: save the limit counters, as every other exit does, and
    /// report an illegal instruction at `pc`.
    fn unknown_stop(&mut self, pc: u64, state: &LimitState) -> RunOutcome {
        self.finalize_run_state(state);
        RunOutcome::Trapped(Trap::IllegalInstruction { pc, raw: 0 })
    }
}

/// Memory backends for which [`Runtime::run_engine`] and the call APIs can
/// select the JIT. Requires the `jit` feature on x86-64 or AArch64.
///
/// Implemented for [`ContigArena`] and, with `sparse`, `SparsePages`. In
/// this configuration `run_engine`, `call`, `typed_call`, and the async APIs
/// are available only for these backends; a runtime over another
/// `LoaderMemory` can still use [`Runtime::run`] and [`Runtime::run_fast`].
/// The trait's method is hidden and implementing it outside this crate is
/// not supported.
#[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
pub trait JitBackend: LoaderMemory + Sized {
    #[doc(hidden)]
    fn run_jit_for<H: SyscallHandler>(rt: &mut Runtime<H, Self>) -> RunOutcome;
}

#[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
impl JitBackend for ContigArena {
    fn run_jit_for<H: SyscallHandler>(rt: &mut Runtime<H, Self>) -> RunOutcome {
        rt.run_jit()
    }
}

#[cfg(all(feature = "jit", target_arch = "aarch64"))]
#[cfg(feature = "sparse")]
impl JitBackend for SparsePages {
    fn run_jit_for<H: SyscallHandler>(rt: &mut Runtime<H, Self>) -> RunOutcome {
        rt.run_jit()
    }
}

#[cfg(all(feature = "jit", target_arch = "x86_64"))]
#[cfg(feature = "sparse")]
impl JitBackend for SparsePages {
    fn run_jit_for<H: SyscallHandler>(rt: &mut Runtime<H, Self>) -> RunOutcome {
        rt.run_jit()
    }
}

#[cfg(all(test, feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
mod tests {
    use super::*;

    /// A static RV64 ELF with one `jal x0, 0` at 0x10000.
    fn tiny_elf() -> Vec<u8> {
        const ENTRY: u64 = 0x10000;
        let text = 0x0000_006fu32.to_le_bytes();
        let off = 0x1000usize;
        let mut o = vec![0u8; off + text.len()];
        o[0..4].copy_from_slice(b"\x7fELF");
        o[4] = 2;
        o[5] = 1;
        o[6] = 1;
        let w16 = |o: &mut [u8], p: usize, v: u16| o[p..p + 2].copy_from_slice(&v.to_le_bytes());
        let w32 = |o: &mut [u8], p: usize, v: u32| o[p..p + 4].copy_from_slice(&v.to_le_bytes());
        let w64 = |o: &mut [u8], p: usize, v: u64| o[p..p + 8].copy_from_slice(&v.to_le_bytes());
        w16(&mut o, 0x10, 2);
        w16(&mut o, 0x12, 243);
        w32(&mut o, 0x14, 1);
        w64(&mut o, 0x18, ENTRY);
        w64(&mut o, 0x20, 0x40);
        w16(&mut o, 0x34, 64);
        w16(&mut o, 0x36, 56);
        w16(&mut o, 0x38, 1);
        w32(&mut o, 0x40, 1);
        w32(&mut o, 0x44, 5);
        w64(&mut o, 0x48, off as u64);
        w64(&mut o, 0x50, ENTRY);
        w64(&mut o, 0x58, ENTRY);
        w64(&mut o, 0x60, text.len() as u64);
        w64(&mut o, 0x68, text.len() as u64);
        w64(&mut o, 0x70, 0x1000);
        o[off..].copy_from_slice(&text);
        o
    }

    #[test]
    fn unknown_stop_code_saves_limit_counters() {
        // Previously this exit path returned without saving the counters, so
        // instructions and syscalls run before it were not charged.
        let module = Module::from_elf(tiny_elf(), &crate::ModuleConfig::new()).unwrap();
        let cfg = RuntimeConfig { linux_stack: false, mem_size: 1 << 20, ..RuntimeConfig::default() };
        let mut rt = Runtime::instantiate_with(&module, cfg, risky_core::host::Deny).unwrap();
        let mut state = rt.limit_state().clone();
        state.retired = 1234;
        state.syscalls = 3;
        let outcome = rt.unknown_stop(0x10000, &state);
        assert!(matches!(
            outcome,
            RunOutcome::Trapped(Trap::IllegalInstruction { pc: 0x10000, raw: 0 })
        ));
        assert_eq!(rt.limit_state().retired, 1234);
        assert_eq!(rt.limit_state().syscalls, 3);
        assert_eq!(rt.cpu().instret, 1234);
    }
}
