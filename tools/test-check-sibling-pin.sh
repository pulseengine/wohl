#!/bin/sh
# Self-test for check-sibling-pin.sh: a mismatched sibling must fail (the
# red path), a matching one must pass. The fixture's HEAD cannot be chosen,
# so the match case writes the fixture's own HEAD into a temporary pins
# file via SIBLING_PINS_FILE.
set -eu

here="$(cd "$(dirname "$0")" && pwd)"
check="$here/check-sibling-pin.sh"
fix="$(mktemp -d "${TMPDIR:-/tmp}/sibling-pin-test.XXXXXX")"
trap 'rm -rf "$fix"' EXIT

git init -q "$fix/sib"
echo x > "$fix/sib/f"
git -C "$fix/sib" add -A
git -C "$fix/sib" -c user.email=t@invalid -c user.name=t \
  commit -qm fixture --no-gpg-sign
head="$(git -C "$fix/sib" rev-parse HEAD)"

# Red path: pin names a different commit -> the check must fail with exit 1.
printf 'RULES_WASM_COMPONENT_REF=%s\n' \
  "0000000000000000000000000000000000000000" > "$fix/pins-wrong.env"
if SIBLING_PINS_FILE="$fix/pins-wrong.env" sh "$check" "$fix/sib" >/dev/null 2>&1; then
  echo "FAIL: mismatched sibling was not detected"
  exit 1
fi
echo "PASS: mismatched sibling detected"

# Green path: pin equals the fixture's HEAD -> the check must pass.
printf 'RULES_WASM_COMPONENT_REF=%s\n' "$head" > "$fix/pins-right.env"
if ! SIBLING_PINS_FILE="$fix/pins-right.env" sh "$check" "$fix/sib" >/dev/null; then
  echo "FAIL: matching sibling was rejected"
  exit 1
fi
echo "PASS: matching sibling accepted"
