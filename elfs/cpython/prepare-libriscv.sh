#!/usr/bin/env bash
# Install the paths required by libriscv's fixed environment. The Rust C API
# cannot supply envp, so CPython must use its compiled-in /usr/local prefix.
# libriscv 0.3 cannot enumerate the stdlib directory correctly; an
# uncompressed zip avoids both getdents64 and the disabled zlib extension.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
lib="$here/.src/Python-3.12.3/Lib"

test -x "$here/python-rv64" || { echo "run $here/build.sh first" >&2; exit 1; }
test -d "$lib/encodings" || { echo "CPython source tree is missing" >&2; exit 1; }
command -v zip >/dev/null || { echo "zip is required" >&2; exit 1; }

sudo mkdir -p /usr/local/bin /usr/local/lib
sudo ln -sfn "$here/python-rv64" /usr/local/bin/python3.12
sudo ln -sfn "$lib" /usr/local/lib/python3.12
tmp="$(mktemp)"
rm -f "$tmp"
(
  cd "$lib"
  zip -0 -q -r "$tmp" encodings codecs.py io.py abc.py
)
sudo mv "$tmp" /usr/local/lib/python312.zip
echo "prepared /usr/local/bin/python3.12 and uncompressed python312.zip"
