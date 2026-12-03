//! Compare Risky's Linux system calls with real RV64 Linux.
//!
//! `scripts/linux-diff.sh` builds `tools/linux-diff/probe.c`, runs it as
//! PID 1 of an RV64 Linux kernel under QEMU, and saves its `@@` lines. This
//! test runs the same probe under Risky (`LinuxLike` with the fixture tree
//! mounted at `/data`) and compares the two line by line. Cases where Risky
//! intentionally differs are listed in `tools/linux-diff/deviations.tsv`; a
//! listed case that starts matching fails the test until its line is
//! removed, as for riscv-arch-test.
//!
//! Without `RISKY_LINUX_DIFF_PROBE` (the probe ELF) and
//! `RISKY_LINUX_DIFF_EXPECTED` (the Linux output) the test prints a skip
//! notice; set `RISKY_REQUIRE_LINUX_DIFF=1` (as CI does) to make that an
//! error. `RISKY_LINUX_DIFF_OUTPUT` saves Risky's output to a file.

#![cfg(feature = "linux")]

use risky_runtime::{Caps, Module, ModuleConfig, RunOutcome, Runtime, RuntimeConfig};
use risky_syscall::LinuxLike;
use risky_syscall::vfs_v2::{HostDirFs, MountTable};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The tree the probe expects at `/data`. Keep in sync with
/// `tools/linux-diff/initramfs.py`.
fn fixture(dir: &Path) {
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir.join("dir")).unwrap();
    std::fs::write(dir.join("hello.txt"), "hello world\n").unwrap();
    std::fs::write(dir.join("empty"), "").unwrap();
    std::fs::write(dir.join("dir/a.txt"), "a").unwrap();
    std::fs::write(dir.join("dir/b.txt"), "b").unwrap();
    // Linux creates files with mode 0666 & ~umask; set the umask it uses so
    // host-side file modes are the same.
    use std::os::unix::fs::PermissionsExt;
    for f in ["hello.txt", "empty", "dir/a.txt", "dir/b.txt"] {
        std::fs::set_permissions(dir.join(f), std::fs::Permissions::from_mode(0o644)).unwrap();
    }
}

/// `case -> rest of line` for every `@@ case rest` line.
fn cases(text: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for line in text.lines() {
        let Some(rest) = line.trim_end_matches('\r').strip_prefix("@@ ") else { continue };
        let (case, value) = rest.split_once(' ').unwrap_or((rest, ""));
        assert!(out.insert(case.to_string(), value.to_string()).is_none(), "duplicate case {case}");
    }
    out
}

fn deviations() -> BTreeMap<String, String> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/linux-diff/deviations.tsv");
    let text = std::fs::read_to_string(&path).unwrap();
    text.lines()
        .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
        .map(|l| {
            let (case, reason) = l.split_once('\t').unwrap_or_else(|| panic!("bad line: {l}"));
            (case.to_string(), reason.to_string())
        })
        .collect()
}

#[test]
fn system_calls_match_linux() {
    let (Some(probe), Some(expected)) =
        (std::env::var_os("RISKY_LINUX_DIFF_PROBE"), std::env::var_os("RISKY_LINUX_DIFF_EXPECTED"))
    else {
        let msg = "skip: RISKY_LINUX_DIFF_PROBE and RISKY_LINUX_DIFF_EXPECTED not set (run scripts/linux-diff.sh)";
        assert!(std::env::var_os("RISKY_REQUIRE_LINUX_DIFF").is_none(), "{msg}");
        eprintln!("{msg}");
        return;
    };
    let dir: PathBuf = std::env::temp_dir().join(format!("risky-linux-diff-{}", std::process::id()));
    fixture(&dir);
    let module = Module::from_elf(std::fs::read(probe).unwrap(), &ModuleConfig::new()).unwrap();
    let fs = MountTable::new().mount("/data", HostDirFs::new(&dir).unwrap().writable(true));
    let mut handler = LinuxLike::new().with_vfs(fs);
    handler.passthrough_io = false;
    let cfg = RuntimeConfig::default().with_caps(Caps::permissive_legacy());
    let mut rt = Runtime::instantiate_with(&module, cfg, handler).unwrap();
    let outcome = rt.run();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(matches!(outcome, RunOutcome::Exited(0)), "probe: {outcome:?}");
    let ours = String::from_utf8_lossy(&rt.syscalls.captured_stdout).into_owned();
    if let Some(path) = std::env::var_os("RISKY_LINUX_DIFF_OUTPUT") {
        std::fs::write(path, &ours).unwrap();
    }

    let linux = cases(&std::fs::read_to_string(expected).unwrap());
    let risky = cases(&ours);
    let known = deviations();
    assert!(linux.contains_key("done"), "the Linux run did not finish");
    let mut problems = Vec::new();
    for (case, want) in &linux {
        match (risky.get(case), known.get(case)) {
            (None, _) => problems.push(format!("{case}: missing from Risky's output")),
            (Some(got), None) if got != want => problems.push(format!("{case}: Linux `{want}`, Risky `{got}`")),
            (Some(got), Some(_)) if got == want => {
                problems.push(format!("{case}: listed in deviations.tsv but now matches Linux (`{got}`); remove it"))
            }
            _ => {}
        }
    }
    for case in risky.keys().filter(|c| !linux.contains_key(*c)) {
        problems.push(format!("{case}: missing from Linux's output"));
    }
    for case in known.keys().filter(|c| !linux.contains_key(*c)) {
        problems.push(format!("{case}: listed in deviations.tsv but not a probe case"));
    }
    let matching = linux.len() - known.len();
    eprintln!("linux-diff: {} cases, {matching} match Linux, {} known deviations", linux.len(), known.len());
    assert!(problems.is_empty(), "linux-diff:\n  {}", problems.join("\n  "));
}
