#!/usr/bin/env bash
# M25.1 — cross-build a static RV64 CPython (glibc) that risky can run.
# Matches the host CPython version so --with-build-python works.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
work="$(mktemp -d)"
VER="${VER:-3.12.3}"
echo "== fetch CPython $VER =="
curl -sL "https://www.python.org/ftp/python/$VER/Python-$VER.tar.xz" -o "$work/py.tar.xz"
tar -C "$work" -xf "$work/py.tar.xz"
cd "$work/Python-$VER"
echo "== configure (cross riscv64 static) =="
py_cv_module__ctypes=disabled py_cv_module__ssl=disabled py_cv_module__hashlib=disabled py_cv_module__sqlite3=disabled py_cv_module__curses=disabled py_cv_module__curses_panel=disabled py_cv_module_readline=disabled py_cv_module__dbm=disabled py_cv_module__gdbm=disabled py_cv_module__lzma=disabled py_cv_module__bz2=disabled py_cv_module_zlib=disabled py_cv_module_nis=disabled py_cv_module__tkinter=disabled py_cv_module_ossaudiodev=disabled py_cv_module__decimal=disabled py_cv_module__uuid=disabled py_cv_module_xxlimited=disabled py_cv_module_xxlimited_35=disabled \
./configure \
  --host=riscv64-linux-gnu --build=x86_64-linux-gnu \
  --with-build-python="$(command -v python3.12 || command -v python3)" \
  --disable-shared --disable-test-modules --without-ensurepip \
  --disable-ipv6 \
  ac_cv_file__dev_ptmx=no ac_cv_file__dev_ptc=no ac_cv_buggy_getaddrinfo=no \
  CC=riscv64-linux-gnu-gcc \
  CFLAGS="-static -Os -march=rv64gc -mabi=lp64d" \
  LDFLAGS="-static" \
  >/dev/null 2>"$work/configure.log" || { echo "CONFIGURE FAILED"; tail -20 "$work/configure.log"; exit 1; }
echo "== make (this is the long part) =="
make -j"$(nproc)" >/dev/null 2>"$work/make.log" || { echo "MAKE FAILED"; tail -30 "$work/make.log"; exit 1; }
# The interpreter binary is `python` (static).
cp python "$here/python-rv64"
file "$here/python-rv64"
echo "BUILD OK: $here/python-rv64"
