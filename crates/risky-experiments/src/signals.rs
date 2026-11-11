//! M20 — synthetic signals + virtual timers.
//!
//! The minimal signal machinery real runtimes actually use — handler
//! bookkeeping, self-directed delivery, and virtual timers — without
//! pretending to be a full POSIX implementation. Like the M19
//! [`sched`](crate::sched) scheduler this is modeled as a pure state
//! machine so it is exhaustively testable: delivery decisions are made
//! at *batch boundaries* (the same site the scheduler preempts and the
//! engines check limits), so a `SignalState` step is exactly what the
//! run loop would consult once per batch.
//!
//! Scope, matching `docs/roadmap-m18-m21.md` M20:
//! - `rt_sigaction`/`rt_sigprocmask` → real per-process handler table +
//!   per-thread mask bookkeeping.
//! - Self-directed delivery only (`kill`/`tkill` to self) — there is no
//!   external process to signal.
//! - Virtual timers driven by the instruction-count clock (SIGALRM).
//! - Opt-in fault→`SIGSEGV` delivery (default stays a hard trap).

/// A set of signals as a bitmask (signals 1..=64, bit `sig-1`).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct SigSet(pub u64);

impl SigSet {
    /// The empty set.
    #[must_use]
    pub const fn empty() -> Self {
        Self(0)
    }
    /// Add signal `sig` (1..=64).
    #[must_use]
    pub const fn with(self, sig: u8) -> Self {
        Self(self.0 | (1u64 << (sig as u64 - 1)))
    }
    /// Is `sig` a member?
    #[must_use]
    pub const fn has(self, sig: u8) -> bool {
        self.0 & (1u64 << (sig as u64 - 1)) != 0
    }
    fn remove(&mut self, sig: u8) {
        self.0 &= !(1u64 << (sig as u64 - 1));
    }
}

/// Common signal numbers (Linux generic).
pub mod sig {
    /// Interrupt (`Ctrl-C`).
    pub const SIGINT: u8 = 2;
    /// Illegal / kill (uncatchable).
    pub const SIGKILL: u8 = 9;
    /// Invalid memory access.
    pub const SIGSEGV: u8 = 11;
    /// Timer expiry (`setitimer`/`alarm`).
    pub const SIGALRM: u8 = 14;
    /// Termination request.
    pub const SIGTERM: u8 = 15;
    /// Stop (uncatchable).
    pub const SIGSTOP: u8 = 19;
}

/// What to do when a signal is delivered.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Disposition {
    /// Default action (for the fatal signals here, terminate).
    Default,
    /// Discard the signal.
    Ignore,
    /// Run a guest handler at `pc`, adding `mask` (plus the signal
    /// itself) to the blocked set for the duration.
    Handler {
        /// Guest PC of the handler entry.
        pc: u64,
        /// Extra signals blocked while the handler runs.
        mask: SigSet,
    },
}

/// A delivery the run loop should perform at the current batch boundary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Delivery {
    /// Which signal.
    pub sig: u8,
    /// Guest handler PC to jump to.
    pub handler_pc: u64,
    /// The mask that was in effect before this delivery (restored by
    /// `sigreturn`).
    pub saved_mask: SigSet,
}

/// Why [`SignalState::next_delivery`] produced no handler delivery.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NoDelivery {
    /// Nothing pending (that isn't blocked/ignored).
    None,
    /// A pending signal's disposition is Default and it is fatal —
    /// the run loop should terminate the guest with this signal.
    Terminate(u8),
}

const NSIG: usize = 65; // index 1..=64

/// Per-guest signal state: handler table, blocked mask, pending set.
#[derive(Clone, Debug)]
pub struct SignalState {
    handlers: [Disposition; NSIG],
    blocked: SigSet,
    pending: SigSet,
    /// Saved masks stacked by nested deliveries (for `sigreturn`).
    saved: Vec<SigSet>,
}

impl Default for SignalState {
    fn default() -> Self {
        Self::new()
    }
}

impl SignalState {
    /// Fresh state: all signals default, nothing blocked or pending.
    #[must_use]
    pub fn new() -> Self {
        Self {
            handlers: [Disposition::Default; NSIG],
            blocked: SigSet::empty(),
            pending: SigSet::empty(),
            saved: Vec::new(),
        }
    }

    /// `rt_sigaction`: install a disposition for `sig`. `SIGKILL` and
    /// `SIGSTOP` can neither be caught nor ignored — the change is
    /// refused (returns `false`).
    pub fn sigaction(&mut self, sig: u8, disp: Disposition) -> bool {
        if sig == sig::SIGKILL || sig == sig::SIGSTOP {
            return false;
        }
        if (1..NSIG as u8).contains(&sig) {
            self.handlers[sig as usize] = disp;
            true
        } else {
            false
        }
    }

    /// `rt_sigprocmask` (SIG_SETMASK). `SIGKILL`/`SIGSTOP` can't be
    /// blocked — those bits are cleared from the requested mask.
    pub fn set_mask(&mut self, mask: SigSet) {
        let mut m = mask;
        m.remove(sig::SIGKILL);
        m.remove(sig::SIGSTOP);
        self.blocked = m;
    }

    /// `rt_sigprocmask` (SIG_BLOCK): add to the blocked set.
    pub fn block(&mut self, mask: SigSet) {
        self.set_mask(SigSet(self.blocked.0 | mask.0));
    }

    /// `rt_sigprocmask` (SIG_UNBLOCK): remove from the blocked set.
    pub fn unblock(&mut self, mask: SigSet) {
        self.blocked = SigSet(self.blocked.0 & !mask.0);
    }

    /// The current blocked mask.
    #[must_use]
    pub fn blocked(&self) -> SigSet {
        self.blocked
    }

    /// Post a signal (self-directed `kill`/`tkill`, or a timer/fault).
    /// Ignored dispositions drop it immediately.
    pub fn raise(&mut self, sig: u8) {
        if !(1..NSIG as u8).contains(&sig) {
            return;
        }
        if self.handlers[sig as usize] == Disposition::Ignore {
            return; // discarded, never pends
        }
        self.pending = self.pending.with(sig);
    }

    /// Decide the delivery to perform at this batch boundary. Picks the
    /// lowest-numbered deliverable pending signal (Linux orders standard
    /// signals by number). A blocked signal stays pending.
    ///
    /// - `Ok(Delivery)` — jump to the handler; the saved mask is stacked.
    /// - `Err(NoDelivery::Terminate(sig))` — a fatal default-action
    ///   signal is pending; terminate.
    /// - `Err(NoDelivery::None)` — nothing to do.
    pub fn next_delivery(&mut self) -> Result<Delivery, NoDelivery> {
        for sig in 1..NSIG as u8 {
            if !self.pending.has(sig) || self.blocked.has(sig) {
                continue;
            }
            match self.handlers[sig as usize] {
                Disposition::Ignore => {
                    self.pending.remove(sig); // shouldn't pend, but be safe
                }
                Disposition::Default => {
                    // The signals we model default-terminate.
                    self.pending.remove(sig);
                    return Err(NoDelivery::Terminate(sig));
                }
                Disposition::Handler { pc, mask } => {
                    self.pending.remove(sig);
                    let saved = self.blocked;
                    self.saved.push(saved);
                    // Block the handler's mask + the signal itself.
                    self.blocked = SigSet(self.blocked.0 | mask.0).with(sig);
                    return Ok(Delivery {
                        sig,
                        handler_pc: pc,
                        saved_mask: saved,
                    });
                }
            }
        }
        Err(NoDelivery::None)
    }

    /// `rt_sigreturn`: restore the mask saved by the most recent
    /// delivery.
    pub fn sigreturn(&mut self) {
        if let Some(m) = self.saved.pop() {
            self.blocked = m;
        }
    }

    /// Is a handler currently on the delivery stack?
    #[must_use]
    pub fn in_handler(&self) -> bool {
        !self.saved.is_empty()
    }
}

/// A virtual timer driven by the instruction-count clock. Fires
/// `SIGALRM` when the guest's retired-instruction tick reaches the
/// deadline. `interval` re-arms it (0 = one-shot), matching `setitimer`.
#[derive(Clone, Debug, Default)]
pub struct VirtualTimer {
    deadline: Option<u64>,
    interval: u64,
}

impl VirtualTimer {
    /// Arm to fire at `now + delay`; `interval` re-arms (0 = one-shot).
    pub fn arm(&mut self, now: u64, delay: u64, interval: u64) {
        self.deadline = Some(now.saturating_add(delay));
        self.interval = interval;
    }

    /// Disarm.
    pub fn cancel(&mut self) {
        self.deadline = None;
    }

    /// Advance the clock to `now`; returns `true` if the timer fired
    /// (the run loop should `raise(SIGALRM)`). Re-arms if periodic.
    pub fn poll(&mut self, now: u64) -> bool {
        match self.deadline {
            Some(d) if now >= d => {
                if self.interval > 0 {
                    self.deadline = Some(now + self.interval);
                } else {
                    self.deadline = None;
                }
                true
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sig::*;

    fn handler(pc: u64) -> Disposition {
        Disposition::Handler {
            pc,
            mask: SigSet::empty(),
        }
    }

    #[test]
    fn blocked_signal_stays_pending_until_unblocked() {
        let mut s = SignalState::new();
        s.sigaction(SIGINT, handler(0x1000));
        s.block(SigSet::empty().with(SIGINT));
        s.raise(SIGINT);
        // Blocked → not delivered.
        assert_eq!(s.next_delivery(), Err(NoDelivery::None));
        // Unblock → now deliverable.
        s.unblock(SigSet::empty().with(SIGINT));
        let d = s.next_delivery().unwrap();
        assert_eq!(d.sig, SIGINT);
        assert_eq!(d.handler_pc, 0x1000);
    }

    #[test]
    fn ignore_disposition_drops_the_signal() {
        let mut s = SignalState::new();
        s.sigaction(SIGTERM, Disposition::Ignore);
        s.raise(SIGTERM);
        assert_eq!(s.next_delivery(), Err(NoDelivery::None));
    }

    #[test]
    fn default_fatal_signal_requests_terminate() {
        let mut s = SignalState::new();
        s.raise(SIGTERM); // default disposition → terminate
        assert_eq!(s.next_delivery(), Err(NoDelivery::Terminate(SIGTERM)));
    }

    #[test]
    fn lowest_numbered_pending_delivered_first() {
        let mut s = SignalState::new();
        s.sigaction(SIGSEGV, handler(0xB000)); // 11
        s.sigaction(SIGINT, handler(0x2000)); // 2
        s.raise(SIGSEGV);
        s.raise(SIGINT);
        // SIGINT (2) before SIGSEGV (11).
        assert_eq!(s.next_delivery().unwrap().sig, SIGINT);
        assert_eq!(s.next_delivery().unwrap().sig, SIGSEGV);
    }

    #[test]
    fn handler_masks_then_sigreturn_restores() {
        let mut s = SignalState::new();
        // Handler for SIGINT additionally blocks SIGTERM while running.
        s.sigaction(
            SIGINT,
            Disposition::Handler {
                pc: 0x3000,
                mask: SigSet::empty().with(SIGTERM),
            },
        );
        s.sigaction(SIGTERM, handler(0x4000));
        s.raise(SIGINT);
        let d = s.next_delivery().unwrap();
        assert_eq!(d.sig, SIGINT);
        // During the handler both SIGINT and SIGTERM are blocked.
        assert!(s.blocked().has(SIGINT));
        assert!(s.blocked().has(SIGTERM));
        // A SIGTERM raised now stays pending (blocked).
        s.raise(SIGTERM);
        assert_eq!(s.next_delivery(), Err(NoDelivery::None));
        // sigreturn restores the pre-delivery mask (empty) → SIGTERM delivers.
        s.sigreturn();
        assert!(!s.blocked().has(SIGTERM));
        assert_eq!(s.next_delivery().unwrap().sig, SIGTERM);
    }

    #[test]
    fn sigkill_sigstop_uncatchable() {
        let mut s = SignalState::new();
        assert!(
            !s.sigaction(SIGKILL, handler(0x1000)),
            "SIGKILL can't be caught"
        );
        assert!(
            !s.sigaction(SIGSTOP, Disposition::Ignore),
            "SIGSTOP can't be ignored"
        );
        // They also can't be blocked.
        s.set_mask(SigSet::empty().with(SIGKILL).with(SIGSTOP));
        assert!(!s.blocked().has(SIGKILL));
        assert!(!s.blocked().has(SIGSTOP));
    }

    #[test]
    fn virtual_timer_fires_on_the_instruction_clock() {
        let mut t = VirtualTimer::default();
        t.arm(100, 50, 0); // fire at tick 150, one-shot
        assert!(!t.poll(140));
        assert!(t.poll(150), "should fire at the deadline");
        assert!(!t.poll(300), "one-shot doesn't re-fire");

        // Periodic timer re-arms.
        let mut p = VirtualTimer::default();
        p.arm(0, 10, 10);
        assert!(p.poll(10));
        assert!(p.poll(20));
        assert!(!p.poll(25));
        assert!(p.poll(30));
    }

    #[test]
    fn timer_to_sigalrm_to_handler() {
        // The integration shape: timer fires → raise(SIGALRM) → delivery.
        let mut s = SignalState::new();
        s.sigaction(SIGALRM, handler(0x5000));
        let mut t = VirtualTimer::default();
        t.arm(0, 100, 0);
        assert!(t.poll(100));
        s.raise(SIGALRM);
        let d = s.next_delivery().unwrap();
        assert_eq!(d.sig, SIGALRM);
        assert_eq!(d.handler_pc, 0x5000);
    }

    #[test]
    fn fault_to_sigsegv_opt_in() {
        // With a SIGSEGV handler installed, a guest fault can be
        // converted to a delivery (opt-in); without a handler it
        // requests terminate (the safe default).
        let mut with = SignalState::new();
        with.sigaction(SIGSEGV, handler(0x6000));
        with.raise(SIGSEGV);
        assert_eq!(with.next_delivery().unwrap().sig, SIGSEGV);

        let mut without = SignalState::new();
        without.raise(SIGSEGV);
        assert_eq!(without.next_delivery(), Err(NoDelivery::Terminate(SIGSEGV)));
    }
}

// ---------------------------------------------------------------------
// M22 — Kani bounded proofs of the SigSet bitset logic.
// ---------------------------------------------------------------------
#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Adding a signal to a set makes it a member.
    #[kani::proof]
    fn sigset_with_implies_has() {
        let s = SigSet(kani::any());
        let sig: u8 = kani::any();
        kani::assume((1..=64).contains(&sig));
        assert!(s.with(sig).has(sig));
    }

    /// `with` never disturbs a *different* signal's membership.
    #[kani::proof]
    fn sigset_with_preserves_others() {
        let s = SigSet(kani::any());
        let (a, b): (u8, u8) = (kani::any(), kani::any());
        kani::assume((1..=64).contains(&a) && (1..=64).contains(&b) && a != b);
        assert_eq!(s.with(a).has(b), s.has(b));
    }

    /// `remove` clears exactly the target bit.
    #[kani::proof]
    fn sigset_remove_clears() {
        let mut s = SigSet(kani::any());
        let sig: u8 = kani::any();
        kani::assume((1..=64).contains(&sig));
        s.remove(sig);
        assert!(!s.has(sig));
    }
}
