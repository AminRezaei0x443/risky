//! Optional native dispatch. All host calls use the parent runtime gate.
use super::*;

#[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
impl<H: SyscallHandler> Runtime<H, ContigArena> {
    /// Run using the baseline JIT, falling back to the reference
    /// interpreter for unsupported instructions and traps.
    ///
    /// The JIT compiles one basic block at a time on demand, caches the
    /// native code per `start_pc`, and dispatches by looking up `cpu.pc`
    /// in the cache. Unsupported ops (JALR, ECALL, FP, ...) cause the
    /// block to exit; the runtime then takes one interpreter step and
    /// re-enters the JIT lookup loop.
    ///
    /// Native-JIT host + ContigArena only. Other backends should use
    /// [`run_fast`](Self::run_fast) until their backend lands.
    pub fn run_jit(&mut self) -> RunOutcome {
        let mut state = self.limit_state.clone();
        let pre = self.predecoded.clone();
        // M24.5: the trace JIT (opt-in via RISKY_TRACE) records hot loops and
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
            #[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
            let aot_stop = self.aot_image.as_ref().and_then(|image| {
                // SAFETY: `run_jit` exclusively owns both mutable fields for
                // the complete native call. The module validated and
                // installed this image against the exact guest ELF.
                unsafe { image.dispatch(pc, &raw mut self.cpu, &raw mut self.mem, native_fuel) }
            });
            #[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
            let stop_code = aot_stop
                .or_else(|| {
                    if tracejit.should_poll(&self.cpu) {
                        tracejit.run_or_form(&mut self.cpu, &mut self.mem, &pre, pc, native_fuel)
                    } else {
                        None
                    }
                })
                .or_else(|| self.dispatch_jit(&pre, pc));
            #[cfg(not(all(feature = "cranelift", target_arch = "x86_64")))]
            let stop_code = self.dispatch_jit(&pre, pc);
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
                Some(_unknown) => {
                    return RunOutcome::Trapped(Trap::IllegalInstruction { pc, raw: 0 });
                }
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
    /// M10.6: SparsePages-backed JIT. Uses a private (per-Runtime)
    /// JIT cache compiled with `BackendKind::SparsePages`. Memory
    /// ops route through helpers — no inline fast path until M10.6b.
    ///
    /// Falls back to the interpreter on unsupported instructions
    /// (same shape as the `ContigArena` flavor).
    pub fn run_jit(&mut self) -> RunOutcome {
        let mut state = self.limit_state.clone();
        let pre = self.predecoded.clone();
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
            let stop_code = self.dispatch_jit_sparse(&pre, pc);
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
                Some(_unknown) => {
                    return RunOutcome::Trapped(Trap::IllegalInstruction { pc, raw: 0 });
                }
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

/// Memory backends that expose a JIT entry point. Implemented for the
/// concrete backends on native-JIT hosts so the engine-dispatching
/// [`Runtime::run_engine`] / [`Runtime::call`] can stay generic over
/// the backend while still reaching the backend-specific `run_jit`.
///
/// Sealed in practice: the only implementors are [`ContigArena`] and
/// [`SparsePages`], both defined in this crate's dependency graph.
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
