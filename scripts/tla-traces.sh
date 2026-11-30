#!/usr/bin/env bash
# Generate tools/tla/traces/*.trace: random behaviors of the
# DescriptorLifecycle model, including refused attempts, which
# crates/risky-runtime/tests/tla_traces.rs replays against the runtime.
# One file per grant: read only, and read and write.
# With --check, regenerate and fail if a committed file differs.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
jar=${TLA2TOOLS:-$root/tools/tla2tools.jar}
if [ ! -f "$jar" ]; then
    curl --fail --location --retry 3 -o "$jar.tmp" \
        https://github.com/tlaplus/tlaplus/releases/download/v1.8.0/tla2tools.jar
    echo "fdffef247f563ef6edbfd44958d2a82db79e7564e07cb673262d896353fa6713  $jar.tmp" | sha256sum --check --quiet
    mv "$jar.tmp" "$jar"
fi
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cp "$root"/tools/tla/DescriptorLifecycle.tla "$root"/tools/tla/DescriptorLifecycleTrace.tla "$work"/
status=0
#        output file                  GrantOps
for entry in 'DescriptorLifecycle {"read"}' 'DescriptorLifecycle_rw {"read","write"}'; do
    read -r name ops <<<"$entry"
    sed -e 's/SPECIFICATION Spec/SPECIFICATION TSpec/' -e "s/CONSTANT GrantOps = .*/CONSTANT GrantOps = $ops/" \
        "$root"/tools/tla/DescriptorLifecycle.cfg > "$work/$name.cfg"
    rm -rf "$work/out" && mkdir "$work/out"
    (cd "$work" && java -cp "$jar" tlc2.TLC -workers 1 -seed 20261130 -depth 24 \
        -config "$name.cfg" -simulate file=out/t,num=300 DescriptorLifecycleTrace > tlc.log) \
        || { cat "$work/tlc.log"; exit 1; }
    out="$root/tools/tla/traces/$name.trace"
    python3 "$root/tools/tla/traces/convert.py" "$work"/out/t_* > "$work/$name.trace"
    if [ "${1:-}" = --check ]; then
        if diff -u "$out" "$work/$name.trace" > "$work/diff"; then
            echo "$name.trace is up to date"
        else
            cat "$work/diff"; status=1
        fi
    else
        mv "$work/$name.trace" "$out"
        echo "wrote $out ($(grep -c . "$out") steps)"
    fi
done
exit $status
