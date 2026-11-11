//! M22 — assurance property tests for the M18–M21 additions.
//!
//! Randomized checks of the load-bearing invariants of the new
//! scheduler / signal / net-scope logic. These are the *sampled* form
//! of the M22 plan's Kani/TLA+ proofs: a Kani harness would discharge
//! them exhaustively over bounded inputs; here we hammer a large random
//! sample so a regression is caught today, with no proof-tool
//! dependency.

use risky_experiments::sched::{Action, Outcome, Scheduler};
use risky_experiments::signals::{Disposition, NoDelivery, SigSet, SignalState, sig};
use risky_runtime::{Cap, Caps, NetTarget};

struct Rng(u64);
impl Rng {
    fn new(s: u64) -> Self {
        Self(s | 1)
    }
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn range(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

// ---- Scheduler ------------------------------------------------------

fn random_program(r: &mut Rng, depth: u32) -> Vec<Action> {
    let n = 1 + r.range(5);
    let mut prog = Vec::new();
    for _ in 0..n {
        match r.range(if depth > 0 { 4 } else { 3 }) {
            0 => prog.push(Action::Compute(1 + r.range(50))),
            1 => prog.push(Action::Yield),
            2 => prog.push(Action::Compute(1 + r.range(20))),
            _ => prog.push(Action::Spawn {
                program: random_program(r, depth - 1),
                clear_tid: None,
            }),
        }
    }
    prog.push(Action::Exit { code: 0 });
    prog
}

#[test]
fn scheduler_is_deterministic_and_budget_is_exact() {
    for seed in 1..=3000u64 {
        let mut r = Rng::new(seed);
        let prog = random_program(&mut r, 2);
        let quantum = 1 + r.range(30);
        let budget = if r.range(2) == 0 {
            0
        } else {
            1 + r.range(2000)
        };

        // INVARIANT 1 — determinism: identical program + quantum + budget
        // produce an identical event trace and per-thread retirement.
        let mut a = Scheduler::new(prog.clone(), quantum, budget);
        let oa = a.run();
        let ta = a.trace().to_vec();
        let ra = a.per_thread_retired();

        let mut b = Scheduler::new(prog.clone(), quantum, budget);
        let ob = b.run();
        assert_eq!(oa, ob, "seed {seed}: outcome not deterministic");
        assert_eq!(ta, b.trace(), "seed {seed}: trace not deterministic");
        assert_eq!(
            ra,
            b.per_thread_retired(),
            "seed {seed}: retirement not deterministic"
        );

        // INVARIANT 2 — the global budget is never exceeded, and the
        // per-thread counts sum to the global count (no lost/double work).
        if budget != 0 {
            assert!(a.global_retired() <= budget, "seed {seed}: budget exceeded");
            if oa == Outcome::BudgetExhausted {
                assert_eq!(
                    a.global_retired(),
                    budget,
                    "seed {seed}: budget not exact at exhaustion"
                );
            }
        }
        let sum: u64 = ra.iter().map(|(_, n)| *n).sum();
        assert_eq!(
            sum,
            a.global_retired(),
            "seed {seed}: per-thread sum != global"
        );
    }
}

// ---- Signals --------------------------------------------------------

#[test]
fn signal_delivery_never_yields_a_blocked_signal() {
    // The core soundness property: next_delivery must NEVER deliver (or
    // request terminate for) a signal that is currently blocked.
    let catchable = [sig::SIGINT, sig::SIGSEGV, sig::SIGALRM, sig::SIGTERM];
    for seed in 1..=5000u64 {
        let mut r = Rng::new(seed);
        let mut s = SignalState::new();
        // Random handler installation.
        for &sg in &catchable {
            match r.range(3) {
                0 => {
                    s.sigaction(sg, Disposition::Ignore);
                }
                1 => {
                    s.sigaction(
                        sg,
                        Disposition::Handler {
                            pc: 0x1000 + sg as u64,
                            mask: SigSet::empty(),
                        },
                    );
                }
                _ => { /* leave Default */ }
            }
        }
        // Random blocked mask + raises.
        let mut mask = SigSet::empty();
        for &sg in &catchable {
            if r.range(2) == 0 {
                mask = mask.with(sg);
            }
        }
        s.set_mask(mask);
        for &sg in &catchable {
            if r.range(2) == 0 {
                s.raise(sg);
            }
        }

        // Drain deliveries; every result must respect the blocked mask.
        for _ in 0..8 {
            match s.next_delivery() {
                Ok(d) => {
                    assert!(
                        !s_blocked_at_delivery(&s, d.sig, mask),
                        "seed {seed}: delivered blocked signal {}",
                        d.sig
                    );
                }
                Err(NoDelivery::Terminate(sg)) => {
                    assert!(
                        !mask.has(sg),
                        "seed {seed}: terminate on blocked signal {sg}"
                    );
                }
                Err(NoDelivery::None) => break,
            }
        }
    }
}

// A delivered handler adds itself to the mask; so "was it blocked before
// this delivery" is: not in the caller's original mask. (Deliveries only
// happen for signals not in the mask that was in effect when chosen.)
fn s_blocked_at_delivery(_s: &SignalState, sig: u8, original_mask: SigSet) -> bool {
    original_mask.has(sig)
}

#[test]
fn sigreturn_restores_mask_after_nested_deliveries() {
    for seed in 1..=2000u64 {
        let mut r = Rng::new(seed);
        let mut s = SignalState::new();
        let base = if r.range(2) == 0 {
            SigSet::empty().with(sig::SIGTERM)
        } else {
            SigSet::empty()
        };
        s.set_mask(base);
        // Install a handler for SIGINT and deliver it.
        s.sigaction(
            sig::SIGINT,
            Disposition::Handler {
                pc: 0x2000,
                mask: SigSet::empty().with(sig::SIGALRM),
            },
        );
        s.raise(sig::SIGINT);
        if let Ok(_d) = s.next_delivery() {
            // During the handler SIGINT + SIGALRM added to the base mask.
            assert!(s.blocked().has(sig::SIGINT));
            assert!(s.blocked().has(sig::SIGALRM));
            // sigreturn must restore EXACTLY the base mask.
            s.sigreturn();
            assert_eq!(
                s.blocked(),
                base,
                "seed {seed}: sigreturn didn't restore base mask"
            );
        }
    }
}

// ---- Net scope ------------------------------------------------------

#[test]
fn allows_dial_matches_only_granted_targets() {
    let hosts = ["a.com", "b.com", "c.com"];
    let ports = [80u16, 443, 8080];
    for seed in 1..=4000u64 {
        let mut r = Rng::new(seed);
        // Grant a random subset of host:port pairs (or Any).
        let any = r.range(5) == 0;
        let mut dial = Vec::new();
        let mut granted = std::collections::HashSet::new();
        if any {
            dial.push(NetTarget::Any);
        } else {
            for h in hosts {
                for p in ports {
                    if r.range(3) == 0 {
                        dial.push(NetTarget::Host(h.into(), p));
                        granted.insert((h, p));
                    }
                }
            }
        }
        let caps = Caps::empty().grant(Cap::Net {
            dial,
            listen: vec![],
        });

        // INVARIANT: allows_dial is true iff Any OR (host,port) granted.
        for h in hosts {
            for p in ports {
                let expect = any || granted.contains(&(h, p));
                assert_eq!(
                    caps.allows_dial(h, p),
                    expect,
                    "seed {seed}: allows_dial({h},{p}) wrong"
                );
            }
        }
        // A host never granted is always denied (unless Any).
        assert_eq!(caps.allows_dial("never.com", 1), any);
    }
}
