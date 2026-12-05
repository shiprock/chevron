#!/usr/bin/env bash
# Run the daemon models without writing TLC artifacts into the repo.
set -euo pipefail

if [[ $# -lt 1 || $# -gt 2 || ! -f "$1" || ($# -eq 2 && "$2" != --counterexamples) ]]; then
    echo "Usage: bash scripts/check-cache-model.sh /path/to/tla2tools.jar [--counterexamples]" >&2
    exit 2
fi

jar="$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
run_dir="$(mktemp -d "${TMPDIR:-/tmp}/chevron-cache-model.XXXXXX")"
cp "$root/tests/cache-model/"*.tla "$root/tests/cache-model/"*.cfg "$run_dir"

check() {
    java -Xmx1024m -XX:+UseParallelGC -cp "$jar" tlc2.TLC \
        -workers 2 -config "$2.cfg" "$1.tla"
}

counterexample() {
    local model="$1" invariant="$2" result=0
    cp "$model.cfg" "$invariant.cfg" || return
    printf '\nINVARIANT %s\n' "$invariant" >> "$invariant.cfg" || return
    check "$model" "$invariant" > "$invariant.log" 2>&1 || result=$?
    cat "$invariant.log"
    [[ "$result" -eq 12 ]] &&
        grep -Fq "Error: Invariant $invariant is violated." "$invariant.log"
}

run_checks() {
    if [[ "${1:-}" == --counterexamples ]]; then
        counterexample DaemonOwnership ReleasePreservesSuccessor &&
            counterexample DaemonOwnership StopTargetsLockOwner &&
            counterexample CommandHistory AcknowledgedStartsSurvive &&
            counterexample CommandHistory UnlinkedStartsSurvive
    else
        check GitCache GitCache &&
            check GitCache GitCacheEviction &&
            check DaemonOwnership DaemonOwnership &&
            check CommandHistory CommandHistory
    fi
}

if (cd "$run_dir" && run_checks "${2:-}"); then
    rm -rf -- "$run_dir"
else
    result=$?
    echo "TLC artifacts: $run_dir" >&2
    exit "$result"
fi
