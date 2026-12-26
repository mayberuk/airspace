#!/bin/sh
set -u

root=$(cd "$(dirname "$0")/../.." && pwd)
script=$root/.github/scripts/apply-settings.sh
ruleset=$root/.github/rulesets/main.json
tmp=$(mktemp -d)
trap 'rm -r "$tmp"' EXIT
unset REPO
failed=0
count=0
case_name=

refusal='apply-settings: ci-ok has not passed on main; merge the workflow first'
usage='apply-settings: usage: apply-settings.sh [--apply] ruleset|reporting|immutable|pages|all'

mkdir "$tmp/bin"
cat >"$tmp/bin/gh" <<'STUB'
#!/bin/sh
printf '%s\n' "$*" >>"$STUB/log"
if [ "$*" = 'repo view --json nameWithOwner' ]; then
  cat "$STUB/repo-view"
  exit
fi
[ "${1:-}" = api ] || { echo "stub gh: unexpected: $*" >&2; exit 99; }
shift
method=GET input='' path=''
while [ "$#" -gt 0 ]; do
  case $1 in
    -X) method=$2; shift ;;
    --input) input=$2; shift ;;
    --paginate) ;;
    repos/o/r | repos/o/r/*) path=$1 ;;
    *) echo "stub gh: unexpected argument: $1" >&2; exit 99 ;;
  esac
  shift
done
[ -n "$path" ] || { echo 'stub gh: no path' >&2; exit 99; }
key=${method}_$(printf '%s' "${path#repos/o/r}" | tr '/?&=' '____')
if [ -n "$input" ]; then cp "$input" "$STUB/sent_$key" || exit 99; fi
if [ -f "$STUB/fail_$key" ]; then cat "$STUB/fail_$key" >&2; exit 1; fi
if [ ! -f "$STUB/$key" ]; then echo 'gh: Not Found (HTTP 404)' >&2; exit 1; fi
cat "$STUB/$key"
if [ "$method" != GET ]; then cp "$STUB"/after/* "$STUB/"; fi
STUB
chmod +x "$tmp/bin/gh"

good_ruleset='{"id":9,"name":"Protect main","enforcement":"active","current_user_can_bypass":"always",
"bypass_actors":[{"actor_id":5,"actor_type":"RepositoryRole","bypass_mode":"always"}],
"rules":[{"type":"required_status_checks","parameters":{}},{"type":"pull_request","parameters":{"allowed_merge_methods":["merge"]}},{"type":"non_fast_forward"},{"type":"deletion"}]}'
list_key=GET__rulesets_includes_parents_false_per_page_100
runs_key=GET__commits_trunk_check-runs_check_name_ci-ok_app_id_15368_filter_latest
reporting=_private-vulnerability-reporting
immutable=_immutable-releases

answer() {
  printf '%s\n' "$2" >"$dir/$1"
}

# A repository where nothing is set up yet and every write takes effect.
new_case() {
  case_name=$1
  count=$((count + 1))
  dir=$tmp/case$count
  mkdir -p "$dir/after"
  : >"$dir/log"
  answer repo-view '{"nameWithOwner":"o/r"}'
  answer GET_ '{"default_branch":"trunk"}'
  answer "$runs_key" '{"check_runs":[{"id":2,"conclusion":"success"}]}'
  answer "$list_key" '[]'
  answer POST__rulesets '{"id":9}'
  answer PUT__rulesets_7 '{"id":7}'
  answer GET__rulesets_9 "$good_ruleset"
  answer GET__rulesets_7 "$good_ruleset"
  answer "GET_$reporting" '{"enabled":false}'
  answer "PUT_$reporting" ''
  answer "PUT_$immutable" ''
  answer POST__pages '{}'
  answer PUT__pages ''
  answer "after/GET_$reporting" '{"enabled":true}'
  answer "after/GET_$immutable" '{"enabled":true,"enforced_by_owner":false}'
  answer after/GET__pages '{"build_type":"workflow"}'
}

existing_ruleset() {
  answer "$list_key" '[{"id":3,"name":"Protect tags"},{"id":7,"name":"Protect main"}]'
}

run() {
  status=0
  (cd "$dir" && STUB=$dir PATH=$tmp/bin:$PATH sh "$script" "$@") >"$dir/out" 2>"$dir/err" || status=$?
}

fail() {
  printf 'FAIL: %s: %s\n' "$case_name" "$1" >&2
  failed=1
}

expect() {
  [ "$2" = "$3" ] || fail "$1: expected [$2], got [$3]"
}

expect_exit() {
  expect 'exit status' "$1" "$status"
  expect stderr "$2" "$(cat "$dir/err")"
}

writes() {
  grep -e ' -X ' -e '--input' "$dir/log" || true
}

new_case 'plan of all sends only GET requests'
run all
expect_exit 0 ''
expect writes '' "$(writes)"
expect stdout "ruleset: now: no ruleset named \"Protect main\"
ruleset: would run: gh api -X POST repos/o/r/rulesets --input $ruleset
reporting: now: {\"enabled\":false}
reporting: would run: gh api -X PUT repos/o/r/private-vulnerability-reporting
immutable: now: not enabled
immutable: would run: gh api -X PUT repos/o/r/immutable-releases" "$(cat "$dir/out")"

new_case 'plan of an existing ruleset'
existing_ruleset
answer GET__rulesets_7 '{"enforcement":"disabled","rules":[{"type":"deletion"}],"bypass_actors":[]}'
run ruleset
expect_exit 0 ''
expect writes '' "$(writes)"
expect stdout "ruleset: now: {\"bypass_actors\":[],\"enforcement\":\"disabled\",\"rules\":[\"deletion\"]}
ruleset: would run: gh api -X PUT repos/o/r/rulesets/7 --input $ruleset" "$(cat "$dir/out")"

new_case 'plan of pages without a site'
run pages
expect_exit 0 ''
expect writes '' "$(writes)"
expect stdout 'pages: now: no site
pages: would run: gh api -X POST repos/o/r/pages --input FILE, FILE holding {"build_type":"workflow"}' "$(cat "$dir/out")"

new_case 'plan of pages with a site'
answer GET__pages '{"build_type":"legacy"}'
run pages
expect_exit 0 ''
expect writes '' "$(writes)"
expect stdout 'pages: now: {"build_type":"legacy"}
pages: would run: gh api -X PUT repos/o/r/pages --input FILE, FILE holding {"build_type":"workflow"}' "$(cat "$dir/out")"

new_case 'a new ruleset is created'
run --apply ruleset
expect_exit 0 ''
expect writes "api -X POST repos/o/r/rulesets --input $ruleset" "$(writes)"
cmp -s "$ruleset" "$dir/sent_POST__rulesets" || fail 'the request body is not main.json'
grep -qx 'ruleset: applied' "$dir/out" || fail 'no applied line'

new_case 'an existing ruleset is updated'
existing_ruleset
run --apply ruleset
expect_exit 0 ''
expect writes "api -X PUT repos/o/r/rulesets/7 --input $ruleset" "$(writes)"
cmp -s "$ruleset" "$dir/sent_PUT__rulesets_7" || fail 'the request body is not main.json'

while IFS='|' read -r label runs; do
  for mode in --apply plan; do
    new_case "ci-ok $label ($mode)"
    answer "$runs_key" "{\"check_runs\":$runs}"
    if [ "$mode" = plan ]; then run ruleset; else run --apply ruleset; fi
    expect_exit 1 "$refusal"
    expect writes '' "$(writes)"
  done
done <<'ROWS'
is missing|[]
failed|[{"id":2,"conclusion":"failure"}]
is still running|[{"id":2,"conclusion":null}]
was skipped|[{"id":2,"conclusion":"skipped"}]
failed after an earlier pass|[{"id":3,"conclusion":"success"},{"id":9,"conclusion":"failure"}]
failed after an earlier pass, listed first|[{"id":9,"conclusion":"failure"},{"id":3,"conclusion":"success"}]
ROWS

new_case 'ci-ok passed after an earlier failure'
answer "$runs_key" '{"check_runs":[{"id":9,"conclusion":"success"},{"id":3,"conclusion":"failure"}]}'
run --apply ruleset
expect_exit 0 ''

new_case 'all stops when ci-ok has not passed'
answer "$runs_key" '{"check_runs":[]}'
run --apply all
expect_exit 1 "$refusal"
expect writes '' "$(writes)"

while IFS='|' read -r label change; do
  new_case "ruleset read back with $label"
  printf '%s\n' "$good_ruleset" | jq "$change" >"$dir/GET__rulesets_9"
  run --apply ruleset
  expect_exit 1 'apply-settings: ruleset did not take effect'
done <<'ROWS'
enforcement off|.enforcement = "disabled"
a rule missing|del(.rules[0])
a rule added|.rules += [{type: "creation"}]
a rule replaced|.rules[0].type = "update"
no bypass actor|.bypass_actors = []
bypass actors hidden|del(.bypass_actors)
a second bypass actor|.bypass_actors += [{actor_id: 2, actor_type: "RepositoryRole", bypass_mode: "always"}]
another role|.bypass_actors[0].actor_id = 4
another actor type|.bypass_actors[0].actor_type = "Team"
another bypass mode|.bypass_actors[0].bypass_mode = "pull_request"
an owner who can never bypass|.current_user_can_bypass = "never"
an owner who can bypass pull requests only|.current_user_can_bypass = "pull_requests_only"
ROWS

new_case 'updated ruleset read back with enforcement off'
existing_ruleset
answer GET__rulesets_7 '{"enforcement":"disabled","rules":[],"bypass_actors":[]}'
run --apply ruleset
expect_exit 1 'apply-settings: ruleset did not take effect'

while read -r setting key after; do
  new_case "$setting reads back different"
  answer "after/$key" "$after"
  run --apply "$setting"
  expect_exit 1 "apply-settings: $setting did not take effect"
done <<ROWS
reporting GET_$reporting {"enabled":false}
immutable GET_$immutable {"enabled":false}
pages GET__pages {"build_type":"legacy"}
ROWS

new_case 'all applies everything except Pages'
run --apply all
expect_exit 0 ''
expect writes "api -X POST repos/o/r/rulesets --input $ruleset
api -X PUT repos/o/r/private-vulnerability-reporting
api -X PUT repos/o/r/immutable-releases" "$(writes)"
grep -q pages "$dir/log" && fail 'all touched Pages'
for setting in ruleset reporting immutable; do
  grep -qx "$setting: applied" "$dir/out" || fail "no applied line for $setting"
done

for method in POST PUT; do
  new_case "pages with $method"
  [ "$method" = POST ] || answer GET__pages '{"build_type":"legacy"}'
  run --apply pages
  expect_exit 0 ''
  expect 'write method' "$method" "$(writes | awk '{ print $3 }')"
  expect body '{"build_type":"workflow"}' "$(jq -c . "$dir/sent_${method}__pages")"
done

new_case 'a failing write keeps its message and stops'
answer "fail_PUT_$reporting" 'gh: Validation Failed (HTTP 422)'
run --apply all
expect_exit 1 'gh: Validation Failed (HTTP 422)'
grep -q immutable-releases "$dir/log" && fail 'went on to immutable releases'

while read -r setting key; do
  new_case "$setting: a GET refused for another reason than absence"
  answer "fail_$key" 'gh: Forbidden (HTTP 403)'
  run --apply "$setting"
  expect_exit 1 'gh: Forbidden (HTTP 403)'
  expect writes '' "$(writes)"
done <<ROWS
ruleset $runs_key
ruleset $list_key
immutable GET_$immutable
pages GET__pages
ROWS

new_case 'REPO names the repository'
answer repo-view '{"nameWithOwner":"wrong/repo"}'
export REPO=o/r
run --apply reporting
unset REPO
expect_exit 0 ''
grep -q '^repo view' "$dir/log" && fail 'asked gh for the repository anyway'

while IFS='|' read -r label args; do
  new_case "usage: $label"
  # shellcheck disable=SC2086
  run $args
  expect_exit 64 "$usage"
  expect 'gh calls' '' "$(cat "$dir/log")"
done <<'ROWS'
no argument|
only --apply|--apply
unknown setting|bogus
unknown option|--force ruleset
two settings|ruleset pages
ROWS

case_name='main.json is the agreed request body'
expected='{
  "name": "Protect main",
  "target": "branch",
  "enforcement": "active",
  "bypass_actors": [{"actor_id": 5, "actor_type": "RepositoryRole", "bypass_mode": "always"}],
  "conditions": {"ref_name": {"include": ["~DEFAULT_BRANCH"], "exclude": []}},
  "rules": [
    {"type": "deletion"},
    {"type": "non_fast_forward"},
    {"type": "pull_request", "parameters": {
      "required_approving_review_count": 0,
      "dismiss_stale_reviews_on_push": false,
      "require_code_owner_review": false,
      "require_last_push_approval": false,
      "required_review_thread_resolution": false
    }},
    {"type": "required_status_checks", "parameters": {
      "strict_required_status_checks_policy": false,
      "do_not_enforce_on_create": false,
      "required_status_checks": [{"context": "ci-ok", "integration_id": 15368}]
    }}
  ]
}'
expect body "$(printf '%s\n' "$expected" | jq -S .)" "$(jq -S . "$ruleset")"

exit "$failed"
