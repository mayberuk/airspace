#!/bin/sh
# usage: tested-tree.sh record DIR | passed
# Lets a push to main skip the jobs its pull request passed on the identical tree. The record is an
# artifact named after the tree: main cannot read a pull request's cache, and a commit status would
# need a write permission.
set -eu

artifact_name() {
  tree=$(git rev-parse 'HEAD^{tree}')
  printf 'tested-tree-%s\n' "$tree"
}

# Printing no job name makes the caller run everything.
none() {
  printf 'tested-tree: %s\n' "$1" >&2
  exit 0
}

passed() {
  # Only main saves the build cache, so a push that changes what the cache holds runs in full.
  changed=$(git diff --name-only --no-renames "${BEFORE-}" HEAD) || none 'the pushed range is unreadable'
  cache_inputs='(^|/)Cargo\.(toml|lock)$|^rust-toolchain\.toml$|^\.github/workflows/ci\.yml$'
  ! printf '%s\n' "$changed" | grep -Eq "$cache_inputs" || none 'this push changes the build cache'

  artifact=$(artifact_name) || none 'the tree is unreadable'
  head=$(gh api "repos/$REPO/commits/$SHA/pulls" --jq ".[] | select(.merged_at != null
    and .merge_commit_sha == \"$SHA\" and .base.ref == \"$DEFAULT_BRANCH\") | .head.sha") ||
    none 'the pull request lookup failed'
  [ -n "$head" ] || none 'no merged pull request made this commit'
  # A fork's run is no proof: an earlier commit there could have filled the cache its last one built from.
  # The newest run decides: an older pass does not answer a later failure on the same tree.
  run=$(gh api "repos/$REPO/actions/artifacts?name=$artifact&per_page=100" --jq "[.artifacts[]
    | select(.expired == false and .workflow_run.head_sha == \"$head\"
      and .workflow_run.head_repository_id == .workflow_run.repository_id) | .workflow_run.id]
    | max // empty") || none 'the record lookup failed'
  [ -n "$run" ] || none 'the pull request did not test this tree'
  ok=$(gh api "repos/$REPO/actions/runs/$run" --jq "select(.event == \"pull_request\"
    and .conclusion == \"success\" and .head_sha == \"$head\"
    and (.path | split(\"@\")[0]) == \".github/workflows/ci.yml\") | .id") ||
    none "run $run could not be read"
  [ -n "$ok" ] || none "run $run of this tree did not pass"
  jobs=$(gh api --paginate "repos/$REPO/actions/runs/$run/jobs?filter=latest&per_page=100" \
    --jq '.jobs[] | select(.conclusion == "success") | .name') || none "the jobs of run $run could not be read"
  printf 'tested-tree: run %s passed on this tree\n' "$run" >&2
  printf '%s\n' "$jobs"
}

case ${1-} in
  record)
    artifact=$(artifact_name)
    printf '%s\n' "$artifact" >"$2/tested-tree"
    printf 'name=%s\n' "$artifact"
    ;;
  passed) passed ;;
  *)
    echo 'tested-tree: usage: tested-tree.sh record DIR | passed' >&2
    exit 64
    ;;
esac
