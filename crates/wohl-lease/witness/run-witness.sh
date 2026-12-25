#!/usr/bin/env bash
# Witness MC/DC gate for the wohl-lease engine.
#
# Builds the harness (the shipped engine source, unchanged, behind one export
# per operation), then instrument -> run -> report via `witness` with the
# vectors in vectors.txt, and hands the report to check-mcdc.sh. Conditions
# witness cannot show are listed one by one, with the reason, in justified.txt.
#
# Usage:  WITNESS=/path/to/witness  crates/wohl-lease/witness/run-witness.sh
set -euo pipefail

EXPECTED_DECISIONS=7
EXPECTED_CONDITIONS=30
EXPECTED_VECTORS=37

WITNESS="${WITNESS:?set WITNESS to the witness binary}"
cd "$(dirname "$0")"

# The judge must still be able to say no, on every run.
./test-check-mcdc.sh >&2

cargo build --locked --release --target wasm32-unknown-unknown

# Find the built wasm wherever cargo put it (robust to a redirected target dir).
TD="$(cargo metadata --locked --format-version 1 --no-deps | jq -er .target_directory)"
W="$TD/wasm32-unknown-unknown/release/wohl_lease_mcdc.wasm"
test -f "$W" || { echo "::error::harness wasm not built at $W"; exit 1; }

WORK="$(mktemp -d "${TMPDIR:-/tmp}/run-witness.XXXXXX")"; trap 'rm -rf "$WORK"' EXIT
"$WITNESS" instrument "$W" -o "$WORK/i.wasm" >&2

measure() { # vectors file, output prefix: run, report, judge
    local v args=()
    while IFS= read -r v; do args+=(--invoke-with-args "$v"); done < "$1"
    "$WITNESS" run "$WORK/i.wasm" --invoke reset "${args[@]}" -o "$2.run.json" >/dev/null || return 1
    "$WITNESS" report --input "$2.run.json" --format mcdc-json > "$2.json" || return 1
    ./check-mcdc.sh "$2.json" "$EXPECTED_DECISIONS" "$EXPECTED_CONDITIONS" justified.txt
}

# One call per line, in order; then the same without the comments.
grep -v -e '^#' -e '^[[:space:]]*$' vectors.txt > "$WORK/lines"
sed -e 's/[[:space:]]*#.*//' "$WORK/lines" > "$WORK/vectors"
N="$(wc -l < "$WORK/vectors")"; N=$((N))
[ "$N" -eq "$EXPECTED_VECTORS" ] || { echo "::error::vectors.txt has $N vectors, expected $EXPECTED_VECTORS"; exit 1; }

VERDICT=0
measure "$WORK/vectors" "$WORK/all" > "$WORK/verdict" || VERDICT=$?
# The truth tables in our own words: a row is one pass through the group in one
# call, T/F are the values of the branches in the wasm, '-' is not evaluated.
if [ -s "$WORK/all.json" ]; then
    jq -r '.decisions[] | select((.source_file // "") | endswith("plain/src/engine.rs"))
        | (.conditions | length) as $n
        | "group engine.rs:\(.source_line)",
          ([.truth_table[] | select(.evaluated != {}) | .evaluated as $e
              | {row_id, seen: "\([range($n) | $e[tostring] | if . == null then "-" elif . then "T" else "F" end] | join(" "))  -> \(.outcome)"}]
            | group_by(.seen) | sort_by(.[0].row_id) | .[]
            | "  \(.[0].seen)   rows \(map(.row_id | tostring) | .[:6] | join(" "))\(if length > 6 then " and \(length - 6) more" else "" end)"),
          (.conditions[] | "  c\(.index): " + (if .status == "proved" then "shown by rows \(.pair | join(" and "))" else "not shown (\(.status))" end))' \
        "$WORK/all.json"
fi
[ "$VERDICT" -eq 0 ] || { cat "$WORK/verdict"; exit 1; }

# Every vector must be needed: without it a condition is no longer shown, or a
# later vector gets another result than it expects. A vector marked "check:" is
# there only for its own result, so only the number above notices its loss.
i=1; SPARE=0; NEEDED=0
while [ "$i" -le "$N" ]; do
    case "$(sed -n "${i}p" "$WORK/lines")" in *'# check:'*) i=$((i + 1)); continue ;; esac
    NEEDED=$((NEEDED + 1))
    sed "${i}d" "$WORK/vectors" > "$WORK/less"
    if measure "$WORK/less" "$WORK/less" >/dev/null 2>&1; then
        echo "::error::the gate stays green without vector $i ($(sed -n "${i}p" "$WORK/vectors"))"; SPARE=1
    fi
    i=$((i + 1))
done
[ "$SPARE" -eq 0 ] || exit 1
echo "ok (red): each of the $NEEDED of $N vectors that are not marked 'check:', removed on its own" >&2

echo "measured-with: $("$WITNESS" --version), $(rustc --version)"
cat "$WORK/verdict"
