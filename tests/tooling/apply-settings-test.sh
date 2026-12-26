#!/bin/sh
set -u

root=$(cd "$(dirname "$0")/../.." && pwd)
script=$root/.github/scripts/apply-settings.sh
ruleset=$root/.github/rulesets/main.json
tag_creation=$root/.github/rulesets/tag-creation.json
tag_lock=$root/.github/rulesets/tag-lock.json
tmp=$(mktemp -d)
trap 'rm -r "$tmp"' EXIT
unset REPO
failed=0
count=0
case_name=

refusal='apply-settings: ci-ok has not passed on main; merge the workflow first'
usage='apply-settings: usage: apply-settings.sh [--apply] ruleset|tags|approval|reporting|immutable|pages|all'
approval=_actions_permissions_fork-pr-contributor-approval
approval_put="api -X PUT repos/o/r/actions/permissions/fork-pr-contributor-approval -f approval_policy=all_external_contributors"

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
    -f) printf '%s\n' "$2" >>"$STUB/fields"; shift ;;
    --paginate) ;;
    repos/o/r | repos/o/r/*) path=$1 ;;
    *) echo "stub gh: unexpected argument: $1" >&2; exit 99 ;;
  esac
  shift
done
[ -n "$path" ] || { echo 'stub gh: no path' >&2; exit 99; }
key=${method}_$(printf '%s' "${path#repos/o/r}" | tr '/?&=' '____')
[ "$key" != POST__rulesets ] || key=${key}_$(basename "$input" .json)
if [ -n "$input" ]; then cp "$input" "$STUB/sent_$key" || exit 99; fi
if [ -f "$STUB/fail_$key" ]; then cat "$STUB/fail_$key" >&2; exit 1; fi
if [ ! -f "$STUB/$key" ]; then echo 'gh: Not Found (HTTP 404)' >&2; exit 1; fi
cat "$STUB/$key"
if [ "$method" != GET ]; then cp "$STUB"/after/* "$STUB/"; fi
STUB
chmod +x "$tmp/bin/gh"

# GitHub reads rules back in its own order, with parameters that were never sent.
good_ruleset=$(jq -c '. + {id: 9, current_user_can_bypass: "always"} | .rules |= reverse
  | (.rules[] | select(.type == "pull_request").parameters) += {allowed_merge_methods: ["merge"]}' "$ruleset")
good_creation=$(jq -c '. + {id: 21, current_user_can_bypass: "always"}' "$tag_creation")
good_lock=$(jq -c '. + {id: 22, current_user_can_bypass: "never"} | .rules |= reverse' "$tag_lock")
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
  answer POST__rulesets_main '{"id":9}'
  answer POST__rulesets_tag-creation '{"id":21}'
  answer POST__rulesets_tag-lock '{"id":22}'
  answer PUT__rulesets_7 '{"id":7}'
  answer PUT__rulesets_31 '{"id":31}'
  answer PUT__rulesets_32 '{"id":32}'
  answer GET__rulesets_21 "$good_creation"
  answer GET__rulesets_22 "$good_lock"
  answer GET__rulesets_31 "$good_creation"
  answer GET__rulesets_32 "$good_lock"
  answer "GET_$approval" '{"approval_policy":"first_time_contributors"}'
  answer "PUT_$approval" ''
  answer "after/GET_$approval" '{"approval_policy":"all_external_contributors"}'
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
tag-creation: now: no ruleset named \"Limit who creates release tags\"
tag-creation: would run: gh api -X POST repos/o/r/rulesets --input $tag_creation
tag-lock: now: no ruleset named \"Keep release tags\"
tag-lock: would run: gh api -X POST repos/o/r/rulesets --input $tag_lock
approval: now: {\"approval_policy\":\"first_time_contributors\"}
approval: would run: gh $approval_put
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
expect stdout "ruleset: now: {\"bypass_actors\":[],\"conditions\":{\"exclude\":[],\"include\":[]},\"enforcement\":\"disabled\",\"rules\":{\"deletion\":{}},\"target\":null}
ruleset: differs: bypass_actors: now [], wanted [{\"actor_id\":5,\"actor_type\":\"RepositoryRole\",\"bypass_mode\":\"always\"}]
ruleset: differs: conditions: now {\"exclude\":[],\"include\":[]}, wanted {\"exclude\":[],\"include\":[\"~DEFAULT_BRANCH\"]}
ruleset: differs: enforcement: now \"disabled\", wanted \"active\"
ruleset: differs: rule non_fast_forward: now null, wanted {}
ruleset: differs: rule pull_request: now null, wanted {\"dismiss_stale_reviews_on_push\":false,\"require_code_owner_review\":false,\"require_last_push_approval\":false,\"required_approving_review_count\":0,\"required_review_thread_resolution\":false}
ruleset: differs: rule required_status_checks: now null, wanted {\"do_not_enforce_on_create\":false,\"required_status_checks\":[{\"context\":\"ci-ok\",\"integration_id\":15368}],\"strict_required_status_checks_policy\":false}
ruleset: differs: target: now null, wanted \"branch\"
ruleset: would run: gh api -X PUT repos/o/r/rulesets/7 --input $ruleset" "$(cat "$dir/out")"

new_case 'plan of a ruleset that already matches'
existing_ruleset
run ruleset
expect_exit 0 ''
grep -qx 'ruleset: no differences' "$dir/out" || fail 'did not say that nothing differs'

new_case 'plan of a ruleset on the wrong branch'
existing_ruleset
printf '%s\n' "$good_ruleset" | jq '.conditions.ref_name.include = ["refs/heads/dev"]' >"$dir/GET__rulesets_7"
run ruleset
expect_exit 0 ''
expect writes '' "$(writes)"
expect differences 'ruleset: differs: conditions: now {"exclude":[],"include":["refs/heads/dev"]}, wanted {"exclude":[],"include":["~DEFAULT_BRANCH"]}' \
  "$(grep '^ruleset: differs' "$dir/out")"

new_case 'plan of a ruleset with the wrong required check'
existing_ruleset
printf '%s\n' "$good_ruleset" |
  jq '(.rules[] | select(.type == "required_status_checks").parameters.required_status_checks[0].context) = "build"' \
    >"$dir/GET__rulesets_7"
run ruleset
expect_exit 0 ''
expect writes '' "$(writes)"
expect differences 'ruleset: differs: rule required_status_checks: now {"do_not_enforce_on_create":false,"required_status_checks":[{"context":"build","integration_id":15368}],"strict_required_status_checks_policy":false}, wanted {"do_not_enforce_on_create":false,"required_status_checks":[{"context":"ci-ok","integration_id":15368}],"strict_required_status_checks_policy":false}' \
  "$(grep '^ruleset: differs' "$dir/out")"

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
cmp -s "$ruleset" "$dir/sent_POST__rulesets_main" || fail 'the request body is not main.json'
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
the wrong target|.target = "tag"
the wrong branch|.conditions.ref_name.include = ["refs/heads/dev"]
the default branch excluded|.conditions.ref_name.exclude = ["~DEFAULT_BRANCH"]
no conditions|del(.conditions)
the wrong required check|(.rules[] | select(.type == "required_status_checks").parameters.required_status_checks[0].context) = "build"
the check from another app|(.rules[] | select(.type == "required_status_checks").parameters.required_status_checks[0].integration_id) = 1
a second required check|(.rules[] | select(.type == "required_status_checks").parameters.required_status_checks) += [{context: "build"}]
an approval demanded|(.rules[] | select(.type == "pull_request").parameters.required_approving_review_count) = 1
a parameter missing|del(.rules[] | select(.type == "required_status_checks").parameters.strict_required_status_checks_policy)
ROWS

while read -r setting key; do
  new_case "$setting read-back answers 404"
  rm -f "${dir:?}/${key:?}" "${dir:?}/after/${key:?}"
  run --apply "$setting"
  expect_exit 1 "apply-settings: $setting did not take effect"
done <<ROWS
ruleset GET__rulesets_9
reporting GET_$reporting
immutable GET_$immutable
pages GET__pages
approval GET_$approval
ROWS

new_case 'new tag rulesets are created without waiting for ci-ok'
answer "$runs_key" '{"check_runs":[]}'
run --apply tags
expect_exit 0 ''
expect writes "api -X POST repos/o/r/rulesets --input $tag_creation
api -X POST repos/o/r/rulesets --input $tag_lock" "$(writes)"
cmp -s "$tag_creation" "$dir/sent_POST__rulesets_tag-creation" || fail 'the request body is not tag-creation.json'
cmp -s "$tag_lock" "$dir/sent_POST__rulesets_tag-lock" || fail 'the request body is not tag-lock.json'
expect stdout 'tag-creation: applied
tag-lock: applied' "$(grep applied "$dir/out")"

new_case 'existing tag rulesets are updated'
answer "$list_key" '[{"id":31,"name":"Limit who creates release tags"},{"id":32,"name":"Keep release tags"}]'
run --apply tags
expect_exit 0 ''
expect writes "api -X PUT repos/o/r/rulesets/31 --input $tag_creation
api -X PUT repos/o/r/rulesets/32 --input $tag_lock" "$(writes)"

while IFS='|' read -r setting id change; do
  new_case "$setting read back with $change"
  if [ "$id" = 21 ]; then body=$good_creation; else body=$good_lock; fi
  printf '%s\n' "$body" | jq "$change" >"$dir/GET__rulesets_$id"
  run --apply tags
  expect_exit 1 "apply-settings: $setting did not take effect"
done <<'ROWS'
tag-creation|21|.enforcement = "evaluate"
tag-creation|21|.target = "branch"
tag-creation|21|.conditions.ref_name.include = ["refs/tags/release-*"]
tag-creation|21|.conditions.ref_name.exclude = ["refs/tags/v0*"]
tag-creation|21|.rules = []
tag-creation|21|.bypass_actors = []
tag-creation|21|.bypass_actors[0].actor_id = 4
tag-creation|21|.current_user_can_bypass = "never"
tag-lock|22|.enforcement = "disabled"
tag-lock|22|.target = "branch"
tag-lock|22|.conditions.ref_name.include = []
tag-lock|22|.rules |= map(select(.type != "update"))
tag-lock|22|.rules |= map(select(.type != "deletion"))
tag-lock|22|.bypass_actors = [{actor_id: 5, actor_type: "RepositoryRole", bypass_mode: "always"}]
tag-lock|22|del(.bypass_actors)
tag-lock|22|.current_user_can_bypass = "always"
ROWS

while read -r setting id; do
  new_case "$setting read-back answers 404"
  rm -f "${dir:?}/GET__rulesets_${id:?}"
  run --apply tags
  expect_exit 1 "apply-settings: $setting did not take effect"
done <<'ROWS'
tag-creation 21
tag-lock 22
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
approval GET_$approval {"approval_policy":"first_time_contributors"}
ROWS

new_case 'the approval policy is set'
run --apply approval
expect_exit 0 ''
expect writes "$approval_put" "$(writes)"
expect field 'approval_policy=all_external_contributors' "$(cat "$dir/fields")"
grep -qx 'approval: applied' "$dir/out" || fail 'no applied line'

new_case 'all applies everything except Pages'
run --apply all
expect_exit 0 ''
expect writes "api -X POST repos/o/r/rulesets --input $ruleset
api -X POST repos/o/r/rulesets --input $tag_creation
api -X POST repos/o/r/rulesets --input $tag_lock
$approval_put
api -X PUT repos/o/r/private-vulnerability-reporting
api -X PUT repos/o/r/immutable-releases" "$(writes)"
grep -q pages "$dir/log" && fail 'all touched Pages'
for setting in ruleset tag-creation tag-lock approval reporting immutable; do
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
tags $list_key
approval GET_$approval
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

case_name='only the admin role creates a release tag'
expected='{"name": "Limit who creates release tags", "target": "tag", "enforcement": "active",
  "bypass_actors": [{"actor_id": 5, "actor_type": "RepositoryRole", "bypass_mode": "always"}],
  "conditions": {"ref_name": {"include": ["refs/tags/v*"], "exclude": []}},
  "rules": [{"type": "creation"}]}'
expect body "$(printf '%s\n' "$expected" | jq -S .)" "$(jq -S . "$tag_creation")"

case_name='nobody moves or deletes a release tag'
expected='{"name": "Keep release tags", "target": "tag", "enforcement": "active",
  "bypass_actors": [],
  "conditions": {"ref_name": {"include": ["refs/tags/v*"], "exclude": []}},
  "rules": [{"type": "update"}, {"type": "deletion"}]}'
expect body "$(printf '%s\n' "$expected" | jq -S .)" "$(jq -S . "$tag_lock")"

exit "$failed"
