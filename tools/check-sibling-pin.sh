#!/bin/sh
# Compares the rules_wasm_component sibling checkout's HEAD with the
# canonical pin in tools/deps/sibling-pins.env and fails on mismatch, so a
# local bazel run cannot silently build with different rules than CI (the
# MODULE.bazel local_path_override points at the sibling, and an old
# checkout there means every local bazel result used old rules).
#
# Usage: tools/check-sibling-pin.sh [sibling-dir]
#   sibling-dir defaults to ../rules_wasm_component next to this repo.
#   SIBLING_PINS_FILE overrides the pins file (for the self-test).
set -eu

repo_root="$(cd "$(dirname "$0")/.." && pwd)"
sib="${1:-$repo_root/../rules_wasm_component}"
pins="${SIBLING_PINS_FILE:-$repo_root/tools/deps/sibling-pins.env}"

pin="$(sed -n 's/^RULES_WASM_COMPONENT_REF=//p' "$pins")"
[ -n "$pin" ] || { echo "FAIL: no RULES_WASM_COMPONENT_REF in $pins"; exit 2; }
head="$(git -C "$sib" rev-parse HEAD 2>/dev/null)" \
  || { echo "FAIL: $sib is not a git checkout"; exit 2; }

if [ "$head" != "$pin" ]; then
  echo "FAIL: sibling $sib is at $head"
  echo "      the pin is          $pin"
  echo "a local bazel run would use different rules than CI; update the"
  echo "sibling (fetch, then merge --ff-only the pin) before building"
  exit 1
fi
echo "OK: sibling checkout matches the pin $pin"
