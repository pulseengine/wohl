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

echo "== 4. Manifest split: every .wit is generated XOR hand-written"
# spar/wit-codegen.tsv lists the generated set (path <TAB> root);
# wit/HANDWRITTEN.txt lists the hand-written set, and may only shrink.
grep -v '^#' spar/wit-codegen.tsv | cut -f1 | sort > "$TMP/gen.list"
grep -v '^#' wit/HANDWRITTEN.txt | cut -f1 | sort > "$TMP/hand.list"
# Owner rule (2026-12-05): every hand-written entry cites the open spar
# issue blocking its generation (blocked-by column, e.g. spar#709).
if grep -v '^#' wit/HANDWRITTEN.txt | awk -F'\t' '$2 !~ /^spar#[0-9]+$/ { print; bad=1 } END { exit !bad }'; then
    echo "::error::wit/HANDWRITTEN.txt entries above lack a blocked-by spar issue (path<TAB>spar#N)" >&2
    fail=1
fi
git ls-files '*.wit' | sort > "$TMP/all.list"
sort "$TMP/gen.list" "$TMP/hand.list" > "$TMP/union.list"
if ! diff -u "$TMP/union.list" "$TMP/all.list"; then
    echo "::error::WIT manifest split broken: the lists above differ — every tracked .wit must be in exactly one of spar/wit-codegen.tsv and wit/HANDWRITTEN.txt" >&2
    fail=1
elif [ "$(sort -u "$TMP/union.list" | wc -l)" -ne "$(wc -l < "$TMP/union.list")" ]; then
    echo "::error::a .wit file appears in BOTH manifests:" >&2
    sort "$TMP/union.list" | uniq -d >&2
    fail=1
else
    echo "   OK: $(wc -l < "$TMP/gen.list" | tr -d ' ') generated + $(wc -l < "$TMP/hand.list" | tr -d ' ') hand-written, no overlap, no stray"
fi

# Shrink-only: no line may be ADDED to HANDWRITTEN relative to the base
# branch. New WIT surfaces must arrive generated.
BASE_REF=${SPAR_GATE_BASE:-origin/main}
if git rev-parse -q --verify "$BASE_REF" >/dev/null \
    && git cat-file -e "$BASE_REF:wit/HANDWRITTEN.txt" 2>/dev/null; then
    git show "$BASE_REF:wit/HANDWRITTEN.txt" | grep -v '^#' | cut -f1 | sort > "$TMP/hand.base"
    if comm -13 "$TMP/hand.base" "$TMP/hand.list" | grep .; then
        echo "::error::wit/HANDWRITTEN.txt grew (lines above are new): the hand-written list only shrinks — new WIT must be generated from the AADL model" >&2
        fail=1
    else
        echo "   OK: hand-written list did not grow vs $BASE_REF"
    fi
else
    echo "   (no $BASE_REF copy of wit/HANDWRITTEN.txt; shrink-only check skipped)"
fi

echo "== 5. WIT syntax: every tracked .wit must parse (wasm-tools)"
# Per-file check: full resolution needs the cross-package deps tree
# (wohl + relay packages), which is the composition lane's job. Here a
# file passes when it parses, and an unresolved foreign package is
# tolerated — any other diagnostic (bad type name, top-level use items,
# recursive type) fails. spar found 9 such files that had never been
# parsed by anything (2026-12-05).
command -v wasm-tools >/dev/null || {
    echo "::error::wasm-tools not on PATH (varve layer not installed?)" >&2
    exit 1
}
is_deps_only() { grep -qi "package.*not found\|failed to find package\|no package named" "$1"; }
# Control for the classifier itself: a known syntax error must NOT be
# classified as deps-only, or this whole step is vacuous.
printf 'package a:b;\ninterface i { f: func() -> i32; }\n' > "$TMP/broken.wit"
if wasm-tools component wit "$TMP/broken.wit" > "$TMP/broken.log" 2>&1; then
    echo "::error::WIT classifier control broken: wasm-tools accepted a bad type" >&2
    fail=1
elif is_deps_only "$TMP/broken.log"; then
    echo "::error::WIT classifier control broken: a syntax error classified as deps-only" >&2
    fail=1
fi
wit_ok=0; wit_deps=0
while IFS= read -r f; do
    if wasm-tools component wit "$f" > "$TMP/wit.log" 2>&1; then
        wit_ok=$((wit_ok + 1))
    elif is_deps_only "$TMP/wit.log"; then
        wit_deps=$((wit_deps + 1))
    else
        echo "::error::WIT does not parse: $f" >&2
        head -6 "$TMP/wit.log" >&2
        fail=1
    fi
done < <(git ls-files '*.wit')
echo "   OK: $wit_ok parse+resolve, $wit_deps unresolved-foreign-deps-only (classifier control red as expected)"

if [ "$fail" -ne 0 ]; then
    echo "spar-gate: FAILED" >&2
    exit 1
fi
echo "spar-gate: PASS (drift clean, ${#ANALYZE_ROOTS[@]} roots analyzed, control red, manifests split, WIT parses)"
