#!/usr/bin/env bash
# Judge a witness `mcdc-json` report on the wohl-lease engine. A run that
# measured nothing is a FAILURE here: "0 gaps" over 0 decisions says nothing
# about the code.
#
# Usage: check-mcdc.sh REPORT.json EXPECTED_DECISIONS EXPECTED_CONDITIONS JUSTIFIED.txt
#
# Counted are the decisions in the engine's source file, from witness's list.
# Fails unless there are exactly the expected numbers of decisions and
# conditions (> 0), witness's own totals agree with its list, no trace was cut
# off, and the conditions that are not shown (gap, or dead = never evaluated)
# are EXACTLY those in JUSTIFIED.txt. A new one is red, and so is a listed one
# that is now shown. A changed number is a red gate on purpose: the compiler or
# witness now sees different code, and a person has to look.
#
# The only other decisions allowed are those of Rust's `core` library that were
# never run: the text formatting of its panic messages, which the linker adds
# for the index checks. They are counted in a line of their own. One that did
# run, or one in any other file, is red.
#
# JUSTIFIED.txt: one condition per line, '#' starts a comment line:
#   engine.rs:<line> c<index> <gap|dead> <seen> | <why it cannot be shown>
# <line> is where witness's group starts. <seen> is checked in the truth table:
#   constant     only one value was seen
#   same-as-cN   both values were seen, always equal to condition N
#   both-values  both values were seen
#   never        never evaluated
set -euo pipefail

REPORT="${1:?report file}"
EXPECTED="${2:?expected number of decisions}"
EXPECTED_COND="${3:?expected number of conditions}"
JUSTIFIED="${4:?file with the justified conditions}"
fail() { echo "::error::$*" >&2; exit 1; }
number() { # a missing or non-integer field is a failure, never a 0
    jq -er "$1 | select(type == \"number\" and . >= 0 and floor == .)" "$REPORT" 2>/dev/null \
        || fail "witness report has no usable number at $1"
}

case "$EXPECTED" in ''|*[!0-9]*) fail "expected decisions '$EXPECTED' is not a number" ;; esac
case "$EXPECTED_COND" in ''|*[!0-9]*) fail "expected conditions '$EXPECTED_COND' is not a number" ;; esac
[ "$EXPECTED" -gt 0 ] || fail "expected decisions is 0: a gate that measures nothing is not a gate"
[ -s "$REPORT" ] || fail "witness report '$REPORT' is missing or empty"
[ -f "$JUSTIFIED" ] || fail "list of justified conditions '$JUSTIFIED' is missing"

# witness's own totals, over everything in the module.
ALL_TOTAL="$(number .overall.decisions_total)"
ALL_COND="$(number .overall.conditions_total)"
ALL_SHOWN="$(number .overall.conditions_proved)"
LISTED="$(number '(.decisions | length)')"
LISTED_COND="$(number '([.decisions[].conditions[]] | length)')"
LISTED_SHOWN="$(number '([.decisions[].conditions[] | select(.status == "proved")] | length)')"

# The engine's part.
ENGINE='[.decisions[] | select((.source_file // "") | endswith("plain/src/engine.rs"))]'
TOTAL="$(number "($ENGINE | length)")"
COND="$(number "([${ENGINE}[].conditions[]] | length)")"
SHOWN="$(number "([${ENGINE}[].conditions[] | select(.status == \"proved\")] | length)")"
GAP="$(number "([${ENGINE}[].conditions[] | select(.status == \"gap\")] | length)")"
DEAD="$(number "([${ENGINE}[].conditions[] | select(.status == \"dead\")] | length)")"
CORE="$(number '([.decisions[] | select((.source_file // "") | startswith("library/core/src/"))] | length)')"

# Contract lines: the evidence bundle's verify.sh reads exactly these.
echo "measured-program: wohl-lease"
echo "decisions-total: $TOTAL"
echo "conditions-total: $COND"
echo "conditions-shown: $SHOWN"
echo "gap-total: $GAP"
echo "dead-total: $DEAD"
echo "not-counted: $CORE decision group(s) of Rust's core library (panic text), never run"

[ "$TOTAL" -gt 0 ] || fail "witness measured 0 decisions: this run is no MC/DC evidence"
[ "$COND" -gt 0 ] || fail "witness measured 0 conditions: this run is no MC/DC evidence"
[ "$TOTAL" -eq "$EXPECTED" ] || fail "witness measured $TOTAL decisions, expected $EXPECTED"
[ "$COND" -eq "$EXPECTED_COND" ] || fail "witness measured $COND conditions, expected $EXPECTED_COND"
[ $((SHOWN + GAP + DEAD)) -eq "$COND" ] || fail "a condition has a state other than proved, gap or dead"
[ $((TOTAL + CORE)) -eq "$LISTED" ] || fail "a measured decision is neither in the engine nor in Rust's core library"
jq -e '[.decisions[] | select((.source_file // "") | startswith("library/core/src/"))
    | .conditions[] | select(.status != "dead")] == []' "$REPORT" >/dev/null 2>&1 \
    || fail "code of Rust's core library was run: a vector ended in a panic message"
# witness leaves out of its total what it lists but does not count as a
# decision (a jump table). That may only happen outside the engine.
if [ "$ALL_TOTAL" -gt "$LISTED" ] || [ $((LISTED - ALL_TOTAL)) -gt "$CORE" ]; then
    fail "witness lists $LISTED decisions but counts $ALL_TOTAL"
fi
{ [ "$ALL_COND" -eq "$LISTED_COND" ] && [ "$ALL_SHOWN" -eq "$LISTED_SHOWN" ]; } \
    || fail "witness lists $LISTED_SHOWN of $LISTED_COND conditions as shown but counts $ALL_SHOWN of $ALL_COND"
jq -e '.trace_health.overflow == false' "$REPORT" >/dev/null || fail "witness trace overflowed or its state is unknown"

OPEN="$(jq -r "$ENGINE"'[] | .source_line as $l | .conditions[] | select(.status != "proved")
    | "engine.rs:\($l) c\(.index) \(.status)"' "$REPORT" | LC_ALL=C sort)"
LINES="$(grep -v -e '^#' -e '^[[:space:]]*$' "$JUSTIFIED" || true)"
if [ -n "$LINES" ]; then
    BAD="$(printf '%s\n' "$LINES" | grep -vE '^engine\.rs:[0-9]+ c[0-9]+ (gap (constant|same-as-c[0-9]+|both-values)|dead never) \| .{20,}$' || true)"
    [ -z "$BAD" ] || fail "justified condition without a usable form or reason: $BAD"
fi
ALLOWED="$(printf '%s\n' "$LINES" | cut -d' ' -f1-3 | LC_ALL=C sort)"
NEW="$(LC_ALL=C comm -23 <(printf '%s\n' "$OPEN") <(printf '%s\n' "$ALLOWED"))"
GONE="$(LC_ALL=C comm -13 <(printf '%s\n' "$OPEN") <(printf '%s\n' "$ALLOWED"))"
[ -z "$NEW" ] || fail "condition(s) not shown and not justified: $(printf '%s' "$NEW" | tr '\n' ';')"
[ -z "$GONE" ] || fail "justified condition(s) that are shown now or do not exist, remove them: $(printf '%s' "$GONE" | tr '\n' ';')"

# What each justification says was seen must be what the truth table shows.
while read -r where cond _ seen _; do
    [ -n "$where" ] || continue
    [ "$seen" != never ] || continue
    jq -e --argjson l "${where#*:}" --arg c "${cond#c}" --arg seen "$seen" "$ENGINE"'
        | map(select(.source_line == $l)) | length == 1 and (.[0].truth_table | map(.evaluated)
        | map(select(has($c))) | (map(.[$c]) | unique | length) as $n
        | if $seen == "constant" then $n == 1
          elif $seen == "both-values" then $n == 2
          else ($seen | ltrimstr("same-as-c")) as $o | $o != $c and $n == 2 and all(.[]; .[$c] == .[$o]) end)' \
        "$REPORT" >/dev/null 2>&1 || fail "$where $cond is justified as '$seen', but that is not what the run shows"
done <<< "$LINES"

[ -z "$LINES" ] || printf '%s\n' "$LINES" | sed 's/^/not-shown: /'
echo "PASS: $TOTAL decision group(s), $COND conditions measured: $SHOWN shown, $((GAP + DEAD)) not shown and each one justified"
