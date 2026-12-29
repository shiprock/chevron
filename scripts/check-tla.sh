#!/usr/bin/env bash
# Run TLC with all generated files outside the checkout.
set -euo pipefail

usage() {
    echo "Usage: bash scripts/check-tla.sh JAR [--coverage] [CONFIG ...]" >&2
    echo "       bash scripts/check-tla.sh JAR --counterexamples" >&2
    exit 2
}

[[ $# -ge 1 && -f "$1" ]] || usage
jar="$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"
shift
mode="${1:-}"
case "$mode" in
    --coverage) shift ;;
    --counterexamples) shift; [[ $# -eq 0 ]] || usage ;;
    -*) usage ;;
    *) mode=check ;;
esac

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
models="$root/tests/tla"
for config in "$@"; do
    if [[ ! "$config" =~ ^[A-Za-z][A-Za-z0-9_.-]*$ || ! -f "$models/$config.cfg" ]]; then
        echo "Unknown TLC configuration: $config" >&2
        exit 2
    fi
done
run_dir="$(mktemp -d "${TMPDIR:-/tmp}/chevron-tla.XXXXXX")"
cp "$models"/*.tla "$models"/*.cfg "$run_dir"

check() {
    local model="$1" config="$2"
    shift 2
    printf '\nChecking %s (%s)\n' "$model" "$config"
    # TLC names its work directory after the current second, so two quick
    # checks would collide in a shared one.
    java -Xmx1024m -XX:+UseParallelGC -cp "$jar" tlc2.TLC \
        -workers 2 -metadir "states/$config" "$@" -config "$config.cfg" "$model.tla"
}

counterexample() {
    local config="$1" constant="$2" kind="$3" property="$4" result=0
    local variant="$config-$constant-$property" expected message
    case "$kind" in
        INVARIANT) expected=12; message="Error: Invariant $property is violated\." ;;
        # TLC 1.7 leaves the property unnamed. It is the only one in the variant.
        PROPERTY) expected=13; message="Error: (Temporal propert(y $property was|ies were)|Action property $property is) violated\." ;;
        *) echo "Invalid TLC check type: $kind" >&2; return 2 ;;
    esac
    awk -v constant="$constant" '
        /^INVARIANTS?([[:space:]]|$)|^PROPERT(Y|IES)([[:space:]]|$)/ { exit }
        $1 == constant && $2 == "=" && $3 == "TRUE" { $3 = "FALSE"; changed++ }
        $1 == "CONSTANT" && $2 == constant && $3 == "=" && $4 == "TRUE" { $4 = "FALSE"; changed++ }
        { print }
        END { if (changed != 1) exit 1 }
    ' "$config.cfg" > "$variant.cfg" || {
        echo "Expected one TRUE assignment for $constant in $config.cfg" >&2
        return 2
    }
    printf '\n%s %s\n' "$kind" "$property" >> "$variant.cfg" || return
    check "${config%%.*}" "$variant" > "$variant.log" 2>&1 || result=$?
    cat "$variant.log"
    if [[ "$result" -ne "$expected" ]] || ! grep -Eq "^$message" "$variant.log"; then
        echo "Expected $kind $property to fail with $constant disabled in $config" >&2
        return 1
    fi
}

run_checks() {
    local config constant kind property
    if [[ "$mode" == --counterexamples ]]; then
        while read -r config constant kind property; do
            case "$config" in ""|\#*) continue ;; esac
            counterexample "$config" "$constant" "$kind" "$property" || return
        done < "$models/counterexamples.txt"
        return
    fi

    if [[ $# -eq 0 ]]; then
        set -- *.cfg
    fi
    for config in "$@"; do
        config="${config%.cfg}"
        if [[ "$mode" == --coverage ]]; then
            check "${config%%.*}" "$config" -coverage 1 || return
        else
            check "${config%%.*}" "$config" || return
        fi
    done
}

if (cd "$run_dir" && run_checks "$@"); then
    rm -rf -- "$run_dir"
else
    result=$?
    echo "TLC artifacts: $run_dir" >&2
    exit "$result"
fi
