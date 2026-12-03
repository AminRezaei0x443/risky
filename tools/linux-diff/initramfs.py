#!/usr/bin/env python3
"""Write a newc cpio initramfs: /init (the probe), /dev/console, and the
/data fixture tree the probe expects. No root access is needed: device
nodes are only metadata in the archive."""
import sys

def newc(entries, path):
    with open(path, "wb") as f:
        for ino, (name, mode, data, rdev) in enumerate(entries + [("TRAILER!!!", 0, b"", (0, 0))], 1):
            nb = name.encode() + b"\0"
            fields = [ino, mode, 0, 0, 1, 0, len(data), 0, 0, rdev[0], rdev[1], len(nb), 0]
            f.write(("070701" + "".join("%08x" % v for v in fields)).encode() + nb)
            f.write(b"\0" * (-(110 + len(nb)) % 4))
            f.write(data)
            f.write(b"\0" * (-len(data) % 4))

DIR, FILE, CHR = 0o040000, 0o100000, 0o020000
# Keep in sync with `fixture()` in crates/risky-runtime/tests/linux_diff.rs.
FIXTURE = [
    ("data", DIR | 0o755, b""),
    ("data/hello.txt", FILE | 0o644, b"hello world\n"),
    ("data/empty", FILE | 0o644, b""),
    ("data/dir", DIR | 0o755, b""),
    ("data/dir/a.txt", FILE | 0o644, b"a"),
    ("data/dir/b.txt", FILE | 0o644, b"b"),
]

probe, out = sys.argv[1], sys.argv[2]
entries = [("dev", DIR | 0o755, b"", (0, 0)), ("dev/console", CHR | 0o600, b"", (5, 1))]
entries += [(n, m, d, (0, 0)) for n, m, d in FIXTURE]
entries.append(("init", FILE | 0o755, open(probe, "rb").read(), (0, 0)))
newc(entries, out)
