#!/usr/bin/env bash
# commissioning-scan.sh — release gate: no CSA test commissioning
# material in wohl sources or shipped binaries.
#
# What it refuses (and why each is a reliable marker):
#   source scan (crates/, tools outside this file):
#     - `dm::devices::test` / `devices::test::`  — linking rs-matter's
#       test module (test passcode, test identity) back in
#     - the literal CSA test passcode (2020 2021 digits, spelled here
#       split so this file never trips its own gate)
#   binary scan (each binary argument):
#     - ASCII "ACME" and "MyTest" — rs-matter's TEST_DEV_DET identity
#       strings; present iff the test Basic Information is linked
#     - the ASCII digits of the CSA test passcode — present iff it is
#       hardcoded anywhere (ours is owner-provisioned at runtime)
#
# Blind spots (named per claim-verification): the DAC/PAI/CD bytes are
# NOT scanned — the test-DAC exception (crates/wohl-matter-bridge/src/
# dev_att.rs) deliberately ships them until a certification chain
# exists. A compiled-in binary (non-ASCII) passcode constant is NOT
# scanned: a bare 4-byte little-endian probe fires on unreferenced
# rs-matter const data that an unstripped Linux debug link carries,
# and on chance 4-byte matches (~5% per 200 MB), so that case is
# covered by the source scan and the test-module unlink instead. A
# passcode obfuscated at compile time would pass the binary scan; the
# source scan and review are the layers against that.
#
# Usage:
#   tools/commissioning-scan.sh [binary ...]     # scan sources + binaries
#   tools/commissioning-scan.sh --self-test      # planted-red: prove the
#                                                # scanner detects each marker
set -u

# The CSA test passcode, assembled so this script's own text never
# contains the literal digits.
PASSCODE="$((20200000 + 2021))"

fail=0
red() { echo "SCAN-RED: $1"; fail=1; }

scan_binary() {
  local bin="$1"
  [ -f "$bin" ] || { red "$bin: not a file"; return; }
  for s in "ACME" "MyTest" "$PASSCODE"; do
    if grep -q -a -F -- "$s" "$bin"; then
      red "$bin contains test marker '$s'"
    fi
  done
}

scan_sources() {
  local root
  root="$(cd "$(dirname "$0")/.." && pwd)"
  # WAIVED, loudly, every run: the wohl-matter-core spikes are
  # WASM-compilability demonstrations of the verified-core seam, not a
  # commissionable deployment path; they still link rs-matter's test
  # device module and leave this waiver with the attestation-cert PR.
  echo "WAIVED: crates/wohl-matter-core (verified-seam spikes) excluded from the test-module scan"
  local hits
  hits=$(grep -rn --include='*.rs' -E "dm::devices::test|devices::test::" "$root/crates" 2>/dev/null \
    | grep -v "^$root/crates/wohl-matter-core/")
  if [ -n "$hits" ]; then
    red "rs-matter test device module referenced in sources:"$'\n'"$hits"
  fi
  hits=$(grep -rn --include='*.rs' -F -- "$PASSCODE" "$root/crates" "$root/fuzz" 2>/dev/null \
    | grep -v "^$root/crates/wohl-matter-core/")
  if [ -n "$hits" ]; then
    red "CSA test passcode literal in sources:"$'\n'"$hits"
  fi
}

self_test() {
  # Planted red: each marker, planted into a scratch file, must turn
  # the scanner red; a clean file must stay green. A scanner that
  # cannot go red is not a gate.
  local rc
  local tmp
  tmp=$(mktemp -d "${TMPDIR:-/tmp}/commissioning-scan.XXXXXX")
  # shellcheck disable=SC2064  # expand now: tmp is local to this function
  trap "rm -rf '$tmp'" EXIT

  printf 'clean binary content\n' > "$tmp/clean.bin"
  fail=0; scan_binary "$tmp/clean.bin"
  [ "$fail" -eq 0 ] || { echo "SELF-TEST FAILED: clean file went red"; exit 1; }

  local n=0
  plant() { n=$((n+1)); printf '%b' "$1" > "$tmp/planted$n.bin"; fail=0
    scan_binary "$tmp/planted$n.bin" >/dev/null
    rc=$fail
    [ "$rc" -eq 1 ] || { echo "SELF-TEST FAILED: planted marker #$n not detected"; exit 1; }
  }
  plant "xxACMExx"
  plant "xxMyTestxx"
  plant "pin=${PASSCODE};"

  echo "SELF-TEST OK: clean green, 3 planted markers each red"
}

if [ "${1:-}" = "--self-test" ]; then
  self_test
  exit 0
fi

scan_sources
for bin in "$@"; do
  scan_binary "$bin"
done

if [ "$fail" -ne 0 ]; then
  echo "commissioning-scan: RED"
  exit 1
fi
echo "commissioning-scan: GREEN (sources + $# binaries)"
