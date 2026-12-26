#!/bin/sh
# Backticks and dollar signs in the descriptions below are literal text.
# shellcheck disable=SC2016
set -eu

root=$(cd "$(dirname "$0")/../.." && pwd)
script=$root/.github/scripts/contribution.sh
template=$root/.github/PULL_REQUEST_TEMPLATE.md
work=$(mktemp -d)
# Git's objects are read-only, and rm would stop to ask about them at a terminal.
trap 'chmod -R u+w "${work:?}"; rm -r -- "${work:?}"' EXIT
failed=0

# A hook exports GIT_DIR and friends, which would send these commits into the caller's repository.
for variable in $(env | sed -n 's/^\(GIT_[A-Za-z0-9_]*\)=.*/\1/p'); do
  unset "$variable"
done
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
export GIT_AUTHOR_NAME=Ann GIT_AUTHOR_EMAIL=ann@example.com
export GIT_COMMITTER_NAME=Ann GIT_COMMITTER_EMAIL=ann@example.com

git init -q -b main "$work/repo"
cd "$work/repo"

commit() {
  git commit -q --allow-empty -m "$1"
  git rev-parse HEAD
}

signed='Signed-off-by: Ann <ann@example.com>'
base=$(commit base)
good=$(commit "good

$signed")

git checkout -q -b unsigned "$base"
unsigned=$(commit unsigned)
after_unsigned=$(commit "signed on top

$signed")

git checkout -q -b other "$base"
other=$(commit "signed by someone else

Signed-off-by: Bob <bob@example.com>")

git checkout -q -b mixed-case "$base"
mixed_case=$(GIT_AUTHOR_EMAIL=Ann@Example.COM commit "case differs

Signed-off-by: Bob <bob@example.com>
$signed")

git checkout -q -b name-only "$base"
name_only=$(commit "address outside the brackets

Signed-off-by: ann@example.com <bob@example.com>")

git checkout -q -b side "$base"
commit "side

$signed" >/dev/null
git checkout -q -b merged "$good"
git merge -q --no-ff -m 'merge without sign-off' side
merged=$(git rev-parse HEAD)

git checkout -q --orphan unrelated
unrelated=$(commit "unrelated

$signed")

body() {
  cat <<'BODY'
## What and why
Fixes the queue order.

## Linked issue
#12

## How I tested it
just check

## AI use
- [x] No AI tools were used
- [ ] AI tools helped (say which, and for what, below)

## Before you submit
- [x] I have read, run and understood every line of this change, and I will answer review comments myself
BODY
}

# check NAME STATUS OUTPUT BODY_FILE [BASE HEAD]
check() {
  name=$1
  expected_status=$2
  expected_output=$3
  status=0
  output=$(sh "$script" "$4" "${5-$base}" "${6-$good}" 2>&1) || status=$?
  if [ "$status" -ne "$expected_status" ] || [ "$output" != "$expected_output" ]; then
    printf 'FAIL %s: expected exit %s, got %s\n' "$name" "$expected_status" "$status" >&2
    printf 'Expected output:\n%s\nActual output:\n%s\n' "$expected_output" "$output" >&2
    failed=1
  fi
}

# edited NAME STATUS OUTPUT SED_SCRIPT
edited() {
  body | sed "$4" >"$work/body.md"
  check "$1" "$2" "$3" "$work/body.md"
}

short() {
  git rev-parse --short "$1"
}

no_sign_off() {
  printf 'contribution: commit %s has no Signed-off-by line for %s; run: git rebase --signoff %s' \
    "$(short "$1")" "$2" "$(short "$base")"
}

body >"$work/good.md"
check 'good pull request' 0 '' "$work/good.md"
body | sed 's/$/\r/' >"$work/crlf.md"
check 'good body with CRLF' 0 '' "$work/crlf.md"

check 'commit without sign-off below a signed one' 1 \
  "$(no_sign_off "$unsigned" ann@example.com)" "$work/good.md" "$base" "$after_unsigned"
check 'sign-off by someone else' 1 \
  "$(no_sign_off "$other" ann@example.com)" "$work/good.md" "$base" "$other"
check 'author address used as the signer name' 1 \
  "$(no_sign_off "$name_only" ann@example.com)" "$work/good.md" "$base" "$name_only"
check 'email case and a second trailer' 0 '' "$work/good.md" "$base" "$mixed_case"
check 'merge commit without sign-off' 0 '' "$work/good.md" "$base" "$merged"

absent=0000000000000000000000000000000000000001
check 'missing base commit' 1 \
  "contribution: cannot read the commits between $absent and $good" "$work/good.md" "$absent" "$good"
check 'missing head commit' 1 \
  "contribution: cannot read the commits between $base and $absent" "$work/good.md" "$base" "$absent"
check 'no common history' 1 \
  "contribution: cannot read the commits between $base and $unrelated" "$work/good.md" "$base" "$unrelated"

for heading in 'What and why' 'Linked issue' 'How I tested it' 'AI use' 'Before you submit'; do
  edited "missing section: $heading" 1 \
    "contribution: the description has no \"## $heading\" section; start from .github/PULL_REQUEST_TEMPLATE.md" \
    "s/^## $heading\$/## Something else/"
  if ! grep -qx "## $heading" "$template"; then
    printf 'FAIL template heading: "## %s" is not in the template\n' "$heading" >&2
    failed=1
  fi
done

edited 'empty section' 1 'contribution: "What and why" is empty' '/^Fixes the queue/d'
edited 'empty last section' 1 'contribution: "Before you submit" is empty' '/I have read/d'
edited 'section holding only a comment' 1 'contribution: "How I tested it" is empty' \
  's/^just check$/<!-- just check -->/'
edited 'section holding only a multi-line comment' 1 'contribution: "How I tested it" is empty' \
  's/^just check$/<!--\njust check\n-->/'
edited 'unclosed comment at the start of a line' 1 'contribution: "How I tested it" is empty
contribution: the description has no "## AI use" section; start from .github/PULL_REQUEST_TEMPLATE.md
contribution: the description has no "## Before you submit" section; start from .github/PULL_REQUEST_TEMPLATE.md' \
  's/^just check$/<!-- just check/'
edited 'comment opener quoted in a sentence' 0 '' 's/^just check$/Typed `<!--` into the form./'
edited 'text between two comments' 0 '' 's/^just check$/<!-- a --> ran it <!-- b -->/'

names_no_issue='contribution: "Linked issue" names no issue; write its number, or "small fix"'
edited 'linked issue in words' 1 "$names_no_issue" 's/^#12$/the queue one/'
edited 'digits inside a word are not an issue' 1 "$names_no_issue" 's/^#12$/see the v2 notes/'
edited 'bare issue number' 0 '' 's/^#12$/12/'
edited 'issue number in a sentence' 0 '' 's/^#12$/Closes #12./'
edited 'issue address' 0 '' 's|^#12$|https://github.com/mayberuk/airspace/issues/12|'
edited 'small fix' 0 '' 's/^#12$/Small fix/'

one_box='contribution: tick exactly one box under "AI use"'
edited 'no AI box ticked' 1 "$one_box" 's/\[x\] No AI/[ ] No AI/'
edited 'both AI boxes ticked' 1 "$one_box" 's/\[ \] AI tools/[x] AI tools/'
edited 'AI help with no detail' 1 'contribution: "AI use" says AI tools helped but not which or for what' \
  's/\[x\] No AI/[ ] No AI/; s/\[ \] AI tools.*/[X] AI tools helped (say which, and for what, below)/'
edited 'AI help with detail' 0 '' \
  's/\[x\] No AI/[ ] No AI/; s/\[ \] AI tools.*/[x] AI tools helped (say which, and for what, below)\nClaude wrote the test./'
edited 'AI detail after the label' 0 '' \
  's/\[x\] No AI/[ ] No AI/; s/\[ \] AI tools.*/[x] AI tools helped: Claude wrote the test/'
edited 'AI detail after the hint' 0 '' \
  's/\[x\] No AI/[ ] No AI/; s/\[ \] AI tools.*/[x] AI tools helped (say which, and for what, below) - Claude, the test/'
edited 'AI detail in place of the hint' 0 '' \
  's/\[x\] No AI/[ ] No AI/; s/\[ \] AI tools.*/[x] AI tools helped (Claude wrote the test)/'
edited 'punctuation is not AI detail' 1 'contribution: "AI use" says AI tools helped but not which or for what' \
  's/\[x\] No AI/[ ] No AI/; s/\[ \] AI tools.*/[x] AI tools helped./'

edited 'comment opener inside a code fence' 0 '' 's/^just check$/```\n<!--\n```/'
edited 'comment opener inside a tilde fence' 0 '' 's/^just check$/~~~text\n<!--\n~~~/'
edited 'a shorter fence does not close a longer one' 0 '' 's/^just check$/````\n```\n<!--\n````/'
edited 'fence marker inside a comment opens nothing' 0 '' 's/^just check$/<!--\n```\n-->\njust check/'
edited 'comment after a closed fence is still stripped' 1 'contribution: "Linked issue" is empty' \
  's/^just check$/```\njust check\n```/; s/^#12$/<!-- #12 -->/'
edited 'inline backticks are not a fence' 1 'contribution: "Linked issue" is empty' \
  's/^just check$/```x``` ran/; s/^#12$/<!-- #12 -->/'
edited 'heading inside a code fence is not a section' 1 \
  'contribution: the description has no "## How I tested it" section; start from .github/PULL_REQUEST_TEMPLATE.md' \
  's/^## How I tested it$/```\n## How I tested it\n```/'

edited 'understanding box not ticked' 1 \
  'contribution: the box about reading, running and understanding every line is not ticked' \
  's/\[x\] I have read/[ ] I have read/'

edited 'body text is never run' 0 '' 's/^just check$/$(touch ran) `touch ran`/'
if [ -e ran ]; then
  printf 'FAIL body text is never run: a command in the description ran\n' >&2
  failed=1
fi

check 'untouched template' 1 'contribution: "What and why" is empty
contribution: "Linked issue" is empty
contribution: "How I tested it" is empty
contribution: tick exactly one box under "AI use"
contribution: the box about reading, running and understanding every line is not ticked' "$template"

: >"$work/empty.md"
sign_off_and_sections=$(
  no_sign_off "$unsigned" ann@example.com
  printf '\n'
  for heading in 'What and why' 'Linked issue' 'How I tested it' 'AI use' 'Before you submit'; do
    printf 'contribution: the description has no "## %s" section; start from .github/PULL_REQUEST_TEMPLATE.md\n' "$heading"
  done
)
check 'every problem is listed' 1 "$sign_off_and_sections" "$work/empty.md" "$base" "$unsigned"

check 'unreadable description' 1 "contribution: cannot read the description in $work/none.md" "$work/none.md"

status=0
output=$(sh "$script" "$work/good.md" "$base" 2>&1) || status=$?
if [ "$status" -ne 1 ] || [ "$output" != 'contribution: usage: contribution.sh BODY_FILE BASE HEAD' ]; then
  printf 'FAIL missing argument: exit %s, output: %s\n' "$status" "$output" >&2
  failed=1
fi

exit "$failed"
