#!/usr/bin/env bash
# Helper: run the static RV64 CPython under qemu (oracle) or print how
# risky should mount its stdlib. The stdlib lives in the build's Lib/
# dir; python finds it via PYTHONHOME pointing at a prefix whose
# lib/python3.12/ is that dir.
here="$(cd "$(dirname "$0")" && pwd)"
PY="$here/python-rv64"
LIB="$here/.src/Python-3.12.3/Lib"
[ -x "$PY" ] || { echo "build first: elfs/cpython/build.sh"; exit 1; }
# qemu: mount a fake prefix so lib/python3.12 -> the source Lib.
tmp="$(mktemp -d)"; mkdir -p "$tmp/lib"; ln -s "$LIB" "$tmp/lib/python3.12"
PYTHONHOME="$tmp" PYTHONDONTWRITEBYTECODE=1 \
  qemu-riscv64-static "$PY" "$@"
rc=$?
rm -rf "$tmp"
exit $rc
