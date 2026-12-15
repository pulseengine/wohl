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
#   binary scan (each binary argument; the binary is stripped into a
#   scratch copy first when `strip` exists, so the probes see what
#   ships, not what a debug link's symbol/debug sections carry):
#     - ASCII "ACME" and "MyTest" — rs-matter's TEST_DEV_DET identity
#       strings; present iff the test Basic Information is linked
#     - the ASCII digits of the CSA test passcode — present iff it is
#       hardcoded anywhere (ours is owner-provisioned at runtime)
#     - its 4-byte LE u32 encoding — present iff a compiled-in
#       BasicCommData carries it
#
# Blind spots (named per claim-verification): the DAC/PAI/CD bytes are
# NOT scanned — the test-DAC exception (crates/wohl-matter-bridge/src/
# dev_att.rs) deliberately ships them until a certification chain
# exists. The LE32 probe has a chance-match floor (~5% per 200 MB of
# scanned bytes). A passcode obfuscated at compile time would pass the
# binary scan; the source scan and review are the layers against that.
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
  # Scan a stripped scratch copy: symbol and debug sections are not
  # shipped semantics. strip failing (not an object file) falls back
  # to the raw bytes, so the self-test's planted text files still scan.
  local subject="$bin"
  local scratch=""
  if command -v strip >/dev/null; then
    scratch=$(mktemp "${TMPDIR:-/tmp}/commissioning-scan-bin.XXXXXX")
    if cp "$bin" "$scratch" && strip "$scratch" 2>/dev/null; then
      subject="$scratch"
    fi
  fi
  for s in "ACME" "MyTest" "$PASSCODE"; do
    if grep -q -a -F -- "$s" "$subject"; then
      red "$bin contains test marker '$s'"
    fi
  done
  # 4-byte little-endian u32 of the test passcode. Debug builds are
  # waived, loudly: a Linux debug link does not dead-strip, so
  # rs-matter's unconditionally compiled test-module const data lands
  # in a loadable section regardless of use (measured on CI: the probe
  # fires on the STRIPPED debug binary). Release artifacts — what
  # ships — keep the probe; a red there is a real finding.
  case "$bin" in
    */debug/*)
      echo "WAIVED: LE32 probe skipped on debug build $bin (unstripped-link const data; release artifacts keep the probe)"
      ;;
    *)
      local le_hex
      le_hex=$(printf '%08x' "$PASSCODE" | sed -E 's/(..)(..)(..)(..)/\4\3\2\1/')
      if xxd -p "$subject" | tr -d '\n' | grep -q -- "$le_hex"; then
        red "$bin contains the test passcode as LE32 bytes (stripped copy)"
      fi
      ;;
  esac
  [ -n "$scratch" ] && rm -f "$scratch"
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
  # LE32 bytes of the passcode, embedded in noise. strip refuses the
  # plain file, so the raw-bytes fallback is what detects it.
  local le_hex esc
  le_hex=$(printf '%08x' "$PASSCODE" | sed -E 's/(..)(..)(..)(..)/\4\3\2\1/')
  esc=$(echo "$le_hex" | sed -E 's/(..)/\\x\1/g')
  plant "noise${esc}noise"

  echo "SELF-TEST OK: clean green, 4 planted markers each red"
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
