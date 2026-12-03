#!/usr/bin/env bash
# Model-check every TLA+ configuration in tools/tla and compare each result
# with its expected outcome. Configurations that document a known flaw are
# expected to fail with a specific violated property.
#
# Uses TLA2TOOLS if set, otherwise tools/tla2tools.jar, downloading the
# pinned release there when it is missing.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
version=v1.8.0
sha256=fdffef247f563ef6edbfd44958d2a82db79e7564e07cb673262d896353fa6713
jar=${TLA2TOOLS:-$root/tools/tla2tools.jar}
if [ ! -f "$jar" ]; then
    curl --fail --location --retry 3 -o "$jar.tmp" \
        "https://github.com/tlaplus/tlaplus/releases/download/$version/tla2tools.jar"
    echo "$sha256  $jar.tmp" | sha256sum --check --quiet
    mv "$jar.tmp" "$jar"
fi

# config  module  expected ("pass", or the property TLC must report violated)
models=(
    "FutexMutex            FutexMutex          pass"
    "FutexMutex_live       FutexMutex          NoStarvation"
    "FutexMutexRR          FutexMutexRR        pass"
    "PermissionTrail       PermissionTrail     pass"
    "ExecutionBudget       ExecutionBudget     pass"
    "CowJitCache           CowJitCache         pass"
    "CowJitCache_unfixed   CowJitCache         InlineStoresAreExclusive"
    "DescriptorLifecycle   DescriptorLifecycle pass"
    "DescriptorLifecycle_monotonic DescriptorLifecycle pass"
    "DescriptorLifecycle_unchecked_ops DescriptorLifecycle EffectsAuthorized"
    "CodeLifecycle         CodeLifecycle       pass"
    "CodeLifecycle_stale_ibc CodeLifecycle     RunsOwnLiveCode"
)

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cp "$root"/tools/tla/*.tla "$root"/tools/tla/*.cfg "$work"/
cd "$work"
failed=0
for entry in "${models[@]}"; do
    read -r cfg module expected <<<"$entry"
    log="$work/$cfg.log"
    java -XX:+UseParallelGC -cp "$jar" tlc2.TLC -workers auto -metadir "$work/meta-$cfg" \
        -config "$cfg.cfg" "$module.tla" >"$log" 2>&1 || true
    states=$(grep -oE '[0-9,]+ distinct states found' "$log" | tail -1 || true)
    if [ "$expected" = pass ]; then
        if grep -q "No error has been found" "$log"; then
            echo "ok    $cfg: no error ($states)"
            continue
        fi
    elif grep -qE "(Invariant|Temporal property) $expected (is|was) violated" "$log"; then
        echo "ok    $cfg: $expected violated as expected"
        continue
    fi
    echo "FAIL  $cfg: expected $expected"
    sed 's/^/      /' "$log" | tail -20
    failed=1
done
exit "$failed"
