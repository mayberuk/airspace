#!/bin/sh
set -eu

unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@example.invalid
export GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@example.invalid

script=$(git rev-parse --show-toplevel)/.github/scripts/changes.sh
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
repo=$tmp/repo
failed=0

write() {
  for file do
    mkdir -p "$repo/$(dirname "$file")"
    printf 'change\n' >>"$repo/$file"
  done
}

commit() {
  git -C "$repo" add -A
  git -C "$repo" commit -qm change
  git -C "$repo" rev-parse HEAD
}

from() {
  git -C "$repo" checkout -q --detach "$1"
}

change() {
  from "$base"
  write "$@"
  head=$(commit)
}

reset_event() {
  event=pull_request
  base_ref=main
  base_sha=$base
  head_repo=owner/airspace
}

# FLAGS is one t or f per output line: rust packaging docs plugin site contribution.
check() {
  name=$1
  flags=$2
  reason=${3-}
  expected=''
  # shellcheck disable=SC2086
  set -- $flags
  for key in rust packaging docs plugin site contribution; do
    value=false
    [ "$1" = t ] && value=true
    expected="$expected$key=$value
"
    shift
  done
  status=0
  (
    cd "$repo"
    EVENT_NAME=$event BASE_REF=$base_ref DEFAULT_BRANCH=main BASE_SHA=$base_sha \
      HEAD_SHA=$head HEAD_REPO=$head_repo REPO=owner/airspace sh "$script"
  ) >"$tmp/out" 2>"$tmp/err" || status=$?
  printf '%s' "$expected" >"$tmp/expected"
  if [ "$status" -ne 0 ] || ! cmp -s "$tmp/expected" "$tmp/out"; then
    printf 'FAIL %s: exit %s\n' "$name" "$status"
    diff "$tmp/expected" "$tmp/out" || true
    cat "$tmp/err"
    failed=1
  fi
  if [ -n "$reason" ] && ! grep -qxF -- "$reason" "$tmp/err"; then
    printf 'FAIL %s: stderr lacks "%s", got:\n' "$name" "$reason"
    cat "$tmp/err"
    failed=1
  fi
}

git init -q "$repo"
write site/build.sh docs/old.md crates/x/src/lib.rs README.md
base=$(commit)
reset_event

while IFS='|' read -r path flags; do
  change "$path"
  check "rule for $path" "$flags"
done <<'ROWS'
crates/x/AGENTS.md|f f t f f f
crates/x/CLAUDE.md|f f t f f f
crates/x/src/lib.rs|t t f f f f
Cargo.toml|t t f f f f
Cargo.lock|t t f f f f
rust-toolchain.toml|t t f f f f
rustfmt.toml|t t f f f f
packaging/install.sh|t t f f f f
packaging/icons/icon.svg|t t f f t f
packaging/icons/icon.png|t t f f t f
crates/airspace-web/assets/fonts/inter.woff2|t t f f t f
plugin/skills/x/SKILL.md|f f t t f f
.claude-plugin/marketplace.json|f f f t f f
site/index.html|f f f f t f
docs/contract.md|f f t f t f
README.md|f f t f t f
AGENTS.md|f f f f f f
CLAUDE.md|f f f f f f
DESIGN.md|f f f f f f
PRODUCT.md|f f f f f f
CHANGELOG.md|f f f f f f
CONTRIBUTING.md|f f f f f f
SECURITY.md|f f f f f f
CODE_OF_CONDUCT.md|f f f f f f
LICENSE|f f f f f f
NOTICE|f f f f f f
llms.txt|f f f f f f
tests/identity/check.sh|f f f f f f
.github/ISSUE_TEMPLATE/bug.yml|f f f f f f
.github/PULL_REQUEST_TEMPLATE.md|f f f f f f
.github/CODEOWNERS|f f f f f f
.github/rulesets/main.json|f f f f f f
.github/scripts/apply-settings.sh|f f f f f f
ROWS

for path in .github/workflows/ci.yml .github/scripts/changes.sh tests/tooling/x-test.sh \
  justfile deny.toml .config/nextest.toml unknown.txt other/Cargo.toml tests/AGENTS.md; do
  change "$path"
  check "everything for $path" 't t f t t f' "changes: everything, because $path has no rule"
  if grep -qF 'chosen from' "$tmp/err"; then
    printf 'FAIL everything for %s: the log also says the paths chose\n' "$path"
    failed=1
  fi
done

change docs/a.md docs/b.md
check 'docs only' 'f f t f t f'

change docs/a.md crates/x/src/lib.rs
check 'docs plus crates' 't t f f t f'

change plugin/a.json site/a.css
check 'results add up over plugin and site' 'f f t t t f'

from "$base"
git -C "$repo" mv docs/old.md crates/x/old.md
head=$(commit)
check 'rename out of docs/ into crates/' 't t f f t f'

from "$base"
git -C "$repo" rm -q crates/x/src/lib.rs
head=$(commit)
check 'deleted file' 't t f f f f'

change 'docs/café.md'
git -C "$repo" config core.quotePath false
check 'non-ASCII path name' 't t f t t f' \
  'changes: everything, because "docs/caf\303\251.md" has no rule'
git -C "$repo" config --unset core.quotePath

from "$base"
write crates/x/src/lib.rs
base_sha=$(commit)
change docs/a.md
check 'base branch moved on after the fork point' 'f f t f t f'
reset_event

change docs/a.md
base_sha=0000000000000000000000000000000000000001
check 'unknown base commit' 't t f t t f' 'changes: everything, because no merge base was found'
reset_event

head=$base
check 'empty diff' 't t f t t f' 'changes: everything, because the diff is empty'

change docs/a.md
tree=$(git -C "$repo" rev-parse "$head^{tree}")
object=$repo/.git/objects/$(printf '%s' "$tree" | cut -c1-2)/$(printf '%s' "$tree" | cut -c3-)
mv "$object" "$tmp/tree"
check 'failed diff' 't t f t t f' 'changes: everything, because git diff failed'
mv "$tmp/tree" "$object"

change docs/a.md
not_a_pr='changes: everything, because this is not a pull request against the default branch'
for event in push schedule; do
  head_repo=''
  check "$event event" 't t f t t f' "$not_a_pr"
done
reset_event
base_ref=initiative
check 'pull request against another branch' 't t f t t f' "$not_a_pr"
head_repo=someone/airspace
check 'fork against another branch' 't t f t t t' "$not_a_pr"
reset_event

head_repo=someone/airspace
check 'fork' 'f f t f t t'
head_repo=''
check 'deleted fork' 'f f t f t t'
reset_event
check 'own branch' 'f f t f t f'

from "$base"
write site/index.html
base=$(commit)
reset_event
from "$base"
git -C "$repo" rm -q site/build.sh
head=$(commit)
check 'site/build.sh deleted, site files left' 'f f f f t f'

from "$base"
git -C "$repo" rm -q site/build.sh site/index.html
head=$(commit)
check 'the whole site deleted' 'f f f f f f'

from "$base"
git -C "$repo" rm -q site/build.sh site/index.html
base=$(commit)
reset_event
change docs/a.md
check 'docs before there is a site' 'f f t f f f'
change unknown.txt
check 'everything before there is a site' 't t f t f f'

exit "$failed"
