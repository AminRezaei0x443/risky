#!/usr/bin/env bash
# Check the Lean proofs about the guest memory map (see tools/lean/README.md).
#
#   scripts/lean-check.sh
#
# 1. Translates crates/risky-memory/src/regions.rs to Lean again and fails
#    if it differs from the committed translation (scripts/lean-extract.sh).
# 2. Builds the proofs with the pinned Lean, Aeneas library, and Mathlib.
# 3. Fails if any main theorem depends on `sorry` or on trusting compiled
#    code (`Lean.ofReduceBool`, from `native_decide` or `bv_decide`).
#
# Installs elan if needed. Linux x86-64.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)

bash "$root/scripts/lean-extract.sh" --check

if ! command -v lake >/dev/null; then
    if [ ! -x "$HOME/.elan/bin/lake" ]; then
        curl -sSfL https://raw.githubusercontent.com/leanprover/elan/master/elan-init.sh -o /tmp/elan-init.sh
        sh /tmp/elan-init.sh -y --default-toolchain none --no-modify-path
    fi
    export PATH=$HOME/.elan/bin:$PATH
fi

cd "$root/tools/lean"
lake exe cache get
lake build 2>&1 | tee /tmp/risky-lean-build.log
if grep -q "declaration uses 'sorry'" /tmp/risky-lean-build.log; then
    echo "a proof uses sorry" >&2
    exit 1
fi
lake env lean Risky/Axioms.lean 2>&1 | tee /tmp/risky-lean-axioms.log
if grep -qE "sorryAx|ofReduceBool|ofReduceNat" /tmp/risky-lean-axioms.log; then
    echo "a theorem depends on sorry or on compiled code" >&2
    exit 1
fi
echo "all Lean proofs check"
