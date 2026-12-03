//! Risky's reference interpreter against the Sail RISC-V model.
//!
//! [`generated`] holds one Rust function per Sail execution path of each
//! instruction form, produced by `tools/sail-equiv/gen.py` from Isla
//! traces of the Sail model. Each form's `check_*` function runs Risky's `step` on the same
//! inputs and requires every path that applies to agree with it. Under Kani
//! (`cargo kani -p risky-sail-equiv`) each form is proved for all values of
//! its immediate fields, registers, instruction address, and memory
//! contents; `cargo test` runs the same check on pseudo-random inputs.
//!
//! See `tools/sail-equiv/README.md` for what is covered and assumed.

pub mod check;
pub mod generated;
pub mod spec;

#[cfg(test)]
mod tests {
    use crate::check::Random;
    use crate::generated::FORMS;

    /// Every form on pseudo-random inputs, as a quick check of the
    /// generated specifications and of the harness.
    #[test]
    fn every_form_matches_on_random_inputs() {
        let samples = if cfg!(debug_assertions) { 2_000 } else { 20_000 };
        let mut min_accepted = usize::MAX;
        for (k, (name, check)) in FORMS.iter().enumerate() {
            let source = Random::new(0x5eed_0000 + k as u64);
            let accepted = (0..samples).filter(|_| check(&source)).count();
            min_accepted = min_accepted.min(accepted);
            // Memory forms reject addresses outside RAM; the rest of the
            // samples must still exercise them.
            assert!(accepted >= samples / 20, "{name}: only {accepted} of {samples} samples accepted");
        }
        eprintln!("fewest samples accepted for a form: {min_accepted} of {samples}");
    }
}

