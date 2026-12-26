#!/bin/sh
set -eu

script=$(git rev-parse --show-toplevel)/.github/scripts/ci-ok.sh
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
failed=0

table='changes always
tooling always
secrets always
lint rust
test rust
msrv rust
arm64 rust
packaging packaging
docs docs
plugin plugin
site site
contribution contribution'

green=$(printf '%s\n' "$table" | jq -Rn '
  [inputs | split(" ")[0] | {key: ., value: {result: "success", outputs: {}}}]
  | from_entries
  | .changes.outputs = {rust: "true", packaging: "true", docs: "true",
      plugin: "true", site: "true", contribution: "true"}')

edit() {
  printf '%s' "$green" | jq -c "$1"
}

# A failing run must print only to stderr, and a passing run only to stdout.
check() {
  name=$1
  expected_status=$2
  expected=$3
  needs=$4
  status=0
  NEEDS=$needs sh "$script" >"$tmp/out" 2>"$tmp/err" || status=$?
  if [ "$expected_status" -eq 0 ]; then
    used=$tmp/out
    unused=$tmp/err
  else
    used=$tmp/err
    unused=$tmp/out
  fi
  actual=$(LC_ALL=C sort "$used")
  expected=$(printf '%s\n' "$expected" | LC_ALL=C sort)
  if [ "$status" -ne "$expected_status" ] || [ "$actual" != "$expected" ] || [ -s "$unused" ]; then
    printf 'FAIL %s: expected exit %s, got %s\n' "$name" "$expected_status" "$status"
    printf 'expected:\n%s\nstdout:\n' "$expected"
    cat "$tmp/out"
    printf 'stderr:\n'
    cat "$tmp/err"
    failed=1
  fi
}

jobs_status=0
jobs=$(sh "$script" --jobs) || jobs_status=$?
if [ "$jobs_status" -ne 0 ] || [ "$jobs" != "$table" ]; then
  printf 'FAIL --jobs: exit %s, got:\n%s\n' "$jobs_status" "$jobs"
  failed=1
fi

check 'all green' 0 'ci-ok: 12 jobs passed, 0 not needed' "$green"

check 'docs-only change with the other jobs skipped' 0 'ci-ok: 5 jobs passed, 7 not needed' \
  "$(edit '.changes.outputs += {rust: "false", packaging: "false", plugin: "false", contribution: "false"}
    | (.lint, .test, .msrv, .arm64, .packaging, .plugin, .contribution).result = "skipped"')"

check 'a job that was not needed may still succeed' 0 'ci-ok: 12 jobs passed, 0 not needed' \
  "$(edit '.changes.outputs.rust = "false"')"

while read -r job group; do
  check "$job skipped while needed" 1 "ci-ok: $job was skipped but this change needs it" \
    "$(edit ".[\"$job\"].result = \"skipped\"")"
  if [ "$group" = always ]; then
    check "$job skipped with every group false" 1 "ci-ok: $job was skipped but this change needs it" \
      "$(edit ".changes.outputs |= map_values(\"false\") | .[\"$job\"].result = \"skipped\"")"
  else
    check "$job skipped with only its group false" 0 'ci-ok: 11 jobs passed, 1 not needed' \
      "$(edit ".changes.outputs.$group = \"false\" | .[\"$job\"].result = \"skipped\"")"
  fi
done <<ROWS
$table
ROWS

check 'failed job' 1 'ci-ok: test ended failure' "$(edit '.test.result = "failure"')"
check 'cancelled job' 1 'ci-ok: test ended cancelled' "$(edit '.test.result = "cancelled"')"
check 'failed job of a false group' 1 'ci-ok: site ended failure' \
  "$(edit '.changes.outputs.site = "false" | .site.result = "failure"')"

for group in rust packaging docs plugin site contribution; do
  message="ci-ok: changes gave no verdict for $group (output neither true nor false)"
  check "no $group output" 1 "$message" "$(edit "del(.changes.outputs.$group)")"
  check "empty $group output" 1 "$message" "$(edit ".changes.outputs.$group = \"\"")"
  check "odd $group output" 1 "$message" "$(edit ".changes.outputs.$group = \"yes\"")"
done

check 'unknown job' 1 'ci-ok: unknown job extra' "$(edit '.extra = {result: "success"}')"
check 'unknown job that failed' 1 'ci-ok: unknown job extra
ci-ok: extra ended failure' "$(edit '.extra = {result: "failure"}')"
check 'missing job' 1 'ci-ok: job arm64 is missing' "$(edit 'del(.arm64)')"
check 'missing changes job' 1 'ci-ok: job changes is missing
ci-ok: changes gave no verdict for rust (output neither true nor false)
ci-ok: changes gave no verdict for packaging (output neither true nor false)
ci-ok: changes gave no verdict for docs (output neither true nor false)
ci-ok: changes gave no verdict for plugin (output neither true nor false)
ci-ok: changes gave no verdict for site (output neither true nor false)
ci-ok: changes gave no verdict for contribution (output neither true nor false)' "$(edit 'del(.changes)')"

check 'every problem is listed' 1 'ci-ok: lint ended failure
ci-ok: test was skipped but this change needs it
ci-ok: job docs is missing
ci-ok: unknown job extra' \
  "$(edit '.lint.result = "failure" | .test.result = "skipped" | del(.docs) | .extra = {result: "success"}')"

invalid='ci-ok: NEEDS is not valid JSON'
check 'text that is not JSON' 1 "$invalid" 'not json'
check 'truncated JSON' 1 "$invalid" '{"lint":'
check 'empty NEEDS' 1 "$invalid" ''
check 'JSON that is not an object' 1 "$invalid" '[]'
check 'two JSON documents' 1 "$invalid" "$green $green"

exit "$failed"
