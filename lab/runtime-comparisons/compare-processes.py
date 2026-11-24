#!/usr/bin/env python3
"""Run the bench fixtures as fresh processes under Risky and other RV64 engines.

Each sample is one complete process: start, load the ELF, run to exit. The
guest's exit code must match Risky's reference interpreter for a sample to
count. For the engines driven through `runtime_showdown`, the script also
records the execution time that harness reports, which excludes process
start and machine construction. Prints JSON with raw samples and versions.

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
    libriscv = "libriscv-bintr" if bintr else "libriscv-interp"
    showdown_engines = {"risky-fast-inproc": "risky-fast", "risky-jit-inproc": "risky-jit",
                        libriscv: "libriscv", "ckb-vm-asm": "ckb-asm"}

    def guest_exit(name, result):
        if name.startswith("libriscv") or name == "ckb-vm-asm":
            match = re.search(r"ret=(-?\d+)", result.stdout)
            return int(match.group(1)) & 0xFF if match else None
        return result.returncode

    rows = []
    for fixture in FIXTURES:
        elf = str(fixtures / fixture)
        reference = subprocess.run([risky, "run", "--engine", "ref", elf], capture_output=True, text=True)
        expected = reference.returncode
        for name, argv in engines.items():
            samples, mismatch = [], None
            for iteration in range(args.samples + 1):
                if name == "libriscv-bintr-cold":
                    clear_translation_cache()
                start = time.perf_counter_ns()
                result = subprocess.run(argv(elf), capture_output=True, text=True, timeout=300)
                elapsed = (time.perf_counter_ns() - start) / 1e6
                code = guest_exit(name, result)
                if code != expected:
                    mismatch = f"exit {code}, expected {expected}: {result.stdout[-200:]}{result.stderr[-200:]}"
                    break
                if iteration:
                    samples.append(round(elapsed, 3))
            row = {"fixture": fixture, "engine": name, "measure": "process"}
            if mismatch:
                row["error"] = mismatch
            else:
                row.update(samples_ms=samples, median_ms=statistics.median(samples))
            rows.append(row)
            print(f"{fixture:14s} {name:12s} {row.get('median_ms', row.get('error'))}", file=sys.stderr)
        for label, engine in showdown_engines.items():
            samples = []
            for iteration in range(args.samples + 1):
                out = subprocess.run([showdown, engine, elf, MEM], capture_output=True, text=True, timeout=300).stdout
                match = re.search(r"wall_ms=([0-9.]+)", out)
                # Count only runs that exited with the reference exit code.
                ok = showdown_exit(out) == expected
                if not match or not ok:
                    break
                if iteration:
                    samples.append(float(match.group(1)))
            if len(samples) == args.samples:
                rows.append({"fixture": fixture, "engine": label, "measure": "execution",
                             "samples_ms": samples, "median_ms": statistics.median(samples)})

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
        "measures": {
            "process": "wall time of one fresh process: start, load, run to exit; one discarded warmup",
            "libriscv-bintr-cold": "process samples with libriscv's /tmp/rvbintr-* translation cache deleted first",
            "execution": "time reported by runtime_showdown for running an already constructed machine",
        },
        "samples_per_configuration": args.samples,
        "results": rows,
    }, indent=2))


if __name__ == "__main__":
    main()
