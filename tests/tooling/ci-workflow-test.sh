#!/bin/sh
# usage: ci-workflow-test.sh [WORKFLOW_DIR]
# Checks the workflows' wiring. It reads YAML by indentation, because no YAML library is certain
# to be installed. Without an argument it also proves that each check can fail.
# The ${{ }} strings are workflow text, which the shell must not expand.
# shellcheck disable=SC2016
set -eu

root=$(git rev-parse --show-toplevel)
given=$#
dir=${1:-$root/.github/workflows}
ci=$dir/ci.yml
failed=0

fail() {
  printf 'FAIL %s\n' "$1"
  failed=1
}

# Prints each line of one job without its indentation.
job_block() {
  JOB=$1 awk '
    /^[^# ]/ || /^  [^# ]/ { inside = ($0 == "  " ENVIRON["JOB"] ":"); next }
    inside { sub(/^ +/, ""); print }
  ' "$ci"
}

require_line() {
  job_block "$1" | grep -qxF -- "$2" || fail "job $1 lacks the line: $2"
}

table=$(sh "$root/.github/scripts/ci-ok.sh" --jobs)
pins=$(sh "$root/tests/tooling/setup.sh" --versions)

# "job NAME", "if NAME CONDITION", "continue-on-error NAME VALUE" and "needs NAME DEPENDENCY" lines.
facts=$(awk '
  /^[^# ]/ { jobs = ($0 ~ /^jobs:[ \t]*$/); key = ""; next }
  !jobs { next }
  /^  [^# ]/ { job = $1; sub(/:$/, "", job); print "job", job; key = ""; next }
  /^    [^# -]/ {
    key = $1
    sub(/:.*/, "", key)
    gsub(/["\047]/, "", key)
    value = $0
    sub(/^    [^:]*:[ \t]*/, "", value)
    if (key == "if" || key == "continue-on-error") print key, job, value
    if (key == "needs") {
      gsub(/[][,]/, " ", value)
      count = split(value, names, " ")
      for (i = 1; i <= count; i++) print "needs", job, names[i]
    }
    next
  }
  key == "needs" && /^ +- / { print "needs", job, $2 }
' "$ci")

fact() {
  printf '%s\n' "$facts" | awk -v kind="$1" -v job="$2" '
    $1 == kind && $2 == job { sub(/^[^ ]+ [^ ]+ /, ""); print }'
}

jobs=$(printf '%s\n' "$facts" | awk '$1 == "job" && $2 != "ci-ok" { print $2 }')
judged=$(fact needs ci-ok)
listed=$(printf '%s\n' "$table" | awk '{ print $1 }')

has() {
  printf '%s\n' "$1" | grep -qxF -- "$2"
}

for job in $jobs; do
  has "$listed" "$job" || fail "job $job is not in ci-ok.sh --jobs"
  has "$judged" "$job" || fail "job $job is not in ci-ok's needs list"
done
for job in $listed; do
  has "$jobs" "$job" || fail "ci-ok.sh --jobs lists $job, which ci.yml does not have"
done
for job in $judged; do
  has "$jobs" "$job" || fail "ci-ok needs $job, which ci.yml does not have"
done

while read -r job group; do
  has "$jobs" "$job" || continue
  # A tolerated failure reaches ci-ok as success.
  ! job_block "$job" | grep -v '^ *#' | grep -q 'continue-on-error' ||
    fail "job $job must not set continue-on-error"
  if [ "$group" = always ]; then
    [ -z "$(fact if "$job")" ] || fail "job $job always runs, so it takes no if"
    [ -z "$(fact needs "$job")" ] || fail "job $job always runs, so it takes no needs"
  else
    [ "$(fact if "$job")" = "needs.changes.outputs.$group == 'true'" ] ||
      fail "job $job must run only if needs.changes.outputs.$group == 'true'"
    [ "$(fact needs "$job")" = changes ] || fail "job $job must need changes and nothing else"
  fi
done <<EOF
$table
EOF

for group in $(printf '%s\n' "$table" | awk '$2 != "always" { print $2 }' | uniq); do
  require_line changes "$group: \${{ steps.select.outputs.$group }}"
done

# A skipped required check counts as passed, and !cancelled() would let ci-ok be skipped.
[ "$(fact if ci-ok)" = 'always()' ] || fail 'ci-ok must run if always()'
[ -z "$(fact continue-on-error ci-ok)" ] || fail 'ci-ok must not set continue-on-error'
# Compared whole, because any further key could skip the verdict or hide its failure.
steps=$(awk '
  /^[ \t]*(#|$)/ { next }
  /^  [^ ]/ { inside = ($0 == "  ci-ok:") }
  !inside { next }
  /^      - / { printf "\n%s", substr($0, 7); step = 1; next }
  /^       / { if (step) printf "|%s", substr($0, 7); next }
  { step = 0 }
  END { print "" }
' "$ci")
has "$steps" '- env:|    NEEDS: ${{ toJSON(needs) }}|  run: sh .github/scripts/ci-ok.sh' ||
  fail 'ci-ok must have a step that only sets NEEDS and runs ci-ok.sh'

# A missing site script must fail the job, so neither call may be made conditional.
require_line site '- run: sh site/build.sh "$RUNNER_TEMP/site"'
require_line site '- run: sh site/check.sh "$RUNNER_TEMP/site"'
require_line site '- run: cmp llms.txt "$RUNNER_TEMP/site/llms.txt"'

require_line msrv 'run: rustup toolchain install "$MSRV" --profile minimal'
require_line msrv 'run: cargo "+$MSRV" check --workspace --all-targets --locked'
[ "$(job_block msrv | grep -cxF -- 'MSRV: ${{ steps.msrv.outputs.version }}')" -eq 2 ] ||
  fail 'job msrv must pass the version to both steps through env'

! grep -Eq '[$][{][{][^}]*secrets[.[]|secrets: inherit' "$ci" ||
  fail 'ci.yml runs on pull requests, so it must use no secret'

# Nothing here pushes, so no later step needs the token left in the git config.
checkouts=$(grep -c '^ *- uses: actions/checkout@' "$ci")
unpersisted=$(awk '
  /^ *- uses: actions\/checkout@/ { checkout = 1; next }
  /^ *- / || /^  [^ ]/ { checkout = 0 }
  checkout && /^ *persist-credentials: false$/ { count++; checkout = 0 }
  END { print count + 0 }
' "$ci")
[ "$checkouts" -eq "$unpersisted" ] || fail 'every checkout in ci.yml must set persist-credentials: false'

# A workflow skipped by a filter leaves its required check pending forever.
awk '
  /^[^# ]/ { on = ($0 ~ /^on:[ \t]*$/); trigger = 0; next }
  /^[ \t]*(#|$)/ { next }
  on && /^  [^ ]/ { trigger = ($0 ~ /^  pull_request:/); if (trigger) bare = ($0 ~ /^  pull_request:[ \t]*$/); next }
  trigger { bare = 0 }
  END { exit !bare }
' "$ci" || fail 'ci.yml must run on pull_request without filters'

! grep -Eq '^[^#]*(:[ \t]*write([ \t]|$)|write-all)' "$ci" || fail 'ci.yml must not grant a write permission'

# Each of these, if wrong, lets a check pass while looking at the wrong thing or at nothing.
for job in changes secrets contribution; do
  require_line "$job" 'fetch-depth: 0'
done
require_line changes 'HEAD_REPO: ${{ github.event.pull_request.head.repo.full_name }}'
require_line changes 'REPO: ${{ github.repository }}'
require_line changes 'REF_NAME: ${{ github.ref_name }}'
require_line changes 'SHA: ${{ github.sha }}'
require_line changes 'BEFORE: ${{ github.event.before }}'
require_line changes 'run: sh .github/scripts/tested-tree.sh record "$RUNNER_TEMP" >> "$GITHUB_OUTPUT"'
# main skips a job by the tree the changes job recorded, so every job must test that checkout.
! grep -Eq '^ +ref:' "$ci" || fail 'ci.yml must not check out another ref'
require_line contribution 'BASE_SHA: ${{ github.event.pull_request.base.sha }}'
require_line contribution 'HEAD_SHA: ${{ github.event.pull_request.head.sha }}'
require_line contribution 'run: sh .github/scripts/contribution.sh "$RUNNER_TEMP/body" "$BASE_SHA" "$HEAD_SHA"'
require_line contribution 'pull-requests: read'

set --
for file in "$dir"/*.yml "$dir"/*.yaml; do
  [ ! -f "$file" ] || set -- "$@" "$file"
done
[ "$#" -gt 0 ] || { fail "no workflow found in $dir"; exit 1; }

problems=$(
  awk '
    /^[ \t]*(- )?uses:/ {
      ref = $0
      sub(/^[ \t]*(- )?uses:[ \t]*/, "", ref)
      sub(/[ \t]+#.*/, "", ref)
      gsub(/["\047 \t]/, "", ref)
      if (!sub(/^[^@]+@/, "", ref) || length(ref) != 40 || ref ~ /[^0-9a-f]/)
        printf "%s:%d: action is not pinned to a full commit: %s\n", FILENAME, FNR, $0
    }
  ' "$@"

  awk '
    function close_step() {
      if (cache != "" && !guarded) print cache ": rust-cache step lacks the save-if line for main"
      cache = ""
      guarded = 0
    }
    FNR == 1 { close_step(); dash = -1 }
    /^[ \t]*(#|$)/ { next }
    {
      indent = match($0, /[^ ]/) - 1
      text = substr($0, indent + 1)
    }
    dash >= 0 && indent <= dash { close_step(); dash = -1 }
    dash < 0 && text ~ /^- / { dash = indent }
    text ~ /^(- )?uses:[ \t]*["\047]?Swatinem\/rust-cache@/ { cache = FILENAME ":" FNR }
    text == "save-if: ${{ github.ref == \047refs/heads/main\047 }}" { guarded = 1 }
    END { close_step() }
  ' "$@"

  PINS=$pins awk '
    BEGIN {
      count = split(ENVIRON["PINS"], lines, "\n")
      for (i = 1; i <= count; i++) {
        split(lines[i], pair, " ")
        pin[pair[1]] = pair[2]
      }
    }
    /^[ \t]*(- )?tool:/ {
      value = $0
      sub(/^[ \t]*(- )?tool:[ \t]*/, "", value)
      sub(/[ \t]+#.*/, "", value)
      gsub(/["\047 \t]/, "", value)
      count = split(value, items, ",")
      for (i = 1; i <= count; i++) {
        if (split(items[i], tool, "@") != 2 || tool[2] == "")
          printf "%s:%d: tool %s has no version\n", FILENAME, FNR, items[i]
        else if (tool[1] in pin && pin[tool[1]] != tool[2])
          printf "%s:%d: %s is %s here and %s in setup.sh\n", FILENAME, FNR, tool[1], tool[2], pin[tool[1]]
      }
    }
  ' "$@"

  grep -Hn '^[^#]*pull_request_target' "$@" |
    awk -F: '{ printf "%s:%s: pull_request_target is not allowed\n", $1, $2 }'

  # A run block continues while its lines are indented past the run key.
  awk '
    FNR == 1 { column = -1 }
    /^[ \t]*$/ { next }
    column >= 0 && match($0, /[^ ]/) - 1 <= column { column = -1 }
    column < 0 && /^ *(- )?run:/ { column = index($0, "run:") - 1 }
    column >= 0 && /[$][{][{][^}]*github[.]event/ {
      printf "%s:%d: event text is pasted into a script; pass it through env\n", FILENAME, FNR
    }
    column >= 0 && FILENAME ~ /\/ci[.]yml$/ && /[$][{][{][^}]*steps[.]/ {
      printf "%s:%d: a step output is pasted into a script; pass it through env\n", FILENAME, FNR
    }
  ' "$@"
)

while IFS= read -r problem; do
  [ -z "$problem" ] || fail "$problem"
done <<EOF
$problems
EOF

[ "$given" -eq 0 ] || exit "$failed"

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
self=$root/tests/tooling/ci-workflow-test.sh
copy=$tmp/broken

fresh() {
  mkdir -p "$copy"
  cp "$dir"/*.yml "$copy"/
}

line_of() {
  grep -nF -m1 -- "$1" "$copy/ci.yml" | cut -d: -f1
}

# The broken copy must fail with exactly the expected lines.
expect() {
  name=$1
  expected=$2
  if cmp -s "$dir/ci.yml" "$copy/ci.yml"; then
    fail "broken copy '$name': the edit changed nothing"
    return
  fi
  status=0
  actual=$(sh "$self" "$copy") || status=$?
  if [ "$status" -ne 1 ] ||
    [ "$(printf '%s\n' "$actual" | LC_ALL=C sort)" != "$(printf '%s\n' "$expected" | LC_ALL=C sort)" ]; then
    fail "broken copy '$name': exit $status"
    printf 'expected:\n%s\nactual:\n%s\n' "$expected" "$actual"
  fi
}

broken() {
  fresh
  sed "$2" "$dir/ci.yml" >"$copy/ci.yml"
  expect "$1" "$3"
}

fresh
if ! sh "$self" "$copy" >"$tmp/out"; then
  fail 'an unchanged copy does not pass'
  cat "$tmp/out"
fi

fresh
printf '\n  extra:\n    runs-on: ubuntu-latest\n    steps:\n      - run: true\n' >>"$copy/ci.yml"
expect 'job added' "FAIL job extra is not in ci-ok.sh --jobs
FAIL job extra is not in ci-ok's needs list"

broken 'job dropped from needs' 's/^\(    needs: \[.*\), docs,/\1,/' \
  "FAIL job docs is not in ci-ok's needs list"

broken 'job removed' 's/^  site:$/  website:/' \
  "FAIL job website is not in ci-ok.sh --jobs
FAIL job website is not in ci-ok's needs list
FAIL ci-ok.sh --jobs lists site, which ci.yml does not have
FAIL ci-ok needs site, which ci.yml does not have
FAIL job site lacks the line: - run: sh site/build.sh \"\$RUNNER_TEMP/site\"
FAIL job site lacks the line: - run: sh site/check.sh \"\$RUNNER_TEMP/site\"
FAIL job site lacks the line: - run: cmp llms.txt \"\$RUNNER_TEMP/site/llms.txt\""

broken 'wrong group' "/^  arm64:\$/,/runs-on/s/outputs\\.rust/outputs.docs/" \
  "FAIL job arm64 must run only if needs.changes.outputs.rust == 'true'"

broken 'grouped job without needs' '/^  docs:$/,/runs-on/{/needs: changes/d;}' \
  'FAIL job docs must need changes and nothing else'

broken 'always job with a condition' 's/^  tooling:$/&\n    if: false/' \
  'FAIL job tooling always runs, so it takes no if'

broken 'always job that can be skipped' 's/^  secrets:$/&\n    needs: changes/' \
  'FAIL job secrets always runs, so it takes no needs'

broken 'output not declared' '/steps\.select\.outputs\.plugin }}$/d' \
  "FAIL job changes lacks the line: plugin: \${{ steps.select.outputs.plugin }}"

broken 'ci-ok can be skipped' 's/if: always()/if: "!cancelled()"/' \
  'FAIL ci-ok must run if always()'

broken 'path filter' 's/^  pull_request:$/&\n    paths: [crates]/' \
  'FAIL ci.yml must run on pull_request without filters'

broken 'write permission' 's/pull-requests: read/&\n      issues: write/' \
  'FAIL ci.yml must not grant a write permission'

broken 'shallow secret scan' '/^  secrets:$/,/just secrets/{/fetch-depth/d;}' \
  'FAIL job secrets lacks the line: fetch-depth: 0'

broken 'fork check blinded' 's/HEAD_REPO: .*/HEAD_REPO: ${{ github.repository }}/' \
  'FAIL job changes lacks the line: HEAD_REPO: ${{ github.event.pull_request.head.repo.full_name }}'

broken 'one job tests another commit' '/^  test:$/,/persist-credentials/s/^          persist-credentials: false$/&\n          ref: main/' \
  'FAIL ci.yml must not check out another ref'

broken 'cache check blinded' 's/BEFORE: .*/BEFORE: ${{ github.sha }}/' \
  'FAIL job changes lacks the line: BEFORE: ${{ github.event.before }}'

broken 'commit range reversed' 's/"\$BASE_SHA" "\$HEAD_SHA"$/"$HEAD_SHA" "$BASE_SHA"/' \
  'FAIL job contribution lacks the line: run: sh .github/scripts/contribution.sh "$RUNNER_TEMP/body" "$BASE_SHA" "$HEAD_SHA"'

no_verdict='FAIL ci-ok must have a step that only sets NEEDS and runs ci-ok.sh'
broken 'verdict replaced' 's|run: sh \.github/scripts/ci-ok\.sh$|run: true|' "$no_verdict"

broken 'verdict ignored' 's~run: sh \.github/scripts/ci-ok\.sh$~& || true~' "$no_verdict"

broken 'verdict step skipped' 's|^        run: sh \.github/scripts/ci-ok\.sh$|        if: false\n&|' "$no_verdict"

broken 'verdict step may fail' 's|^        run: sh \.github/scripts/ci-ok\.sh$|&\n        continue-on-error: true|' \
  "$no_verdict"

broken 'results handed to another step' \
  's|^        run: sh \.github/scripts/ci-ok\.sh$|        run: true\n\n      - run: sh .github/scripts/ci-ok.sh|' \
  "$no_verdict"

broken 'verdict job may fail' 's/^  ci-ok:$/&\n    "continue-on-error": true/' \
  'FAIL ci-ok must not set continue-on-error'
broken 'a job may fail' 's/^  lint:$/&\n    continue-on-error: true/' \
  'FAIL job lint must not set continue-on-error'

broken 'results not handed over' 's/NEEDS: .*/NEEDS: "{}"/' "$no_verdict"

broken 'site check made optional' 's~run: sh site/check\.sh .*~run: "[ ! -f site/check.sh ] || sh site/check.sh"~' \
  'FAIL job site lacks the line: - run: sh site/check.sh "$RUNNER_TEMP/site"'

broken 'llms.txt comparison made optional' 's~run: cmp llms\.txt .*~& || true~' \
  'FAIL job site lacks the line: - run: cmp llms.txt "$RUNNER_TEMP/site/llms.txt"'

broken 'credentials kept' '0,/persist-credentials: false/{/persist-credentials: false/d;}' \
  'FAIL every checkout in ci.yml must set persist-credentials: false'

broken 'secret handed to a pull request' 's/GH_TOKEN: .*/GH_TOKEN: ${{ secrets.PAT }}/' \
  'FAIL ci.yml runs on pull requests, so it must use no secret'

fresh
sed 's/run: rustup toolchain install "\$MSRV"/run: rustup toolchain install "${{ steps.msrv.outputs.version }}"/' \
  "$dir/ci.yml" >"$copy/ci.yml"
at=$(line_of 'run: rustup toolchain install "${{')
expect 'version pasted into a script' "FAIL job msrv lacks the line: run: rustup toolchain install \"\$MSRV\" --profile minimal
FAIL $copy/ci.yml:$at: a step output is pasted into a script; pass it through env"

# The run block of the step that reads rust-version, run as the workflow's bash would run it.
awk '
  /^  [^ ]/ { msrv = ($0 == "  msrv:") }
  msrv && /^ +run: \|$/ { block = 1; next }
  block && /^          / { print substr($0, 11); next }
  { block = 0 }
' "$ci" >"$tmp/msrv.sh"
[ -s "$tmp/msrv.sh" ] || fail 'found no script that reads rust-version'

# read_version LINES STATUS OUTPUT
read_version() {
  printf '%s\n' "$1" >"$tmp/Cargo.toml"
  : >"$tmp/output"
  status=0
  (cd "$tmp" && GITHUB_OUTPUT=$tmp/output bash -eo pipefail msrv.sh) >/dev/null 2>&1 || status=$?
  [ "$status" -eq "$2" ] && [ "$(cat "$tmp/output")" = "$3" ] ||
    fail "rust-version '$1': exit $status, output '$(cat "$tmp/output")'"
}

read_version 'rust-version = "1.88"' 0 'version=1.88'
read_version 'rust-version = "1.88.0"' 0 'version=1.88.0'
read_version 'rust-version = "$(id)"' 1 ''
read_version 'rust-version = "1.88 --force"' 1 ''
read_version 'rust-version = "stable"' 1 ''
read_version 'name = "no version"' 1 ''
read_version 'rust-version = "1.88"
rust-version = "1.89"' 1 ''

checkout='actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1'
for ref in v7 3d3c42e; do
  fresh
  sed "0,\\|$checkout|s||actions/checkout@$ref|" "$dir/ci.yml" >"$copy/ci.yml"
  at=$(line_of "actions/checkout@$ref")
  expect "action pinned to $ref" \
    "FAIL $copy/ci.yml:$at: action is not pinned to a full commit:       - uses: actions/checkout@$ref"
done

fresh
sed '0,/save-if:/{/save-if:/d;}' "$dir/ci.yml" >"$copy/ci.yml"
at=$(line_of 'Swatinem/rust-cache@')
expect 'cache saved off main' "FAIL $copy/ci.yml:$at: rust-cache step lacks the save-if line for main"

fresh
sed '0,/just@1\.58\.0/s//just@1.0.0/' "$dir/ci.yml" >"$copy/ci.yml"
at=$(line_of 'just@1.0.0')
expect 'tool version drifted' "FAIL $copy/ci.yml:$at: just is 1.0.0 here and 1.58.0 in setup.sh"

fresh
sed '0,/just@1\.58\.0/s//just/' "$dir/ci.yml" >"$copy/ci.yml"
at=$(line_of 'tool: just')
expect 'tool without a version' "FAIL $copy/ci.yml:$at: tool just has no version"

fresh
sed 's/^  workflow_dispatch:$/&\n  pull_request_target:/' "$dir/ci.yml" >"$copy/ci.yml"
at=$(line_of 'pull_request_target:')
expect 'pull_request_target' "FAIL $copy/ci.yml:$at: pull_request_target is not allowed"

fresh
sed 's/run: just secrets$/run: echo "${{ github.event.pull_request.title }}"/' "$dir/ci.yml" >"$copy/ci.yml"
at=$(line_of 'run: echo "${{')
expect 'event text in a one-line script' \
  "FAIL $copy/ci.yml:$at: event text is pasted into a script; pass it through env"

fresh
sed 's/run: just secrets$/run: |\n          true\n\n          echo "${{ github.event.pull_request.title }}"/' \
  "$dir/ci.yml" >"$copy/ci.yml"
at=$(line_of 'echo "${{')
expect 'event text in a script block' \
  "FAIL $copy/ci.yml:$at: event text is pasted into a script; pass it through env"

exit "$failed"
