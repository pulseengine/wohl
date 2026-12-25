#!/usr/bin/env bash
# Controls for check-mcdc.sh: each red case must fail with ITS message.
set -euo pipefail
cd "$(dirname "$0")"
D="$(mktemp -d "${TMPDIR:-/tmp}/check-mcdc.XXXXXX")"; trap 'rm -rf "$D"' EXIT

# 2 engine decisions with 6 conditions, and one of core's panic text, not run.
# c1 of line 10 is always true, c0 and c1 of line 30 are always equal.
GOOD='{overall: {decisions_total: 3, conditions_total: 8, conditions_proved: 2, conditions_gap: 3, conditions_dead: 3},
  trace_health: {overflow: false},
  decisions: [
    {source_file: "plain/src/engine.rs", source_line: 10,
     conditions: [{index: 0, status: "proved"}, {index: 1, status: "gap"}, {index: 2, status: "proved"}],
     truth_table: [{evaluated: {"0": true, "1": true, "2": false}}, {evaluated: {"0": false, "1": true, "2": true}}]},
    {source_file: "/x/plain/src/engine.rs", source_line: 30,
     conditions: [{index: 0, status: "gap"}, {index: 1, status: "gap"}, {index: 2, status: "dead"}],
     truth_table: [{evaluated: {"0": true, "1": true}}, {evaluated: {"0": false, "1": false}}]},
    {source_file: "library/core/src/fmt/mod.rs", source_line: 5, truth_table: [],
     conditions: [{index: 0, status: "dead"}, {index: 1, status: "dead"}]}]}'
WHY='| the index is always below the length here'
list() { printf '%s\n' "$@" > "$D/j.txt"; }
report() { jq -n "$GOOD | ${1:-.}" > "$D/r.json"; } # a jq change to the good report
A="engine.rs:10 c1 gap constant $WHY"
B="engine.rs:30 c0 gap same-as-c1 $WHY"
C="engine.rs:30 c1 gap both-values $WHY"
E="engine.rs:30 c2 dead never $WHY"
both() { list '# comment' "$A" "$B" "$C" "$E"; }
red() { # label, message, [expected decisions], [expected conditions]
    local out
    if out="$(./check-mcdc.sh "$D/r.json" "${3:-2}" "${4:-6}" "$D/j.txt" 2>&1)"; then echo "FAIL: $1 passed"; exit 1; fi
    case "$out" in *"$2"*) echo "ok (red): $1" ;; *) echo "FAIL: $1 red for another reason: $out"; exit 1 ;; esac
}

both; report
./check-mcdc.sh "$D/r.json" 2 6 "$D/j.txt" >/dev/null; echo "ok (green): 2 decisions, 4 conditions not shown and all justified"
red "nothing measured, nothing expected" "expected decisions is 0" 0
red "a decision has disappeared" "expected 3" 3
red "a new decision" "expected 1" 1
red "another number of conditions" "expected 7" 2 7

report '.overall.decisions_total = 0 | .decisions = []'; red "nothing measured" "measured 0 decisions"
report '.decisions |= .[2:]'; red "only core's panic text in the report" "measured 0 decisions"
report '.decisions[].conditions = []'; red "no conditions" "measured 0 conditions"
report '.overall.decisions_total = 1'; red "count and list differ" "lists 3 decisions but counts 1"
report '.overall.decisions_total = 4'; red "more counted than listed" "lists 3 decisions but counts 4"
report '.overall.conditions_total = 9'; red "condition count and list differ" "but counts 2 of 9"
report '.overall.conditions_proved = 5'; red "shown count and list differ" "but counts 5 of 8"
report '.decisions[0].conditions[0].status = "new-state"'; red "a state we do not know" "other than proved, gap or dead"
report '.trace_health.overflow = true'; red "trace cut off" "overflowed"
report 'del(.trace_health)'; red "trace state unknown" "overflowed"
report '.decisions[1].source_file = "src/lib.rs"'; red "an engine decision has moved to another file" "expected 2"
report '.decisions[2].source_file = "src/lib.rs"'; red "a decision outside the engine" "neither in the engine nor"
report 'del(.decisions[2].source_file)'; red "a decision without a file" "neither in the engine nor"
report '.decisions[2].conditions[0].status = "gap"'; red "core's panic text was run" "a vector ended in a panic message"

report; list "$A" "$B" "$C"; red "a condition not shown and not justified" "not justified: engine.rs:30 c2 dead"
: > "$D/j.txt"; red "empty list of justified conditions" "not justified: engine.rs:10 c1 gap"
both; report '.decisions[0].conditions[0].status = "gap" | .overall.conditions_proved = 1'; red "a new gap" "not justified: engine.rs:10 c0 gap"
report '.decisions[0].conditions[1].status = "dead"'; red "a gap that is now never evaluated" "not justified: engine.rs:10 c1 dead"
report '.decisions[0].conditions[1].status = "proved" | .overall.conditions_proved = 3'; red "a justified condition is shown now" "remove them: engine.rs:10 c1 gap"
report; list "engine.rs:10 c1 gap constant | short" "$B" "$C" "$E"; red "a justification without a reason" "without a usable form or reason"
list "engine.rs:10 c1 gap $WHY" "$B" "$C" "$E"; red "a justification that does not say what was seen" "without a usable form or reason"
both; report '.decisions[0].truth_table[0].evaluated["1"] = false'; red "a 'constant' condition with two values" "engine.rs:10 c1 is justified as 'constant'"
report '.decisions[1].truth_table[0].evaluated["1"] = false'; red "a 'same-as' condition that differs" "engine.rs:30 c0 is justified as 'same-as-c1'"
report; list "$A" "$B" "engine.rs:30 c1 gap constant $WHY" "$E"; red "'constant' said of a condition with two values" "engine.rs:30 c1 is justified as 'constant'"
list "engine.rs:10 c1 gap both-values $WHY" "$B" "$C" "$E"; red "'both-values' said of a constant" "engine.rs:10 c1 is justified as 'both-values'"
rm "$D/j.txt"; red "list missing" "is missing"

both; echo '{"overall":{}}' > "$D/r.json"; red "field missing" "no usable number"
echo 'not json' > "$D/r.json"; red "not JSON" "no usable number"
: > "$D/r.json"; red "empty report" "missing or empty"
