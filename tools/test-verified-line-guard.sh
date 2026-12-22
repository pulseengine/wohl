#!/bin/sh
# Regression test for .github/workflows/verified-line-guard.yml.
#
# Two behaviours of the guard's changed-file listing are pinned here:
#   1. a guarded file moved out of its folder is listed under both paths
#      (--no-renames), so the old path still matches the guard's pattern;
#   2. a guarded file with a non-ASCII name is listed raw, not quoted and
#      escaped (-z), so it matches the pattern as written in the tree.
#
# The diff invocation and the path pattern are read from the workflow file
# itself, not copied here, so a workflow edit that loses either flag turns
# this test red. Each case carries a control run proving the fixture still
# exercises the behaviour it is about.
set -eu

repo_root="$(cd "$(dirname "$0")/.." && pwd)"
workflow="$repo_root/.github/workflows/verified-line-guard.yml"

# The workflow's own changed-file pipeline and path pattern.
diff_cmd="$(sed -n 's/.*changed="\$(\(.*\))".*/\1/p' "$workflow")"
pattern="$(sed -n "s/.*grep -E '\([^']*\)'.*/\1/p" "$workflow")"
[ -n "$diff_cmd" ] || { echo "FAIL: no changed=\"\$(...)\" pipeline found in $workflow"; exit 1; }
[ -n "$pattern" ]  || { echo "FAIL: no grep -E pattern found in $workflow"; exit 1; }
printf 'workflow pipeline: %s\n' "$diff_cmd"
printf 'workflow pattern:  %s\n' "$pattern"

fixture="$(mktemp -d "${TMPDIR:-/tmp}/guard-selftest.XXXXXX")"
trap 'rm -rf "$fixture"' EXIT
cd "$fixture"
git init -q

ci() {
  git -c user.email=guard-selftest@invalid -c user.name=guard-selftest \
    commit -qm "$1" --no-gpg-sign
}

workflow_lists() { # $1: path that must appear in the workflow's listing
  changed="$(eval "$diff_cmd")"
  printf '%s\n' "$changed" | grep -E "$pattern" | grep -qx "$1"
}

# --- Case 1: guarded file moved out of its folder -------------------------
moved="crates/wohl-leak/plain/src/engine.rs"
mkdir -p "$(dirname "$moved")"
# Enough distinct content that the move is a clean rename candidate.
seq 1 40 | sed 's/^/\/\/ fixture line /' > "$moved"
git add -A && ci base1
BASE_SHA="$(git rev-parse HEAD)"
mkdir -p unguarded
git mv "$moved" unguarded/engine.rs
ci move
HEAD_SHA="$(git rev-parse HEAD)"
export BASE_SHA HEAD_SHA

# Control: with rename detection forced, the old path is hidden. If git
# ever stops folding this move into a rename, the fixture lost its subject.
if git diff -M --name-only "$BASE_SHA" "$HEAD_SHA" | grep -E "$pattern" | grep -qx "$moved"; then
  echo "FAIL (control 1): rename detection no longer hides the moved file;"
  echo "the fixture does not exercise the moved-file case."
  exit 1
fi
if workflow_lists "$moved"; then
  echo "PASS case 1: moved guarded file is listed under its old path"
else
  echo "FAIL case 1: the workflow's pipeline does not list the moved guarded"
  echo "file's old path ($moved). Listing was:"
  eval "$diff_cmd" | sed 's/^/  /'
  exit 1
fi

# --- Case 2: guarded file with a non-ASCII name ---------------------------
umlaut="crates/wohl-temp/plain/src/wärme.rs"
mkdir -p "$(dirname "$umlaut")"
echo '// a' > "$umlaut"
git add -A && ci base2
BASE_SHA="$(git rev-parse HEAD)"
echo '// b' >> "$umlaut"
git add -A && ci edit
HEAD_SHA="$(git rev-parse HEAD)"
export BASE_SHA HEAD_SHA

# Control: with default path quoting and newline output, the name comes out
# quoted and escaped and the pattern misses it. If git ever stops quoting,
# the fixture lost its subject.
if git -c core.quotePath=true diff --no-renames --name-only "$BASE_SHA" "$HEAD_SHA" \
  | grep -E "$pattern" | grep -qx "$umlaut"; then
  echo "FAIL (control 2): path quoting no longer hides the non-ASCII name;"
  echo "the fixture does not exercise the quoted-path case."
  exit 1
fi
if workflow_lists "$umlaut"; then
  echo "PASS case 2: non-ASCII guarded file is listed unquoted"
else
  echo "FAIL case 2: the workflow's pipeline does not list the non-ASCII"
  echo "guarded file as written in the tree ($umlaut). Listing was:"
  eval "$diff_cmd" | sed 's/^/  /'
  exit 1
fi

# --- Case 3: guarded file with a line break in its name -------------------
# -z output is raw, so the name arrives split across lines; the fragment that
# carries the guarded prefix must still match the pattern (the guarded
# directory names are fixed path components, so the prefix is never split).
nl_file="crates/wohl-air/plain/src/a
b.rs"
mkdir -p crates/wohl-air/plain/src
printf '// x\n' > "$nl_file"
git add -A && ci base3
BASE_SHA="$(git rev-parse HEAD)"
printf '// y\n' >> "$nl_file"
git add -A && ci edit3
HEAD_SHA="$(git rev-parse HEAD)"
export BASE_SHA HEAD_SHA

# Control: with path quoting and newline output, the name comes out escaped
# in one quoted line and the pattern misses it. If git ever stops quoting,
# the fixture lost its subject.
if git -c core.quotePath=true diff --no-renames --name-only "$BASE_SHA" "$HEAD_SHA" \
  | grep -qE "$pattern"; then
  echo "FAIL (control 3): path quoting no longer hides the line-break name;"
  echo "the fixture does not exercise the line-break case."
  exit 1
fi
if eval "$diff_cmd" | grep -qE "$pattern"; then
  echo "PASS case 3: guarded file with a line break in its name is recognised"
else
  echo "FAIL case 3: the workflow's pipeline does not recognise a guarded"
  echo "file whose name contains a line break. Listing was:"
  eval "$diff_cmd" | sed 's/^/  /'
  exit 1
fi

# --- Case 4: printed names carry no runner-significant sequences ----------
# The guard prints matching names to the log. The print pipeline (read from
# the workflow, not copied) must reduce names to a safe character set: no
# "::" and no "##[" may survive anywhere in a printed line, and every line
# gets the display indent.
print_cmd="$(grep -o "LC_ALL=C sed '[^']*'" "$workflow")"
[ -n "$print_cmd" ] || { echo "FAIL: no LC_ALL=C sed print pipeline found in $workflow"; exit 1; }
crafted="$(printf '%s\n' 'crates/wohl-leak/plain/src/x##[command]y.rs' '::stop-commands::z' 'a
::error::b')"
printed="$(printf '%s\n' "$crafted" | eval "$print_cmd")"
if printf '%s\n' "$printed" | grep -q '##\['; then
  echo "FAIL case 4: '##[' survives the print pipeline:"; printf '%s\n' "$printed"; exit 1
fi
if printf '%s\n' "$printed" | grep -q '::'; then
  echo "FAIL case 4: '::' survives the print pipeline:"; printf '%s\n' "$printed"; exit 1
fi
if printf '%s\n' "$printed" | grep -qv '^  '; then
  echo "FAIL case 4: a printed line lacks the display indent:"; printf '%s\n' "$printed"; exit 1
fi
echo "PASS case 4: printed names carry no runner-significant sequences"

echo "PASS: all guard listing behaviours hold"
