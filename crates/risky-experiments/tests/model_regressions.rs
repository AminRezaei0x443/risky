//! Regression tests for scheduler budget resumption and gas-meter overflow.

use risky_experiments::gas::GasMeter;
use risky_experiments::sched::{Action, Outcome, Scheduler, Tid};

#[test]
fn budget_exhaustion_keeps_the_interrupted_thread() {
    // Two threads; the budget runs out in the middle of the main thread's
    // compute. Earlier the interrupted thread was dropped from the run queue,
    // so raising the budget could never finish it.
    let mut sched = Scheduler::new(
        vec![
            Action::Spawn { program: vec![Action::Compute(30), Action::Exit { code: 0 }], clear_tid: None },
            Action::Compute(40),
            Action::Compute(40),
            Action::Exit { code: 5 },
        ],
        1_000,
        60,
    );
    assert_eq!(sched.run(), Outcome::BudgetExhausted);
    assert_eq!(sched.run(), Outcome::BudgetExhausted, "no budget, no progress");
    sched.set_budget(0);
    assert_eq!(sched.run(), Outcome::AllExited(5));
    assert_eq!(sched.global_retired(), 110);
    assert_eq!(sched.per_thread_retired(), vec![(Tid(1), 80), (Tid(2), 30)]);
}

#[test]
fn gas_charge_fails_closed_on_overflow() {
    let mut limited = GasMeter::new(u64::MAX);
    limited.charge(u64::MAX - 1).unwrap();
    assert!(limited.charge(2).is_err(), "used + cost overflows u64");
    assert_eq!(limited.used(), u64::MAX - 1, "a failed charge leaves the meter unchanged");

    let mut unlimited = GasMeter::new(0);
    unlimited.charge(u64::MAX).unwrap();
    assert!(unlimited.charge(1).is_err(), "even an unlimited meter refuses to wrap");
    assert_eq!(unlimited.used(), u64::MAX);
}

#[test]
fn gas_charge_exact_limit_is_allowed() {
    let mut meter = GasMeter::new(10);
    meter.charge(10).unwrap();
    assert!(meter.charge(1).is_err());
    assert_eq!(meter.remaining(), 0);
}
