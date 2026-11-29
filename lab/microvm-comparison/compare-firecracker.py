#!/usr/bin/env python3
"""Compare starting a Firecracker microVM with starting a Risky guest.

Both run the same tiny workload: print one line and exit. Firecracker boots its
CI guest kernel with an initramfs whose /init is a static x86-64 program that
prints and reboots, which ends the Firecracker process. Risky runs the `hello`
RV64 fixture through the `risky` CLI.

Measured per run, as fresh processes in round-robin order:
- wall time from process start to exit;
- peak RSS of the process, measured in separate runs with /usr/bin/time;
- for Firecracker, also restoring a snapshot of a booted guest: process start
  until the snapshot-load request returns with the VM resumed.

Needs read-write access to /dev/kvm, gcc with static libc, curl, and network
access to download pinned artifacts (verified by SHA-256) into --work.
Prints JSON.
"""
import argparse
import datetime
import gzip
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import socket
import statistics
import subprocess
import sys
import time
import urllib.request

ROOT = Path(__file__).resolve().parents[2]
FIRECRACKER = "v1.18.0"
ARTIFACTS = {
    "firecracker.tgz": (
        f"https://github.com/firecracker-microvm/firecracker/releases/download/{FIRECRACKER}/"
        f"firecracker-{FIRECRACKER}-x86_64.tgz",
        "1ac8eec866dd5eea14efecf6323e22b23eea24054545338a5b34bc5bca6623cd",
    ),
    "vmlinux": (
        "https://s3.amazonaws.com/spec.ccfc.min/firecracker-ci/v1.15/x86_64/vmlinux-6.1.155",
        "e20e46d0c36c55c0d1014eb20576171b3f3d922260d9f792017aeff53af3d4f2",
    ),
}
# Firecracker's recommended minimal boot options: no PCI, no modules, one
# UART, and no i8042 keyboard probing. `reboot=k` makes a guest reboot end
# the VMM process.
BOOT_ARGS = ("console=ttyS0 reboot=k panic=1 pci=off nomodule 8250.nr_uarts=1 "
             "i8042.noaux i8042.nomux i8042.nopnp i8042.dumbkbd quiet")
MEM_MIB = 128

INIT_C = r"""
#include <fcntl.h>
#include <sys/reboot.h>
#include <termios.h>
#include <unistd.h>
int main(int argc, char **argv) {
    int fd = open("/dev/console", O_WRONLY);
    if (fd < 0) fd = 1;
    static const char msg[] = "hello from the microVM\n";
    if (write(fd, msg, sizeof msg - 1) < 0) return 1;
    tcdrain(fd); /* let the serial console finish sending before reboot */
#ifdef WAIT_FOR_SNAPSHOT
    for (;;) pause();
#endif
    reboot(RB_AUTOBOOT);
    return 0;
}
"""


def fetch(work, name):
    url, sha = ARTIFACTS[name]
    path = work / name
    if not path.exists():
        with urllib.request.urlopen(url) as response:
            path.write_bytes(response.read())
    digest = hashlib.sha256(path.read_bytes()).hexdigest()
    if digest != sha:
        path.unlink()
        sys.exit(f"{name}: sha256 {digest} does not match pinned {sha}")
    return path


def cpio_newc(entries):
    """Build a newc cpio archive; device nodes need no root this way."""
    out = b""
    for ino, (name, mode, data, rdev) in enumerate(entries + [("TRAILER!!!", 0, b"", (0, 0))], 1):
        namez = name.encode() + b"\0"
        fields = [ino, mode, 0, 0, 1, 0, len(data), 0, 0, rdev[0], rdev[1], len(namez), 0]
        out += b"070701" + "".join(f"{v:08X}" for v in fields).encode() + namez
        out += b"\0" * (-len(out) % 4) + data
        out += b"\0" * (-len(out) % 4)
    return out


def build_initramfs(work, name, defines):
    source = work / "init.c"
    source.write_text(INIT_C)
    binary = work / f"{name}.init"
    subprocess.run(["gcc", "-static", "-O2", *defines, "-o", binary, source], check=True)
    archive = cpio_newc([
        ("dev", 0o040755, b"", (0, 0)),
        ("dev/console", 0o020600, b"", (5, 1)),
        ("init", 0o100755, binary.read_bytes(), (0, 0)),
    ])
    path = work / f"{name}.cpio.gz"
    path.write_bytes(gzip.compress(archive, compresslevel=9))
    return path


def timed(argv):
    """Run a process; return (wall ms, stdout, exit code)."""
    start = time.perf_counter()
    result = subprocess.run(argv, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    wall = (time.perf_counter() - start) * 1000
    return wall, result.stdout.decode(errors="replace"), result.returncode


def peak_rss_kib(argv, work):
    """Peak RSS of a process measured by /usr/bin/time. Measuring from this
    script would count the Python parent's pages, which the forked child holds
    until it calls exec."""
    out = work / "rss.txt"
    subprocess.run(["/usr/bin/time", "-f", "%M", "-o", out, *map(str, argv)],
                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=True)
    return int(out.read_text().split()[-1])


def api(sock_path, method, path, body):
    """Minimal HTTP/1.1 request over Firecracker's API socket."""
    payload = json.dumps(body).encode()
    request = (f"{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n"
               f"Content-Length: {len(payload)}\r\n\r\n").encode() + payload
    with socket.socket(socket.AF_UNIX) as s:
        s.connect(str(sock_path))
        s.sendall(request)
        response = s.recv(65536).decode(errors="replace")
    status = int(response.split()[1])
    if status >= 300:
        raise RuntimeError(f"{method} {path}: {response}")


def wait_for(path, timeout=5.0):
    deadline = time.monotonic() + timeout
    while not os.path.exists(path):
        if time.monotonic() > deadline:
            raise TimeoutError(path)
        time.sleep(0.0005)


def make_snapshot(fc, work, kernel, initrd):
    sock = work / "snap.sock"
    sock.unlink(missing_ok=True)
    proc = subprocess.Popen([fc, "--api-sock", sock], stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    wait_for(sock)
    api(sock, "PUT", "/boot-source", {"kernel_image_path": str(kernel), "initrd_path": str(initrd),
                                      "boot_args": BOOT_ARGS})
    api(sock, "PUT", "/machine-config", {"vcpu_count": 1, "mem_size_mib": MEM_MIB})
    api(sock, "PUT", "/actions", {"action_type": "InstanceStart"})
    buffer = b""
    while b"hello from the microVM" not in buffer:
        buffer += os.read(proc.stdout.fileno(), 4096)
    api(sock, "PATCH", "/vm", {"state": "Paused"})
    api(sock, "PUT", "/snapshot/create", {"snapshot_type": "Full", "snapshot_path": str(work / "vm.snap"),
                                          "mem_file_path": str(work / "vm.mem")})
    proc.kill()
    proc.wait()


def restore_once(fc, work):
    """Process start until the snapshot-load request returns with the VM running."""
    sock = work / "restore.sock"
    sock.unlink(missing_ok=True)
    start = time.perf_counter()
    proc = subprocess.Popen([fc, "--api-sock", sock], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    wait_for(sock)
    api(sock, "PUT", "/snapshot/load", {"snapshot_path": str(work / "vm.snap"),
                                        "mem_backend": {"backend_type": "File",
                                                        "backend_path": str(work / "vm.mem")},
                                        "resume_vm": True})
    wall = (time.perf_counter() - start) * 1000
    status = Path(f"/proc/{proc.pid}/status").read_text()
    hwm = int(next(line.split()[1] for line in status.splitlines() if line.startswith("VmHWM:")))
    proc.kill()
    proc.wait()
    return wall, hwm


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--samples", type=int, default=20)
    parser.add_argument("--work", type=Path, default=Path("/tmp/risky-firecracker"))
    args = parser.parse_args()
    if not os.access("/dev/kvm", os.R_OK | os.W_OK):
        sys.exit("/dev/kvm is not readable and writable by this user")
    args.work.mkdir(parents=True, exist_ok=True)
    work = args.work.resolve()

    tgz = fetch(work, "firecracker.tgz")
    kernel = fetch(work, "vmlinux")
    shutil.unpack_archive(tgz, work)
    fc = work / f"release-{FIRECRACKER}-x86_64" / f"firecracker-{FIRECRACKER}-x86_64"
    boot_initrd = build_initramfs(work, "boot", [])
    snap_initrd = build_initramfs(work, "snapshot", ["-DWAIT_FOR_SNAPSHOT"])
    config = work / "vm.json"
    config.write_text(json.dumps({
        "boot-source": {"kernel_image_path": str(kernel), "initrd_path": str(boot_initrd),
                        "boot_args": BOOT_ARGS},
        "drives": [],
        "machine-config": {"vcpu_count": 1, "mem_size_mib": MEM_MIB},
    }))
    make_snapshot(fc, work, kernel, snap_initrd)

    subprocess.run(["cargo", "build", "--locked", "--release", "-p", "risky-cli", "--features", "jit"],
                   cwd=ROOT, check=True, stdout=sys.stderr)
    risky = ROOT / "target/release/risky"
    hello = ROOT / "elfs/hello/target/riscv64imac-unknown-none-elf/release/hello"

    risky_argv = {engine: [risky, "run", "--engine", engine, hello] for engine in ("fast", "jit")}
    boot_argv = [fc, "--no-api", "--config-file", config]
    peak_rss = {
        "risky-fast": peak_rss_kib(risky_argv["fast"], work),
        "risky-jit": peak_rss_kib(risky_argv["jit"], work),
        "firecracker-boot": peak_rss_kib(boot_argv, work),
    }

    def risky_run(engine):
        wall, out, code = timed(risky_argv[engine])
        assert code == 0 and "hello from risky" in out, out
        return wall, peak_rss[f"risky-{engine}"]

    def firecracker_boot():
        wall, out, code = timed(boot_argv)
        assert code == 0 and "hello from the microVM" in out, out
        return wall, peak_rss["firecracker-boot"]

    runs = {
        "risky-fast": lambda: risky_run("fast"),
        "risky-jit": lambda: risky_run("jit"),
        "firecracker-boot": firecracker_boot,
        "firecracker-snapshot-restore": lambda: restore_once(fc, work),
    }
    names = list(runs)
    samples = {name: [] for name in names}
    for round_index in range(args.samples + 1):
        for k in range(len(names)):
            name = names[(round_index + k) % len(names)]
            wall, rss = runs[name]()
            if round_index:
                samples[name].append((round(wall, 3), rss))

    results = []
    for name in names:
        walls = [w for w, _ in samples[name]]
        rss = [r for _, r in samples[name]]
        results.append({"workload": name, "samples_ms": walls, "median_ms": statistics.median(walls),
                        "peak_rss_kib_median": statistics.median(rss)})
        print(f"{name:30s} {statistics.median(walls):9.2f} ms  peak RSS {statistics.median(rss) / 1024:6.1f} MiB",
              file=sys.stderr)
    cpu = next((line.split(":", 1)[1].strip() for line in Path("/proc/cpuinfo").read_text().splitlines()
                if line.startswith("model name")), platform.processor())
    print(json.dumps({
        "recorded_at_utc": datetime.datetime.now(datetime.timezone.utc).isoformat(),
        "source_commit": subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip(),
        "platform": platform.platform(), "cpu": cpu,
        "firecracker": FIRECRACKER, "guest_kernel": "Firecracker CI vmlinux-6.1.155",
        "boot_args": BOOT_ARGS, "guest_memory_mib": MEM_MIB, "vcpus": 1,
        "measure": "fresh process per run, round-robin, one discarded warm-up round",
        "results": results,
    }, indent=2))


if __name__ == "__main__":
    main()
