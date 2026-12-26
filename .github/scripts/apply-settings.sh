#!/bin/sh
# Acts on the current checkout's repository, or on REPO=OWNER/NAME.
set -eu

usage() {
  echo 'apply-settings: usage: apply-settings.sh [--apply] ruleset|reporting|immutable|pages|all' >&2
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
  ruleset | reporting | immutable | pages | all) target=$1 ;;
  *) usage ;;
esac

ruleset_file=$(cd "$(dirname "$0")/../rulesets" && pwd)/main.json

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

# change METHOD ENDPOINT [FILE]; sets `response` when applying.
change() {
  if [ "$apply" = no ]; then
    printf '%s: would run: gh api -X %s repos/%s/%s%s\n' "$name" "$1" "$repo" "$2" "${3:+ --input $3}"
  else
    response=$(gh api -X "$1" "repos/$repo/$2" ${3:+--input "$3"})
  fi
}

apply_ruleset() {
  name=ruleset
  meta=$(gh api "repos/$repo")
  branch=$(printf '%s\n' "$meta" | jq -r .default_branch)
  # 15368 is GitHub Actions, the only app whose ci-ok the ruleset accepts.
  runs=$(gh api "repos/$repo/commits/$branch/check-runs?check_name=ci-ok&app_id=15368&filter=latest")
  verdict=$(printf '%s\n' "$runs" | jq -r '.check_runs | max_by(.id) | .conclusion')
  [ "$verdict" = success ] || die 'ci-ok has not passed on main; merge the workflow first'

  summary='{enforcement, rules: (.rules | map(.type) | sort),
    bypass_actors: (.bypass_actors // [] | map({actor_id, actor_type, bypass_mode}) | sort)}'
  title=$(jq -r .name "$ruleset_file")
  list=$(gh api --paginate "repos/$repo/rulesets?includes_parents=false&per_page=100")
  id=$(printf '%s\n' "$list" |
    jq -rs --arg title "$title" 'add | map(select(.name == $title)) | .[0].id // empty')

  if [ -n "$id" ]; then
    current=$(gh api "repos/$repo/rulesets/$id")
    state=$(printf '%s\n' "$current" | jq -cS "$summary")
    printf 'ruleset: now: %s\n' "$state"
    change PUT "rulesets/$id" "$ruleset_file"
  else
    printf 'ruleset: now: no ruleset named "%s"\n' "$title"
    change POST rulesets "$ruleset_file"
  fi
  [ "$apply" = yes ] || return 0

  [ -n "$id" ] || id=$(printf '%s\n' "$response" | jq -r .id)
  actual=$(gh api "repos/$repo/rulesets/$id")
  wanted=$(jq -cS "$summary" "$ruleset_file")
  got=$(printf '%s\n' "$actual" | jq -cS "$summary")
  bypass=$(printf '%s\n' "$actual" | jq -r .current_user_can_bypass)
  [ "$got" = "$wanted" ] && [ "$bypass" = always ] || die 'ruleset did not take effect'
  echo 'ruleset: applied'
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

  actual=$(gh api "repos/$repo/$2")
  enabled=$(printf '%s\n' "$actual" | jq -r .enabled)
  [ "$enabled" = true ] || die "$name did not take effect"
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
  change "$method" pages "$file"
  actual=$(gh api "repos/$repo/pages")
  build_type=$(printf '%s\n' "$actual" | jq -r .build_type)
  [ "$build_type" = workflow ] || die 'pages did not take effect'
  echo 'pages: applied'
}

case $target in
  ruleset) apply_ruleset ;;
  reporting) turn_on reporting private-vulnerability-reporting ;;
  immutable) turn_on immutable immutable-releases ;;
  pages) apply_pages ;;
  all)
    apply_ruleset
    turn_on reporting private-vulnerability-reporting
    turn_on immutable immutable-releases
    ;;
esac
