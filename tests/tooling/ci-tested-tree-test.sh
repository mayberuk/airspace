#!/bin/sh
# Runs changes.sh as a push to main would, over a real history and a gh that serves fixtures
# through the script's own --jq filters.
# The job lists are split into arguments on purpose.
# shellcheck disable=SC2086
set -eu

unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@example.invalid
export GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@example.invalid

root=$(git rev-parse --show-toplevel)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
repo=$tmp/repo
api=$tmp/api
failed=0

mkdir -p "$tmp/bin" "$api"
cat >"$tmp/bin/gh" <<'GH'
#!/bin/sh
set -eu
[ "$1" = api ]
shift
[ "$1" != --paginate ] || shift
endpoint=$1
[ "$2" = --jq ]
filter=$3
case $endpoint in
  "repos/owner/airspace/commits/$SHA/pulls") kind=pulls file=pulls ;;
  "repos/owner/airspace/actions/artifacts?name="*) kind=artifacts file=artifacts ;;
  repos/owner/airspace/actions/runs/*/jobs\?*)
    kind=jobs id=${endpoint#*/runs/}
    file=jobs-${id%%/*} ;;
  repos/owner/airspace/actions/runs/*) kind=run file=run-${endpoint##*/} ;;
  *) exit 97 ;;
esac
[ "$kind" != "${BROKEN_LOOKUP-}" ] || exit 1
if [ "$kind" = artifacts ]; then
  name=${endpoint#*name=}
  jq --arg name "${name%%&*}" '.artifacts |= map(select(.name == $name))' "$API/$file.json" |
    jq -r "$filter"
else
  jq -r "$filter" "$API/$file.json"
fi
GH
chmod +x "$tmp/bin/gh"

write() {
  mkdir -p "$repo/$(dirname "$1")"
  printf '%s\n' "$2" >>"$repo/$1"
}

commit() {
  git -C "$repo" add -A
  git -C "$repo" commit -qm change
  git -C "$repo" rev-parse HEAD
}

from() {
  git -C "$repo" checkout -q --detach "$1"
}

merge() {
  from "$1"
  git -C "$repo" merge -q --no-ff -m merge "$2"
  git -C "$repo" rev-parse HEAD
}

all_jobs='changes tooling secrets lint test msrv arm64 packaging plugin site'

# run ID CONCLUSION JOB... : one finished ci run of the pull request and the jobs that passed in it.
run() {
  id=$1
  verdict=$2
  shift 2
  jq -n --argjson id "$id" --arg head "$pr_head" --arg conclusion "$verdict" \
    '{id: $id, event: "pull_request", head_sha: $head, path: ".github/workflows/ci.yml",
      conclusion: (if $conclusion == "running" then null else $conclusion end)}' >"$api/run-$id.json"
  # GitHub lists a job that did not run as skipped, not as absent.
  printf '%s\n' "$@" | jq -Rn --arg all "$all_jobs contribution" '[inputs] as $ran
    | {jobs: [$all | split(" ")[] | . as $name
      | {name: $name, conclusion: (if $ran | index($name) then "success" else "skipped" end)}]}' \
    >"$api/jobs-$id.json"
}

# record ID : the artifact that run ID uploads for the commit now checked out.
record() {
  mkdir -p "$tmp/runner"
  name=$(cd "$repo" && sh "$root/.github/scripts/tested-tree.sh" record "$tmp/runner")
  jq --arg name "${name#name=}" --arg head "$pr_head" --argjson id "$1" \
    '.artifacts += [{name: $name, expired: false, workflow_run:
      {id: $id, head_sha: $head, repository_id: 1, head_repository_id: 1}}]' \
    "$api/artifacts.json" >"$api/next.json"
  mv "$api/next.json" "$api/artifacts.json"
}

merged_as() {
  jq -n --arg sha "$1" --arg head "$pr_head" \
    '[{merged_at: "2026-01-01T00:00:00Z", merge_commit_sha: $sha, base: {ref: "main"},
       head: {sha: $head}}]' >"$api/pulls.json"
}

# setup [PATH] : a pull request that changes PATH, tested by a passing run 1, then merged.
setup() {
  rm -rf "$repo" "$api"
  mkdir -p "$api"
  echo '{"artifacts": []}' >"$api/artifacts.json"
  git init -q "$repo"
  write crates/x/src/lib.rs base
  write Cargo.lock base
  write site/build.sh base
  base=$(commit)
  write "${1:-crates/x/src/lib.rs}" branch
  pr_head=$(commit)
  merge "$base" "$pr_head" >/dev/null
  run 1 success $all_jobs
  record 1
  push_sha=$(merge "$base" "$pr_head")
  before=$base
  event=push
  ref=main
  broken_lookup=''
  merged_as "$push_sha"
}

# check NAME FLAGS : the flags follow the order of the keys below.
check() {
  name=$1
  set -- $2
  expected=''
  for key in rust packaging docs plugin site contribution; do
    value=false
    [ "$1" = t ] && value=true
    expected="$expected$key=$value
"
    shift
  done
  from "$push_sha"
  status=0
  (
    cd "$repo"
    PATH=$tmp/bin:$PATH API=$api BROKEN_LOOKUP=$broken_lookup EVENT_NAME=$event REF_NAME=$ref \
      DEFAULT_BRANCH=main REPO=owner/airspace SHA=$push_sha BEFORE=$before \
      sh "$root/.github/scripts/changes.sh"
  ) >"$tmp/out" 2>"$tmp/err" || status=$?
  printf '%s' "$expected" >"$tmp/expected"
  if [ "$status" -ne 0 ] || ! cmp -s "$tmp/expected" "$tmp/out"; then
    printf 'FAIL %s: exit %s\n' "$name" "$status"
    diff "$tmp/expected" "$tmp/out" || true
    cat "$tmp/err"
    failed=1
  fi
}

everything='t t f t t f'
nothing='f f f f f f'

setup
check 'the pull request tested the code that landed' "$nothing"

setup
from "$base"
write crates/y/src/lib.rs other
moved=$(commit)
push_sha=$(merge "$moved" "$pr_head")
before=$moved
merged_as "$push_sha"
check 'main moved in between' "$everything"

setup
echo '{"artifacts": []}' >"$api/artifacts.json"
check 'the pull request was never tested' "$everything"

for conclusion in failure cancelled running; do
  setup
  run 1 "$conclusion" $all_jobs
  check "the pull request run is $conclusion" "$everything"
done

setup
run 2 failure $all_jobs
from "$push_sha"
record 2
check 'a later run of the same tree failed' "$everything"

for edit in '.event = "workflow_dispatch"' '.path = ".github/workflows/other.yml"' \
  '.head_sha = "another"'; do
  setup
  jq "$edit" "$api/run-1.json" >"$api/next.json"
  mv "$api/next.json" "$api/run-1.json"
  check "a record whose run has $edit" "$everything"
done

for edit in '.expired = true' '.workflow_run.head_sha = "another"' \
  '.workflow_run.head_repository_id = 2'; do
  setup
  jq ".artifacts[] |= ($edit)" "$api/artifacts.json" >"$api/next.json"
  mv "$api/next.json" "$api/artifacts.json"
  check "a record with $edit" "$everything"
done

for edit in '.merged_at = null' '.merge_commit_sha = "another"' '.base.ref = "other"'; do
  setup
  jq ".[] |= ($edit)" "$api/pulls.json" >"$api/next.json"
  mv "$api/next.json" "$api/pulls.json"
  check "a pull request with $edit" "$everything"
done

setup
echo '[]' >"$api/pulls.json"
check 'no pull request made the commit' "$everything"

for kind in pulls artifacts run jobs; do
  setup
  broken_lookup=$kind
  check "the $kind lookup fails" "$everything"
done

setup
before=0000000000000000000000000000000000000000
check 'the pushed range is unknown' "$everything"

for path in Cargo.lock crates/x/Cargo.toml rust-toolchain.toml .github/workflows/ci.yml; do
  setup "$path"
  check "a push that changes $path fills the cache" "$everything"
done

setup docs/a.md
run 1 success changes tooling secrets docs site
check 'a docs pull request leaves the untested groups to main' 't t f t f f'

setup
run 1 success changes tooling secrets lint test msrv packaging site
check 'a group with one job not run is run' 't f f t f f'

setup
ref=release
check 'a push to another branch' "$everything"

for other in schedule workflow_dispatch; do
  setup
  event=$other
  check "a $other run" "$everything"
done

exit "$failed"
