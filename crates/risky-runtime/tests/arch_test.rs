//! riscv-arch-test signature conformance.
//!
//! `scripts/build-arch-tests.sh` compiles the pinned riscv-arch-test 3.10.0
//! suites that apply to Risky's RV64IMAFDC_Zicsr_Zifencei userspace profile
//! against `tools/arch-test/env`, then runs each ELF on Sail RISC-V 0.16 to
//! record its reference signature. This test runs every ELF on every engine,
//! waits for the `tohost` pass signal, and compares the
//! `begin_signature..end_signature` region with Sail's word by word.
//!
//! Known deviations are listed in `tools/arch-test/known-deviations.tsv` and
//! checked exactly: a listed test must still fail on the listed engines, and
//! a listed test that now matches Sail fails the run until its line is
//! removed. Any other mismatch is an unexpected failure.
//!
//! Without the corpus the test prints a skip notice and passes; set
//! `RISKY_REQUIRE_ARCH_TEST=1` (as CI does) to make a missing or partial
//! corpus an error. Set `RISKY_ARCH_TEST_ALL_WORDS=1` to print every
//! differing signature word instead of the first eight, and
//! `RISKY_ARCH_TEST_SHOW_KNOWN=1` to print the known deviations as well.

use risky_runtime::{Module, ModuleConfig, RunMode, RunOutcome, Runtime, RuntimeConfig};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Engine {
    Reference,
    Predecoded,
    #[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
    Jit,
}

impl Engine {
    const ALL: &[Engine] = &[
        Engine::Reference,
        Engine::Predecoded,
        #[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
        Engine::Jit,
    ];

    fn name(self) -> &'static str {
        match self {
            Engine::Reference => "reference",
            Engine::Predecoded => "predecoded",
            #[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
            Engine::Jit => "jit",
        }
    }
}

/// Suites and their sizes at the pinned revision, after
/// `tools/arch-test/exclusions.tsv`.
const SUITES: &[(&str, usize)] = &[
    ("I", 51),
    ("M", 13),
    ("A", 18),
    ("C", 34),
    ("F", 360),
    ("D", 706),
    ("Zifencei", 1),
];

const ENGINE_NAMES: &[&str] = &["reference", "predecoded", "jit"];
const CATEGORIES: &[&str] = &[
    "rounding-mode",
    "fflags",
    "fma-signed-zero",
    "self-modifying-code",
];

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn corpus_dir() -> PathBuf {
    repo_root().join(".local/arch-test")
}

fn env_flag(name: &str) -> bool {
    std::env::var(name).as_deref() == Ok("1")
}

/// `suite -> test names` from the build manifest, or empty without a corpus.
fn manifest() -> BTreeMap<String, Vec<String>> {
    let mut suites: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let Ok(text) = fs::read_to_string(corpus_dir().join("manifest.tsv")) else {
        return suites;
    };
    for line in text.lines() {
        let mut fields = line.split('\t');
        let (Some(suite), Some(name)) = (fields.next(), fields.next()) else {
            panic!("malformed manifest line {line:?}");
        };
        suites
            .entry(suite.to_string())
            .or_default()
            .push(name.to_string());
    }
    suites
}

struct Deviation {
    engines: BTreeSet<&'static str>,
    category: String,
}

/// `(suite, test) -> deviation` from `tools/arch-test/known-deviations.tsv`.
fn known_deviations() -> BTreeMap<(String, String), Deviation> {
    let path = repo_root().join("tools/arch-test/known-deviations.tsv");
    let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let mut deviations = BTreeMap::new();
    for (index, line) in text.lines().enumerate() {
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        let at = format!("{}:{}", path.display(), index + 1);
        let fields: Vec<&str> = line.split('\t').collect();
        let [suite, test, engines, category, reason] = fields[..] else {
            panic!("{at}: expected 5 tab-separated columns");
        };
        assert!(!reason.trim().is_empty(), "{at}: missing reason");
        for category in category.split(',') {
            assert!(
                CATEGORIES.contains(&category),
                "{at}: unknown category {category:?}"
            );
        }
        let engines = if engines == "all" {
            ENGINE_NAMES.iter().copied().collect()
        } else {
            engines
                .split(',')
                .map(|e| {
                    *ENGINE_NAMES
                        .iter()
                        .find(|known| **known == e)
                        .unwrap_or_else(|| panic!("{at}: unknown engine {e:?}"))
                })
                .collect()
        };
        let previous = deviations.insert(
            (suite.to_string(), test.to_string()),
            Deviation {
                engines,
                category: category.to_string(),
            },
        );
        assert!(
            previous.is_none(),
            "{at}: duplicate entry for {suite}/{test}"
        );
    }
    deviations
}

fn read_signature(path: &Path) -> Result<Vec<u64>, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    text.lines()
        .map(|line| u64::from_str_radix(line.trim(), 16).map_err(|e| format!("{line:?}: {e}")))
        .collect()
}

fn run_one(elf: &Path, reference: &Path, engine: Engine) -> Result<(), String> {
    let expected = read_signature(reference)?;
    let bytes = fs::read(elf).map_err(|e| format!("read: {e}"))?;
    let module = Module::from_elf(bytes, &ModuleConfig::new()).map_err(|e| format!("load: {e}"))?;
    let symbol = |name: &str| module.symbol(name).ok_or(format!("no `{name}` symbol"));
    let (begin, end, tohost) = (
        symbol("begin_signature")?,
        symbol("end_signature")?,
        symbol("tohost")?,
    );
    let len = usize::try_from(end - begin).unwrap();
    if len != expected.len() * 8 {
        return Err(format!(
            "signature is {len} bytes but the reference has {} words",
            expected.len()
        ));
    }

    let mut config = RuntimeConfig {
        mem_base: 0x8000_0000,
        mem_size: 8 * 1024 * 1024,
        linux_stack: false,
        mode: RunMode::TestRunner {
            tohost_addr: tohost,
        },
        ..RuntimeConfig::default()
    };
    config.limits.instruction_limit = 20_000_000;
    let mut rt = Runtime::instantiate(&module, config).map_err(|e| format!("instantiate: {e}"))?;
    let outcome = match engine {
        Engine::Reference => rt.run(),
        Engine::Predecoded => rt.run_fast(),
        #[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
        Engine::Jit => rt.run_jit(),
    };
    match outcome {
        RunOutcome::TestSignal { raw: 1 } => {}
        RunOutcome::TestSignal { raw } => return Err(format!("tohost = {raw:#x}")),
        other => return Err(format!("did not reach RVMODEL_HALT: {other:?}")),
    }

    let actual = rt
        .mem()
        .read_bytes_unchecked(begin, len)
        .map_err(|e| format!("read signature: {e:?}"))?;
    let mismatches: Vec<String> = actual
        .as_chunks::<8>()
        .0
        .iter()
        .map(|word| u64::from_le_bytes(*word))
        .zip(&expected)
        .enumerate()
        .filter(|(_, (actual, expected))| actual != *expected)
        .map(|(index, (actual, expected))| {
            format!(
                "word {index} @ {:#x}: expected {expected:016x}, got {actual:016x}",
                begin + 8 * index as u64
            )
        })
        .collect();
    if mismatches.is_empty() {
        return Ok(());
    }
    let shown = if env_flag("RISKY_ARCH_TEST_ALL_WORDS") {
        mismatches.len()
    } else {
        mismatches.len().min(8)
    };
    Err(format!(
        "{} of {} signature words differ\n      {}{}",
        mismatches.len(),
        expected.len(),
        mismatches[..shown].join("\n      "),
        if mismatches.len() > shown {
            "\n      ..."
        } else {
            ""
        }
    ))
}

#[derive(Default)]
struct SuiteReport {
    pass: usize,
    known: Vec<String>,
    unexpected: Vec<String>,
    fixed_but_listed: Vec<String>,
}

fn run_suite(
    suite: &str,
    tests: &[String],
    engine: Engine,
    deviations: &BTreeMap<(String, String), Deviation>,
) -> SuiteReport {
    let dir = corpus_dir().join(suite);
    let mut report = SuiteReport::default();
    for name in tests {
        let result = run_one(
            &dir.join(format!("{name}.elf")),
            &dir.join(format!("{name}.signature")),
            engine,
        );
        let listed = deviations
            .get(&(suite.to_string(), name.clone()))
            .filter(|d| d.engines.contains(engine.name()));
        match (result, listed) {
            (Ok(()), None) => report.pass += 1,
            (Ok(()), Some(_)) => report.fixed_but_listed.push(name.clone()),
            (Err(reason), Some(d)) => report
                .known
                .push(format!("{name} [{}]: {reason}", d.category)),
            (Err(reason), None) => report.unexpected.push(format!("{name}: {reason}")),
        }
    }
    report
}

#[test]
fn signatures_match_sail() {
    let manifest = manifest();
    let deviations = known_deviations();
    let required = env_flag("RISKY_REQUIRE_ARCH_TEST");
    for (suite, count) in SUITES {
        let found = manifest.get(*suite).map_or(0, Vec::len);
        if required {
            assert_eq!(
                found, *count,
                "arch-test {suite}: build the pinned corpus with scripts/build-arch-tests.sh"
            );
        }
    }
    if manifest.is_empty() {
        eprintln!("skip: arch-test: no corpus in {}", corpus_dir().display());
        return;
    }
    assert!(
        manifest.keys().all(|s| SUITES.iter().any(|(k, _)| k == s)),
        "manifest has suites outside {SUITES:?}"
    );
    let stale: Vec<String> = deviations
        .keys()
        .filter(|(suite, test)| !manifest.get(suite).is_some_and(|t| t.contains(test)))
        .map(|(suite, test)| format!("{suite}/{test}"))
        .collect();
    assert!(
        stale.is_empty(),
        "known-deviations.tsv lists tests that are not in the corpus: {stale:?}"
    );

    let reports: Vec<((&str, Engine), SuiteReport)> = std::thread::scope(|scope| {
        let handles: Vec<_> = SUITES
            .iter()
            .filter(|(suite, _)| manifest.contains_key(*suite))
            .flat_map(|(suite, _)| Engine::ALL.iter().map(move |engine| (*suite, *engine)))
            .map(|(suite, engine)| {
                let tests = &manifest[suite];
                let deviations = &deviations;
                let handle = scope.spawn(move || run_suite(suite, tests, engine, deviations));
                ((suite, engine), handle)
            })
            .collect();
        handles
            .into_iter()
            .map(|(key, handle)| (key, handle.join().unwrap()))
            .collect()
    });

    let mut unexpected = 0;
    let mut fixed = 0;
    for ((suite, engine), report) in &reports {
        if !report.known.is_empty() && env_flag("RISKY_ARCH_TEST_SHOW_KNOWN") {
            eprintln!("\n{suite} [{}] known deviations:", engine.name());
            for line in &report.known {
                eprintln!("  {line}");
            }
        }
        if !report.unexpected.is_empty() {
            eprintln!("\n{suite} [{}] UNEXPECTED FAILURES:", engine.name());
            for line in &report.unexpected {
                eprintln!("  {line}");
            }
        }
        if !report.fixed_but_listed.is_empty() {
            eprintln!(
                "\n{suite} [{}] FIXED BUT LISTED (now match Sail; remove their lines from \
                 tools/arch-test/known-deviations.tsv, or narrow the engine column):",
                engine.name()
            );
            for name in &report.fixed_but_listed {
                eprintln!("  {name}");
            }
        }
        unexpected += report.unexpected.len();
        fixed += report.fixed_but_listed.len();
    }

    eprintln!(
        "\narch-test summary (riscv-arch-test 3.10.0 vs Sail 0.16):\n  {:<9} {:<11} {:>5} {:>5} {:>6} {:>11} {:>17}",
        "suite", "engine", "tests", "pass", "known", "unexpected", "fixed-but-listed"
    );
    for ((suite, engine), r) in &reports {
        eprintln!(
            "  {:<9} {:<11} {:>5} {:>5} {:>6} {:>11} {:>17}",
            suite,
            engine.name(),
            manifest[*suite].len(),
            r.pass,
            r.known.len(),
            r.unexpected.len(),
            r.fixed_but_listed.len()
        );
    }
    assert!(
        unexpected == 0 && fixed == 0,
        "arch-test: {unexpected} unexpected failure(s), {fixed} fixed-but-listed deviation(s)"
    );
}
