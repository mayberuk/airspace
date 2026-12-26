#!/bin/sh
# Acts on the current checkout's repository, or on REPO=OWNER/NAME.
set -eu

usage() {
  echo 'apply-settings: usage: apply-settings.sh [--apply] ruleset|tags|approval|reporting|immutable|pages|all' >&2
  exit 64
}

die() {
  printf 'apply-settings: %s\n' "$1" >&2
  exit 1
}

apply=no
if [ "${1:-}" = --apply ]; then
  apply=yes
  shift
fi
[ "$#" -eq 1 ] || usage
case $1 in
  ruleset | tags | approval | reporting | immutable | pages | all) target=$1 ;;
  *) usage ;;
esac

rulesets=$(cd "$(dirname "$0")/../rulesets" && pwd)

repo=${REPO:-}
if [ -z "$repo" ]; then
  view=$(gh repo view --json nameWithOwner)
  repo=$(printf '%s\n' "$view" | jq -r .nameWithOwner)
fi

# Sets `current`. Returns 1 on a 404, which GitHub answers for a feature that is off.
get_unless_absent() {
  status=0
  current=$(gh api "repos/$repo/$1" 2>&1) || status=$?
  [ "$status" -ne 0 ] || return 0
  case $current in
    *'HTTP 404'*) return 1 ;;
  esac
  printf '%s\n' "$current" >&2
  exit "$status"
}

# change METHOD ENDPOINT [ARGS...]; sets `response` when applying.
change() {
  verb=$1
  path=repos/$repo/$2
  shift 2
  if [ "$apply" = no ]; then
    printf '%s: would run: gh api -X %s %s%s\n' "$name" "$verb" "$path" "${*:+ $*}"
  else
    response=$(gh api -X "$verb" "$path" "$@")
  fi
}

# Only the parameters the file states are compared, because GitHub adds its own.
# shellcheck disable=SC2016 # jq variables
summary='([$want[0].rules[] | {key: .type, value: (.parameters // {})}] | from_entries) as $stated
  | {target, enforcement,
     conditions: (.conditions.ref_name // {}
       | {include: (.include // [] | sort), exclude: (.exclude // [] | sort)}),
     rules: ([(.rules // [])[] | .type as $type
       | {key: $type, value: (.parameters // {}
           | with_entries(select(.key as $key | $stated[$type] // {} | has($key)))
           | if .required_status_checks then
               .required_status_checks |= (map({context, integration_id}) | sort)
             else . end)}] | from_entries),
     bypass_actors: (.bypass_actors
       | if . then map({actor_id, actor_type, bypass_mode}) | sort else . end)}'

# shellcheck disable=SC2016
differences='def flat: del(.rules) + (.rules | with_entries(.key |= "rule " + .));
  ($now | flat) as $now | ($wanted | flat) as $wanted
  | [($now + $wanted | keys[]) as $key | select($now[$key] != $wanted[$key])
      | "differs: \($key): now \($now[$key] | tojson), wanted \($wanted[$key] | tojson)"]
  | if . == [] then ["no differences"] else . end
  | .[] | "\($name): \(.)"'

# apply_ruleset NAME FILE
apply_ruleset() {
  name=$1
  file=$2
  wanted=$(jq -cS --slurpfile want "$file" "$summary" "$file")
  title=$(jq -r .name "$file")
  list=$(gh api --paginate "repos/$repo/rulesets?includes_parents=false&per_page=100")
  id=$(printf '%s\n' "$list" |
    jq -rs --arg title "$title" 'add | map(select(.name == $title)) | .[0].id // empty')

  if [ -n "$id" ]; then
    current=$(gh api "repos/$repo/rulesets/$id")
    state=$(printf '%s\n' "$current" | jq -cS --slurpfile want "$file" "$summary")
    printf '%s: now: %s\n' "$name" "$state"
    jq -rn --arg name "$name" --argjson now "$state" --argjson wanted "$wanted" "$differences"
    change PUT "rulesets/$id" --input "$file"
  else
    printf '%s: now: no ruleset named "%s"\n' "$name" "$title"
    change POST rulesets --input "$file"
  fi
  [ "$apply" = yes ] || return 0

  [ -n "$id" ] || id=$(printf '%s\n' "$response" | jq -r .id)
  get_unless_absent "rulesets/$id" || die "$name did not take effect"
  got=$(printf '%s\n' "$current" | jq -cS --slurpfile want "$file" "$summary")
  bypass=$(printf '%s\n' "$current" | jq -r .current_user_can_bypass)
  may=$(jq -r 'if .bypass_actors == [] then "never" else "always" end' "$file")
  [ "$got" = "$wanted" ] && [ "$bypass" = "$may" ] || die "$name did not take effect"
  echo "$name: applied"
}

apply_branch_ruleset() {
  meta=$(gh api "repos/$repo")
  branch=$(printf '%s\n' "$meta" | jq -r .default_branch)
  # 15368 is GitHub Actions, the only app whose ci-ok the ruleset accepts.
  runs=$(gh api "repos/$repo/commits/$branch/check-runs?check_name=ci-ok&app_id=15368&filter=latest")
  verdict=$(printf '%s\n' "$runs" | jq -r '.check_runs | max_by(.id) | .conclusion')
  [ "$verdict" = success ] || die 'ci-ok has not passed on main; merge the workflow first'
  apply_ruleset ruleset "$rulesets/main.json"
}

apply_tag_rulesets() {
  apply_ruleset tag-creation "$rulesets/tag-creation.json"
  apply_ruleset tag-lock "$rulesets/tag-lock.json"
}

# A fork's workflows then wait for a maintainer, however often its author has contributed.
apply_approval() {
  name=approval
  endpoint=actions/permissions/fork-pr-contributor-approval
  policy=all_external_contributors
  if get_unless_absent "$endpoint"; then
    state=$(printf '%s\n' "$current" | jq -c .)
  else
    state='not set'
  fi
  printf '%s: now: %s\n' "$name" "$state"
  change PUT "$endpoint" -f "approval_policy=$policy"
  [ "$apply" = yes ] || return 0

  get_unless_absent "$endpoint" &&
    [ "$(printf '%s\n' "$current" | jq -r .approval_policy)" = "$policy" ] ||
    die "$name did not take effect"
  echo "$name: applied"
}

turn_on() {
  name=$1
  if get_unless_absent "$2"; then
    state=$(printf '%s\n' "$current" | jq -c .)
  else
    state='not enabled'
  fi
  printf '%s: now: %s\n' "$name" "$state"
  change PUT "$2"
  [ "$apply" = yes ] || return 0

  get_unless_absent "$2" && [ "$(printf '%s\n' "$current" | jq -r .enabled)" = true ] ||
    die "$name did not take effect"
  echo "$name: applied"
}

apply_pages() {
  name=pages
  body='{"build_type":"workflow"}'
  if get_unless_absent pages; then
    method=PUT
    state=$(printf '%s\n' "$current" | jq -c .)
  else
    method=POST
    state='no site'
  fi
  printf 'pages: now: %s\n' "$state"
  if [ "$apply" = no ]; then
    printf 'pages: would run: gh api -X %s repos/%s/pages --input FILE, FILE holding %s\n' \
      "$method" "$repo" "$body"
    return 0
  fi

  file=$(mktemp)
  trap 'rm -f "$file"' EXIT
  printf '%s\n' "$body" >"$file"
  change "$method" pages --input "$file"
  get_unless_absent pages && [ "$(printf '%s\n' "$current" | jq -r .build_type)" = workflow ] ||
    die 'pages did not take effect'
  echo 'pages: applied'
}

case $target in
  ruleset) apply_branch_ruleset ;;
  tags) apply_tag_rulesets ;;
  approval) apply_approval ;;
  reporting) turn_on reporting private-vulnerability-reporting ;;
  immutable) turn_on immutable immutable-releases ;;
  pages) apply_pages ;;
  all)
    apply_branch_ruleset
    apply_tag_rulesets
    apply_approval
    turn_on reporting private-vulnerability-reporting
    turn_on immutable immutable-releases
    ;;
esac
