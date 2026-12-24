#!/usr/bin/env bash
# Entry point of the witness MC/DC gate (CI and the release call this path).
#
# 1. The Matter seam fixture in this folder: NOTHING MEASURED. rustc lowers its
#    one decision (`buffered || incoming`) without a branch, so witness finds 0
#    decisions. That is no MC/DC evidence and is not presented as any: its
#    output goes to stderr, never into the report. The step is red when witness
#    does find something, because then this text is wrong and a person must look.
# 2. The wohl-lease engine: the measured program. Its report on stdout is what
#    the gate and the release evidence bundle require.
#
# Usage:  WITNESS=/path/to/witness  crates/wohl-matter-core/witness/run-witness.sh
set -euo pipefail

export WITNESS="${WITNESS:?set WITNESS to the witness binary}"
cd "$(dirname "$0")"

seam() {
    local td w work n
    cargo build --release --target wasm32-unknown-unknown
    td="$(cargo metadata --format-version 1 --no-deps | jq -er .target_directory)"
    w="$td/wasm32-unknown-unknown/release/wohl_matter_seam_mcdc.wasm"
    test -f "$w" || { echo "::error::seam wasm not built at $w"; return 1; }
    work="$(mktemp -d "${TMPDIR:-/tmp}/run-witness.XXXXXX")"
    # The manifest of `instrument` is enough: no decision there, none to run.
    # (From v0.46.5 a run that measured nothing exits 1.)
    "$WITNESS" instrument "$w" -o "$work/i.wasm" || { rm -rf "$work"; return 1; }
    n="$(jq -er '.decisions | length' "$work/i.wasm.witness.json")" || { rm -rf "$work"; return 1; }
    rm -rf "$work"
    [ "$n" -eq 0 ] || { echo "::error::witness now finds $n decision(s) in the Matter seam: it is no longer 'nothing measured', update this script and the README"; return 1; }
    echo "Matter seam: NOTHING MEASURED (witness finds 0 decisions). This is not evidence."
}
seam >&2

echo "not-measured: Matter seam (witness finds 0 decisions there; no MC/DC statement about it)"
exec ../../wohl-lease/witness/run-witness.sh
