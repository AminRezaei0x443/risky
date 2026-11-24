#!/usr/bin/env python3
"""Run the bench fixtures as fresh processes under Risky and other RV64 engines.

Each sample is one complete process: start, load the ELF, run to exit. The
guest's exit code must match Risky's reference interpreter for a sample to
count. Engines run round-robin, one process each per round, so a change in
CPU clock during the run affects every engine alike. Prints JSON with raw
samples and versions.

libriscv runs its threaded interpreter by default. With
--libriscv-binary-translation it is built with binary translation instead,
which compiles guest code with the host C compiler and caches the result in
/tmp/rvbintr-*; `libriscv-bintr` samples then run with that cache warm and
`libriscv-bintr-cold` samples delete it first. The script moves any cache files
that existed before it started into a temporary directory and restores them
when it finishes. Risky's CLI keeps no code cache between processes, so its JIT
samples are always cold.
"""
import argparse
import contextlib
import glob
import datetime
import json
import os
from pathlib import Path
import platform
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
import time

LAB = Path(__file__).resolve().parent
ROOT = LAB.parents[1]
FIXTURES = ["loop_int", "loop_branch", "memcpy", "fib", "sha256_1mib", "base64_decode", "string_scan"]
MEM = str(64 << 20)


def command(*args, cwd=ROOT):
    return subprocess.check_output(args, cwd=cwd, text=True).strip()


def locked_version(package):
    lock = (LAB / "Cargo.lock").read_text()
    match = re.search(r'name = "%s"\nversion = "([^"]+)"' % re.escape(package), lock)
    return match.group(1) if match else "unknown"


CACHE_GLOB = "/tmp/rvbintr-*"


def showdown_exit(out):
    """Guest exit code (low 8 bits) from a runtime_showdown RESULT line."""
    for pattern in (r"ret=(-?\d+)", r"outcome=Exited\((-?\d+)\)"):
        match = re.search(pattern, out)
        if match:
            return int(match.group(1)) & 0xFF
    return 0 if "exit=ok" in out else None


def clear_translation_cache():
    for path in glob.glob(CACHE_GLOB):
        if os.path.isfile(path):
            os.remove(path)


@contextlib.contextmanager
def preserved_translation_cache():
    """Move existing libriscv cache files aside and restore them afterwards."""
    saved = tempfile.mkdtemp(prefix="risky-saved-libriscv-cache-")
    existing = [path for path in glob.glob(CACHE_GLOB) if os.path.isfile(path)]
    for path in existing:
        shutil.move(path, saved)
    try:
        yield
    finally:
        clear_translation_cache()
        for name in os.listdir(saved):
            shutil.move(os.path.join(saved, name), "/tmp")
        os.rmdir(saved)


def main():
    with preserved_translation_cache():
        run()


def run():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--samples", type=int, default=10)
    parser.add_argument("--libriscv-binary-translation", action="store_true",
                        help="build libriscv with binary translation instead of its interpreter")
    parser.add_argument("--qemu", default=os.environ.get("QEMU_RISCV64") or shutil.which("qemu-riscv64"))
    args = parser.parse_args()
    if not args.qemu:
        parser.error("set --qemu or QEMU_RISCV64 to a qemu-riscv64 user-mode binary")

    env = {k: v for k, v in os.environ.items() if not k.startswith("RISKY_")}
    subprocess.run(["cargo", "build", "--locked", "--release", "-p", "risky-cli", "--features", "jit"],
                   cwd=ROOT, env=env, check=True, stdout=sys.stderr)
    bintr = args.libriscv_binary_translation
    subprocess.run(["cargo", "build", "--locked", "--release", "--manifest-path", str(LAB / "Cargo.toml"),
                    "--example", "runtime_showdown"]
                   + (["--features", "libriscv-binary-translation"] if bintr else []),
                   cwd=ROOT, env=env, check=True, stdout=sys.stderr)
    risky = ROOT / "target/release/risky"
    showdown = LAB / "target/release/examples/runtime_showdown"
    fixtures = ROOT / "elfs/bench/target/riscv64imac-unknown-none-elf/release"

    engines = {
        "risky-jit": lambda elf: [risky, "run", "--engine", "jit", elf],
        "risky-fast": lambda elf: [risky, "run", "--engine", "fast", elf],
        "qemu-user": lambda elf: [args.qemu, elf],
        **({"libriscv-bintr": lambda elf: [showdown, "libriscv", elf, MEM],
            "libriscv-bintr-cold": lambda elf: [showdown, "libriscv", elf, MEM]} if bintr else
           {"libriscv-interp": lambda elf: [showdown, "libriscv", elf, MEM]}),
        "ckb-vm-asm": lambda elf: [showdown, "ckb-asm", elf, MEM],
    }

    def guest_exit(name, result):
        if name.startswith("libriscv") or name == "ckb-vm-asm":
            return showdown_exit(result.stdout)
        return result.returncode

    rows = []
    for fixture in FIXTURES:
        elf = str(fixtures / fixture)
        expected = subprocess.run([risky, "run", "--engine", "ref", elf], capture_output=True).returncode
        names = list(engines)
        samples = {name: [] for name in names}
        errors = {}
        # Round-robin: every round starts each engine once, in a rotating
        # order, so a change in CPU clock affects all engines alike. The first
        # round is a discarded warm-up that also checks exit codes.
        for round_index in range(args.samples + 1):
            for k in range(len(names)):
                name = names[(round_index + k) % len(names)]
                if name in errors:
                    continue
                if name == "libriscv-bintr-cold":
                    clear_translation_cache()
                start = time.perf_counter_ns()
                result = subprocess.run(engines[name](elf), capture_output=True, text=True, timeout=300)
                elapsed = (time.perf_counter_ns() - start) / 1e6
                code = guest_exit(name, result)
                if code != expected:
                    errors[name] = f"exit {code}, expected {expected}: {result.stdout[-200:]}{result.stderr[-200:]}"
                elif round_index:
                    samples[name].append(round(elapsed, 3))
        for name in names:
            row = {"fixture": fixture, "engine": name}
            if name in errors:
                row["error"] = errors[name]
            else:
                row.update(samples_ms=samples[name], median_ms=statistics.median(samples[name]))
            rows.append(row)
            print(f"{fixture:14s} {name:20s} {row.get('median_ms', row.get('error'))}", file=sys.stderr)

    cpu = next((line.split(":", 1)[1].strip() for line in Path("/proc/cpuinfo").read_text().splitlines()
                if line.startswith("model name")), platform.processor())
    print(json.dumps({
        "recorded_at_utc": datetime.datetime.now(datetime.timezone.utc).isoformat(),
        "source_commit": command("git", "rev-parse", "HEAD"),
        "source_dirty": bool(command("git", "status", "--porcelain", "--untracked-files=no")),
        "rustc": command("rustc", "--version"), "platform": platform.platform(), "cpu": cpu,
        "versions": {
            "qemu-user": subprocess.run([args.qemu, "--version"], capture_output=True, text=True).stdout.splitlines()[0],
            "libriscv": locked_version("libriscv") + (" (binary translation)" if bintr else " (threaded interpreter)"),
            "ckb-vm": locked_version("ckb-vm"),
        },
        "measure": "fresh process per run, round-robin across engines, one discarded warm-up round; "
                   "Risky's JIT and libriscv translation start with no compiled code unless noted",
        "samples_per_configuration": args.samples,
        "results": rows,
    }, indent=2))


if __name__ == "__main__":
    main()
