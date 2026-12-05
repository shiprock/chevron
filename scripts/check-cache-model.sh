#!/usr/bin/env bash
# Run TLC on the bounded Git cache model without writing artifacts into the repo.
set -euo pipefail

if [[ $# -ne 1 || ! -f "$1" ]]; then
    echo "Usage: bash scripts/check-cache-model.sh /path/to/tla2tools.jar" >&2
    exit 2
fi

jar="$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
run_dir="$(mktemp -d "${TMPDIR:-/tmp}/chevron-cache-model.XXXXXX")"
cp "$root/tests/cache-model/GitCache.tla" "$root/tests/cache-model/"*.cfg "$run_dir"
if (cd "$run_dir" &&
    for config in GitCache.cfg GitCacheEviction.cfg; do
        java -Xmx1024m -XX:+UseParallelGC -cp "$jar" tlc2.TLC \
            -workers 2 -config "$config" GitCache.tla || exit "$?"
    done); then
    rm -rf -- "$run_dir"
else
    result=$?
    echo "TLC artifacts: $run_dir" >&2
    exit "$result"
fi
