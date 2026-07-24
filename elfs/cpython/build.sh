#!/usr/bin/env bash
# M25.1 — cross-build a static RV64 CPython (glibc) that risky can run.
# Minimal: core interpreter + builtin modules; every external-dep C
# extension is disabled via Modules/Setup.local so no host libs are needed.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
VER="${VER:-3.12.3}"
OPT_LEVEL="${OPT_LEVEL:--O3}"
cache="$here/.src"
mkdir -p "$cache"
src="$cache/Python-$VER"
if [ ! -d "$src" ]; then
  echo "== fetch CPython $VER =="
  curl -sL "https://www.python.org/ftp/python/$VER/Python-$VER.tar.xz" -o "$cache/py.tar.xz"
  tar -C "$cache" -xf "$cache/py.tar.xz"
fi
# Fresh build dir each run.
rm -rf "$src/build-rv"; mkdir -p "$src/build-rv"; cd "$src/build-rv"

configure_rv64() {
  ../configure \
    --host=riscv64-linux-gnu --build=x86_64-linux-gnu \
    --with-build-python="$(command -v python3.12 || command -v python3)" \
    --with-computed-gotos \
    --disable-shared --disable-test-modules --without-ensurepip --disable-ipv6 \
    ac_cv_file__dev_ptmx=no ac_cv_file__dev_ptc=no ac_cv_buggy_getaddrinfo=no \
    CC=riscv64-linux-gnu-gcc \
    CFLAGS="-static $OPT_LEVEL -march=rv64gc -mabi=lp64d" \
    LDFLAGS="-static" \
    >/dev/null 2>configure.log ||
    { echo "CONFIGURE FAILED"; tail -20 configure.log; exit 1; }
}

# First configure materializes Modules/Setup.stdlib with the modules that
# this cross toolchain detected. A fully-static executable cannot link those
# as .so files (`-shared -static` is invalid), so disable every optional
# extension and retain CPython's always-static bootstrap/core builtins.
#
# The second configure is intentional: Setup.local must exist while
# configure generates Makefile's MOD{SHARED,DISABLED}_NAMES. The old recipe
# wrote Setup.local only after configure and therefore failed from a clean
# worktree while linking array/_asyncio/etc. as shared objects.
echo "== configure (discover RV64 stdlib modules) =="
configure_rv64
mkdir -p Modules
{
  echo "*disabled*"
  awk '
    /^[[:space:]]*#/ || /^[[:space:]]*$/ || /^[[:space:]]*\*/ { next }
    { print $1 }
  ' Modules/Setup.stdlib
  cat <<'SETUP'
_ctypes _ctypes_test
_ssl _hashlib
_sqlite3
_curses _curses_panel
readline
_dbm _gdbm
_lzma _bz2 zlib
nis
_tkinter
ossaudiodev
_decimal
_uuid
xxlimited xxlimited_35
_testcapi _testinternalcapi _testbuffer _testimportmultiple _testmultiphase
SETUP
} > Modules/Setup.local

echo "== configure (fully-static minimal core) =="
configure_rv64

echo "== make (the long part) =="
# Build the interpreter target, not Makefile's aggregate `all` target.
# `all` finishes by running a host-Python shared-extension audit with the
# cross tree on PYTHONPATH; a deliberately minimal static build has no
# `math` extension, so that host-side audit fails after the RV64 executable
# has already linked successfully.
make -j"$(nproc)" python >make.log 2>&1 ||
  { echo "MAKE FAILED"; tail -30 make.log; exit 1; }
cp python "$here/python-rv64"
file "$here/python-rv64"
echo "BUILD OK: $here/python-rv64"
