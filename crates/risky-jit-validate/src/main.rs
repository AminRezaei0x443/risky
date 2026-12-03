//! `risky-jit-validate [--z3 PATH] [--random N] [--seed S] [--pc ADDR]... [ELF...]`
//!
//! Validates the JIT's IR path with Z3 on `N` random blocks (default 2000)
//! and on every block of each ELF file (only those starting at the `--pc`
//! addresses, if given), prints a summary, and exits with
//! status 1 if any block fails. The Z3 binary is `--z3`, else `$RISKY_Z3`,
//! else `z3` on the `PATH`.

use risky_jit_validate::random::{Rng, random_alu_block, random_block};
use risky_jit_validate::{Candidate, Verdict, elf_blocks, validate};
use std::collections::BTreeMap;

fn main() {
    let mut args = std::env::args().skip(1);
    let mut z3 = std::env::var("RISKY_Z3").unwrap_or_else(|_| "z3".to_string());
    let mut random = 2000u64;
    let mut seed = 0x5eed_2026u64;
    let mut elfs = Vec::new();
    let mut pcs: Vec<u64> = Vec::new();
    while let Some(a) = args.next() {
        let mut value = |name: &str| args.next().unwrap_or_else(|| panic!("{name} needs a value"));
        match a.as_str() {
            "--z3" => z3 = value("--z3"),
            "--random" => random = value("--random").parse().expect("--random N"),
            "--seed" => seed = value("--seed").parse().expect("--seed S"),
            "--pc" => {
                let v = value("--pc");
                let v = v.strip_prefix("0x").map_or_else(|| v.parse(), |h| u64::from_str_radix(h, 16));
                pcs.push(v.expect("--pc ADDR"));
            }
            _ => elfs.push(a),
        }
    }

    let mut sets: Vec<(String, Vec<Candidate>)> = Vec::new();
    let mut rng = Rng::new(seed);
    sets.push((format!("random (seed {seed})"), (0..random).map(|_| Candidate::from_block(&random_block(&mut rng))).collect()));
    sets.push((
        format!("random arithmetic (seed {seed})"),
        (0..random).map(|_| Candidate::from_block(&random_alu_block(&mut rng))).collect(),
    ));
    for path in elfs {
        let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
        let mut blocks = elf_blocks(&bytes).unwrap_or_else(|e| panic!("{path}: {e:?}"));
        if !pcs.is_empty() {
            blocks.retain(|c| pcs.contains(&c.jit.body.first().map_or(c.jit.term.0, |b| b.0)));
        }
        sets.push((path, blocks));
    }

    let mut failed = false;
    for (name, candidates) in sets {
        let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
        let mut paths = 0;
        // One Z3 process per chunk, several at a time.
        let chunks: Vec<&[Candidate]> = candidates.chunks(250).collect();
        let workers = std::thread::available_parallelism().map_or(4, |n| n.get());
        let mut results: Vec<Vec<Verdict>> = Vec::with_capacity(chunks.len());
        for group in chunks.chunks(workers) {
            let done: Vec<Vec<Verdict>> = std::thread::scope(|s| {
                let handles: Vec<_> = group.iter().map(|chunk| s.spawn(|| validate(&z3, chunk))).collect();
                handles
                    .into_iter()
                    .map(|h| h.join().expect("worker").unwrap_or_else(|e| panic!("z3 ({z3}): {e}")))
                    .collect()
            });
            results.extend(done);
        }
        for (chunk, verdicts) in chunks.iter().zip(results) {
            for (c, v) in chunk.iter().zip(verdicts) {
                let key = match &v {
                    Verdict::NotLowered => "not lowered",
                    Verdict::Unsupported(_) => "outside the guest semantics",
                    Verdict::Equivalent { native_paths: 0 } => "equivalent",
                    Verdict::Equivalent { native_paths } => {
                        paths += native_paths;
                        "equivalent, with the x86-64 code"
                    }
                    Verdict::Mismatch { .. } | Verdict::Differs { .. } => {
                        failed = true;
                        eprintln!("FAIL {name}: {v:?}\n  {c:?}");
                        "FAILED"
                    }
                };
                *counts.entry(key).or_default() += 1;
            }
        }
        let summary: Vec<String> = counts.iter().map(|(k, n)| format!("{n} {k}")).collect();
        println!("{name}: {} blocks: {} ({paths} x86-64 paths)", candidates.len(), summary.join(", "));
    }
    if failed {
        std::process::exit(1);
    }
}
