#!/usr/bin/env bash
# spar-gate.sh — the AADL model is load-bearing, not documentation.
#
# Three checks, each with teeth:
#
#   1. WIT drift: `spar codegen --format wit` from spar/*.aadl must
#      reproduce spar/generated/ byte-for-byte. A model edit that
#      changes the generated interfaces without regenerating them, or
#      a hand-edit to a generated file, fails here.
#   2. Analysis: `spar analyze` on every deployable system root must
#      report 0 errors (spar exits non-zero on analysis errors).
#   3. Planted-violation control: a deliberately broken model copy
#      must make `spar analyze` fail WITH the expected diagnostic.
#      This proves check 2 can go red for the right reason; a spar
#      that stopped analyzing, or a root list gone stale, fails here.
#
# Run from the repository root: tools/spar-gate.sh
# Requires `spar` on PATH (CI installs the varve-pinned layer).

set -euo pipefail

cd "$(git rev-parse --show-toplevel)"

SPAR_BIN=${SPAR_BIN:-spar}
command -v "$SPAR_BIN" >/dev/null || {
    echo "::error::spar not on PATH (varve layer not installed?)" >&2
    exit 1
}
command -v jq >/dev/null || {
    echo "::error::jq not on PATH (the planted control asserts structured diagnostics)" >&2
    exit 1
}
echo "spar: $("$SPAR_BIN" --version)"

# The codegen root (what spar/generated/ is derived from) and the full
# set of deployable system roots the analysis gate covers. A new
# `system implementation *.Deployed*` in spar/ must be added here —
# the planted control below cannot catch an omitted root, so keep this
# list next to the models it names.
CODEGEN_ROOT="Wohl_Home::StarterHome.Deployed"
ANALYZE_ROOTS=(
    "Wohl_Home::StarterHome.Deployed"
    "Wohl_Home::StarterHome.DeployedMiniPC"
    "Wohl::WohlEmbedded.Deployed"
    "Wohl::WohlDev.Deployed"
)

TMP=$(mktemp -d "${TMPDIR:-/tmp}/spar-gate.XXXXXX")
trap 'rm -rf "$TMP"' EXIT

fail=0

echo "== 1. WIT drift: spar/generated/ must equal fresh codegen output"
"$SPAR_BIN" codegen --root "$CODEGEN_ROOT" --format wit \
    --output "$TMP/wit-out" spar/*.aadl
if diff -r "$TMP/wit-out/wit" spar/generated --exclude README.md; then
    echo "   OK: generated WIT is current"
else
    echo "::error::spar/generated/ drifted from the AADL model — regenerate: spar codegen --root $CODEGEN_ROOT --format wit --output <tmp> spar/*.aadl" >&2
    fail=1
fi

echo "== 2. spar analyze on every deployable root (0 errors required)"
for root in "${ANALYZE_ROOTS[@]}"; do
    if "$SPAR_BIN" analyze --root "$root" spar/*.aadl > "$TMP/analyze.log" 2>&1; then
        echo "   OK: $root — $(tail -1 "$TMP/analyze.log")"
    else
        echo "::error::spar analyze failed for $root" >&2
        tail -20 "$TMP/analyze.log" >&2
        fail=1
    fi
done

echo "== 3. Planted-violation control: a broken model must go red"
# Plant: point a node's process at an implementation that does not
# exist. The completeness analysis must report an unresolved
# implementation and spar must exit non-zero.
mkdir -p "$TMP/planted"
cp spar/*.aadl "$TMP/planted/"
sed -i.bak 's/HubMonitorProcess\.Impl/HubMonitorProcess.DoesNotExist/' \
    "$TMP/planted/wohl_firmware.aadl" && rm -f "$TMP/planted/wohl_firmware.aadl.bak"
if git diff --no-index --quiet spar/wohl_firmware.aadl "$TMP/planted/wohl_firmware.aadl" 2>/dev/null; then
    echo "::error::planted control is vacuous: the sed changed nothing" >&2
    fail=1
elif "$SPAR_BIN" analyze --root "$CODEGEN_ROOT" --format json "$TMP/planted"/*.aadl \
        > "$TMP/planted.json" 2> "$TMP/planted.err"; then
    echo "::error::planted violation NOT caught: spar analyze exited 0 on a broken model" >&2
    tail -20 "$TMP/planted.err" >&2
    fail=1
# Structured assertion (spar 0.49.0: diagnostics[] carries analysis,
# message, severity beside the instance dump; spar#706/#707 will give
# this a first-class --expect): the failure must be THIS diagnostic,
# not merely any red — a parse error or a different analysis tripping
# first would hide a dead completeness check.
elif jq -e '.diagnostics[] | select(.severity == "error"
            and .analysis == "completeness"
            and (.message | test("unresolved implementation")))' \
        "$TMP/planted.json" > "$TMP/planted-hit.json"; then
    echo "   OK: planted violation caught by the completeness analysis:"
    jq -r '.message' "$TMP/planted-hit.json" | head -1 | sed 's/^/      /'
else
    echo "::error::planted violation failed for an UNEXPECTED reason (gate may be red for the wrong cause):" >&2
    jq -r '.diagnostics[] | select(.severity == "error") | "\(.analysis): \(.message)"' \
        "$TMP/planted.json" 2>/dev/null | head -10 >&2
    tail -5 "$TMP/planted.err" >&2
    fail=1
fi

if [ "$fail" -ne 0 ]; then
    echo "spar-gate: FAILED" >&2
    exit 1
fi
echo "spar-gate: PASS (drift clean, ${#ANALYZE_ROOTS[@]} roots analyzed, control red as expected)"
