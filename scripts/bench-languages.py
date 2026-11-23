#!/usr/bin/env python3
"""Measure fresh-process language examples; emit raw samples and metadata as JSON."""
import argparse
import datetime
import hashlib
import json
import os
from pathlib import Path
import platform
import statistics
import subprocess
import sys
import time

ROOT = Path(__file__).resolve().parents[1]
EXPECTED = {"requests": 3, "total_ms": 84, "slowest_route": "/api/search"}


def command(*args):
    return subprocess.check_output(args, cwd=ROOT, text=True).strip()


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def source_digest():
    paths = {ROOT / "Cargo.toml", ROOT / "Cargo.lock", Path(__file__).resolve()}
    for pattern in ("crates/**/*.rs", "crates/**/Cargo.toml", "crates/**/examples/**/*.py", "crates/**/examples/**/*.js"):
        paths.update(ROOT.glob(pattern))
    state = hashlib.sha256()
    for path in sorted(paths):
        state.update(str(path.relative_to(ROOT)).encode() + b"\0" + path.read_bytes() + b"\0")
    return state.hexdigest()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--samples", type=int, default=5)
    args = parser.parse_args()
    if args.samples < 2:
        parser.error("use at least two samples")
    guests = {"python": ROOT / "elfs/cpython/python-rv64", "javascript": ROOT / "elfs/runtimes/qjs"}
    for name, path in guests.items():
        if not path.is_file():
            parser.error(f"missing {name} guest: {path}; follow examples/{name}/README.md")
    env = {k: v for k, v in os.environ.items() if not k.startswith("RISKY_")}
    env["CARGO_TARGET_DIR"] = str(ROOT / "target")
    rows = []
    for features, engine in (("linux", "fast"), ("linux,jit", "jit")):
        if engine == "jit" and platform.machine() not in ("x86_64", "aarch64", "arm64"):
            continue
        subprocess.run([
            "cargo", "build", "--locked", "--release", "-p", "risky-runtime",
            "--no-default-features", "--features", features,
            "--example", "python", "--example", "javascript",
        ], cwd=ROOT, env=env, check=True, stdout=sys.stderr)
        for language in guests:
            samples = []
            for iteration in range(args.samples + 1):
                start = time.perf_counter_ns()
                result = subprocess.run([str(ROOT / "target/release/examples" / language)],
                                        cwd=ROOT, env=env, capture_output=True, text=True, timeout=60)
                elapsed_ms = (time.perf_counter_ns() - start) / 1_000_000
                if result.returncode != 0:
                    raise RuntimeError(f"{language}/{engine}: {result.stderr}")
                if json.loads(result.stdout) != EXPECTED:
                    raise RuntimeError(f"unexpected output: {result.stdout}")
                if iteration:  # Discard one fresh-process warmup per configuration.
                    samples.append(round(elapsed_ms, 3))
            rows.append({"language": language, "engine": engine, "features": features,
                         "samples_ms": samples, "median_ms": statistics.median(samples)})
    cpu = platform.processor()
    if Path("/proc/cpuinfo").exists():
        cpu = next((line.split(":", 1)[1].strip() for line in Path("/proc/cpuinfo").read_text().splitlines()
                    if line.startswith("model name")), cpu)
    print(json.dumps({
        "recorded_at_utc": datetime.datetime.now(datetime.timezone.utc).isoformat(),
        "source_commit": command("git", "rev-parse", "HEAD"),
        "source_dirty": bool(command("git", "status", "--porcelain", "--untracked-files=no")),
        "source_sha256": source_digest(),
        "rustc": command("rustc", "--version"), "platform": platform.platform(), "cpu": cpu,
        "guest_sha256": {name: digest(path) for name, path in guests.items()},
        "measurement": "fresh-process wall time including ELF read/decode, arena setup, language startup, report, and exit; build excluded",
        "warmup_processes_per_configuration": 1, "cpu_pinned": False,
        "persistent_native_cache": False, "results": rows,
    }, indent=2))


if __name__ == "__main__":
    main()
