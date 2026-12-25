#!/usr/bin/env bash
# rivet: verifies SWREQ-REL-001
#
# Fixture-driven oracle for the evidence-bundle machinery (SWV-REL-001).
# Runs on every PR without building the producer tools. The negative
# controls are the point: a verifier that cannot fail verifies nothing.
#
#   green:  assembled bundle passes its own verify.sh (stub verifier)
#   red 1:  no signature verifier on PATH          -> verify.sh fails
#   red 2:  a tampered evidence file               -> verify.sh fails
#   red 3:  condition not shown and not justified  -> verify.sh fails
#   red 3b: witness report that measured nothing, does not say what it
#           measured, or is about another program   -> verify.sh fails
#   red 4:  verifier that rejects the signature    -> verify.sh fails
#   red 5:  verifier exits non-zero despite phrase -> verify.sh fails
#
# The stub verifier exercises the wiring, not the crypto. The real
# signature path runs with the sigil binary in the release workflow and
# in CI's sigil-attest gate (which includes its own tamper control).
set -euo pipefail
cd "$(dirname "$0")/.."

WORK="$(mktemp -d "${TMPDIR:-/tmp}/wohl-evidence.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT

# ── fixtures ──────────────────────────────────────────────────────────
F="$WORK/fixtures"; mkdir -p "$F"
printf '{"artifacts": 70, "coverage": "fixture"}\n' > "$F/coverage.json"
printf 'artifacts:\n  - id: FIXTURE-001\n'          > "$F/trace-export.yaml"
# Mirrors the output of the witness gate (crates/wohl-lease/witness/
# check-mcdc.sh): the contract lines verify.sh gates on.
report() { # program, decisions, conditions, shown, gaps, dead, justified lines
    local i
    echo "not-measured: Matter seam (fixture)"
    echo "measured-program: $1"
    printf 'decisions-total: %s\nconditions-total: %s\nconditions-shown: %s\ngap-total: %s\ndead-total: %s\n' "$2" "$3" "$4" "$5" "$6"
    for ((i = 0; i < $7; i++)); do echo "not-shown: engine.rs:10 c$i gap constant | fixture reason, long enough to count"; done
    echo "PASS: fixture"
}
report wohl-lease 2 5 3 1 1 2 > "$F/mcdc-report.txt"
printf 'not-really-wasm-but-signed-bytes\n'         > "$F/signed.wasm"
printf 'fixture-public-key\n'                       > "$F/signing.pub"
printf 'fixture tooling: this is a test bundle\n'   > "$F/TOOLING.txt"

# Stub verifiers (wiring only — see header).
BIN_OK="$WORK/bin-ok"; mkdir -p "$BIN_OK"
printf '#!/bin/sh\necho "Signature is valid"\n' > "$BIN_OK/sigil"
chmod +x "$BIN_OK/sigil"
BIN_BAD="$WORK/bin-bad"; mkdir -p "$BIN_BAD"
printf '#!/bin/sh\necho "Signature is INVALID"\n' > "$BIN_BAD/sigil"
chmod +x "$BIN_BAD/sigil"
# Perverse verifier: prints the success phrase but exits non-zero — pins the
# exit-code gate independently of the phrase gate.
BIN_EXIT1="$WORK/bin-exit1"; mkdir -p "$BIN_EXIT1"
printf '#!/bin/sh\necho "Signature is valid"\nexit 1\n' > "$BIN_EXIT1/sigil"
chmod +x "$BIN_EXIT1/sigil"

assemble() { # $1 = witness report file, $2 = out dir
    tools/evidence-bundle.sh --version vTEST \
        --coverage "$F/coverage.json" --trace-export "$F/trace-export.yaml" \
        --witness-report "$1" --signed-wasm "$F/signed.wasm" \
        --pubkey "$F/signing.pub" --tooling "$F/TOOLING.txt" --out "$2" >/dev/null
    tar -xzf "$2/wohl-vTEST-evidence-bundle.tar.gz" -C "$2"
}

# Minimal PATH so no real sigil/wsc leaks in from the host.
BASE_PATH="/usr/bin:/bin"

# ── green: intact bundle + stub verifier ──────────────────────────────
G="$WORK/green"; mkdir -p "$G"; assemble "$F/mcdc-report.txt" "$G"
PATH="$BIN_OK:$BASE_PATH" "$G/wohl-vTEST-evidence/verify.sh" >/dev/null \
    || { echo "FAIL: intact bundle did not verify"; exit 1; }
echo "ok: intact bundle verifies"

# Each red control must fail AND fail at ITS check — a non-zero exit for an
# unrelated earlier reason would leave the control vacuous.
expect_fail() { # $1 = label, $2 = expected FAIL-message fragment; stdin-less run via $3...
    local label="$1" frag="$2"; shift 2
    local out
    if out="$("$@" 2>&1)"; then
        echo "FAIL: $label — verify.sh passed"; exit 1
    fi
    printf '%s\n' "$out" | grep -q "$frag" \
        || { echo "FAIL: $label — failed, but not at the expected check (wanted '$frag', got: $out)"; exit 1; }
    echo "ok: $label"
}

# ── red 1: no verifier available ──────────────────────────────────────
run_noverifier() { PATH="$BASE_PATH" SIGIL='' "$G/wohl-vTEST-evidence/verify.sh"; }
expect_fail "refuses without a signature verifier" "no signature verifier" run_noverifier

# ── red 2: tampered evidence file ─────────────────────────────────────
T="$WORK/tamper"; mkdir -p "$T"; assemble "$F/mcdc-report.txt" "$T"
printf 'tampered\n' >> "$T/wohl-vTEST-evidence/trace/trace-export.yaml"
run_tampered() { PATH="$BIN_OK:$BASE_PATH" "$T/wohl-vTEST-evidence/verify.sh"; }
expect_fail "rejects a tampered file" "checksum mismatch" run_tampered

# ── red 3: a condition that is only counted, not justified ────────────
CASE=0
red_report() { # $1 = label, $2 = message; the changed report is in $F/bad.txt
    CASE=$((CASE + 1))
    BAD="$WORK/report$CASE"; mkdir -p "$BAD"; assemble "$F/bad.txt" "$BAD"
    expect_fail "$1" "$2" run_bad
}
run_bad() { PATH="$BIN_OK:$BASE_PATH" "$BAD/wohl-vTEST-evidence/verify.sh"; }
report wohl-lease 2 5 3 1 1 1 > "$F/bad.txt"
red_report "rejects a condition that is not shown and not justified" "but 1 are justified"
report wohl-lease 2 5 3 1 1 2 | sed 's/c1 gap constant | .*/c1 gap constant |/' > "$F/bad.txt"
red_report "rejects a justification without a reason" "but 1 are justified"
report wohl-lease 2 5 3 1 0 1 > "$F/bad.txt"
red_report "rejects condition counts that do not add up" "do not add up"

# ── red 3b: nothing measured, does not say, or another program ────────
report wohl-lease 0 0 0 0 0 0 > "$F/bad.txt"
red_report "rejects a report that measured nothing" "measured 0 decisions"
report wohl-lease 2 2 0 2 0 2 > "$F/bad.txt"
red_report "rejects a report that showed nothing" "showed 0 conditions"
report wohl-lease 2 5 3 1 1 2 | grep -v '^decisions-total' > "$F/bad.txt"
red_report "rejects a report without a decision count" "no single 'decisions-total"
{ report wohl-lease 2 5 3 1 1 2; echo "decisions-total: 9"; } > "$F/bad.txt"
red_report "rejects a report with two decision counts" "no single 'decisions-total"
report matter-seam 1 2 2 0 0 0 > "$F/bad.txt"
red_report "rejects the Matter seam as evidence" "not the witness report of the wohl-lease engine"
printf 'decisions-total: 1\ngap-total: 0\n' > "$F/bad.txt"
red_report "rejects a report that names no program" "not the witness report of the wohl-lease engine"
report wohl-lease 2 5 3 1 1 2 | grep -v '^PASS' > "$F/bad.txt"
red_report "rejects the report of a red gate" "has no PASS line"

# ── red 4: verifier rejects the signature ─────────────────────────────
run_badsig() { PATH="$BIN_BAD:$BASE_PATH" "$G/wohl-vTEST-evidence/verify.sh"; }
expect_fail "rejects a bad signature verdict" "did not verify" run_badsig

# ── red 5: verifier exits non-zero despite printing the phrase ────────
run_exit1() { PATH="$BIN_EXIT1:$BASE_PATH" "$G/wohl-vTEST-evidence/verify.sh"; }
expect_fail "rejects a non-zero verifier exit" "exited non-zero" run_exit1

# ── red 6: trace file MISSING and dropped from the manifest ───────────
# The checksum step passes over whatever the manifest lists, so a producer
# bug that both loses the file and omits its manifest line must be caught
# by the dedicated presence check, not ride through vacuously green.
M="$WORK/notrace"; mkdir -p "$M"; assemble "$F/mcdc-report.txt" "$M"
rm "$M/wohl-vTEST-evidence/trace/trace-export.yaml"
grep -v 'trace/trace-export.yaml' "$M/wohl-vTEST-evidence/MANIFEST.sha256" \
    > "$M/manifest.tmp" && mv "$M/manifest.tmp" "$M/wohl-vTEST-evidence/MANIFEST.sha256"
run_notrace() { PATH="$BIN_OK:$BASE_PATH" "$M/wohl-vTEST-evidence/verify.sh"; }
expect_fail "rejects a missing trace file (even when the manifest omits it)" \
    "trace/trace-export.yaml missing or empty" run_notrace

# ── red 7: trace file EMPTY with a matching manifest entry ────────────
# sha256 of the empty string is a valid checksum, so an emptied file with a
# refreshed manifest line passes step 1 — the -s presence check is what
# must go red.
E="$WORK/emptytrace"; mkdir -p "$E"; assemble "$F/mcdc-report.txt" "$E"
: > "$E/wohl-vTEST-evidence/trace/trace-export.yaml"
EMPTY_SHA="e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
sed "s|^[0-9a-f]\{64\}\(  ./trace/trace-export.yaml\)\$|$EMPTY_SHA\1|" \
    "$E/wohl-vTEST-evidence/MANIFEST.sha256" > "$E/manifest.tmp" \
    && mv "$E/manifest.tmp" "$E/wohl-vTEST-evidence/MANIFEST.sha256"
run_emptytrace() { PATH="$BIN_OK:$BASE_PATH" "$E/wohl-vTEST-evidence/verify.sh"; }
expect_fail "rejects an empty trace file (checksum alone would pass)" \
    "trace/trace-export.yaml missing or empty" run_emptytrace

# ── red 8: corrupted content in the signed component ──────────────────
# sigil#395 (fixed in sigil v0.12.2, which binds the attested output hash
# to the module; control kept as defense in depth): `wsc verify-chain`
# before that fix passes a one-bit-flipped component, so the
# bundle's own re-hash (step 1, MANIFEST.sha256 covers the signed wasm) is
# what must catch content tampering. This control plants the flip and
# watches the checksum step go red — if it ever passes, verify.sh has
# started trusting the signature tool for content integrity.
B="$WORK/bitflip"; mkdir -p "$B"; assemble "$F/mcdc-report.txt" "$B"
WASM="$B/wohl-vTEST-evidence/attestation/wohl-matter-composed.signed.wasm"
# Corrupt one byte in place (dd, not a scripting runtime). The byte value
# 0x00 differs from the fixture's first byte, so content changes while the
# file keeps its length and its manifest line.
dd if=/dev/zero of="$WASM" bs=1 count=1 conv=notrunc 2>/dev/null
run_bitflip() { PATH="$BIN_OK:$BASE_PATH" "$B/wohl-vTEST-evidence/verify.sh"; }
expect_fail "rejects a corrupted-content signed component (sigil#395 class)" \
    "checksum mismatch against MANIFEST.sha256" run_bitflip

echo "PASS: evidence-bundle machinery — 1 green, 17 red controls"
