#!/bin/sh
# The description is written by a stranger: it is only ever read as text.
set -eu

failed=0
report() {
  printf 'contribution: %s\n' "$1" >&2
  failed=1
}

if [ "$#" -ne 3 ]; then
  report 'usage: contribution.sh BODY_FILE BASE HEAD'
  exit 1
fi
body_file=$1
base=$2
head=$3

# A shallow or unrelated history would hide commits from the range, so it is refused.
if git merge-base "$base" "$head" >/dev/null 2>&1 &&
  commits=$(git rev-list --no-merges "$base..$head" 2>/dev/null); then
  for commit in $commits; do
    email=$(git log -1 --format=%ae "$commit")
    if ! git log -1 --format='%(trailers:key=Signed-off-by,valueonly)' "$commit" |
      EMAIL=$email awk '
        match($0, /<[^<>]*>[ \t]*$/) {
          signer = substr($0, RSTART + 1)
          sub(/>[ \t]*$/, "", signer)
          if (tolower(signer) == tolower(ENVIRON["EMAIL"])) found = 1
        }
        END { exit !found }
      '; then
      report "commit $(git rev-parse --short "$commit") has no Signed-off-by line for $email; run: git rebase --signoff $(git rev-parse --short "$base")"
    fi
  done
else
  report "cannot read the commits between $base and $head"
fi

if [ ! -r "$body_file" ]; then
  report "cannot read the description in $body_file"
  exit 1
fi

# An unclosed comment hides the rest only from the start of a line, as GitHub renders it.
problems=$(
  tr -d '\r' <"$body_file" | awk '
    { text = text $0 "\n" }

    function visible(s,    out, open, rest, close_at, before) {
      out = ""
      while ((open = index(s, "<!--")) > 0) {
        before = out substr(s, 1, open - 1)
        rest = substr(s, open + 4)
        close_at = index(rest, "-->")
        if (close_at > 0) {
          out = before
          s = substr(rest, close_at + 3)
        } else if (before ~ /(^|\n)[ \t]*$/) {
          return before
        } else {
          out = before "<!--"
          s = rest
        }
      }
      return out s
    }

    function present(name) {
      if (!(name in seen)) {
        print "the description has no \"## " name "\" section; start from .github/PULL_REQUEST_TEMPLATE.md"
        return 0
      }
      if (content[name] == "") {
        print "\"" name "\" is empty"
        return 0
      }
      return 1
    }

    END {
      count = split(visible(text), lines, "\n")
      section = ""
      for (i = 1; i <= count; i++) {
        line = lines[i]
        sub(/[ \t]+$/, "", line)
        if (line ~ /^## /) {
          section = substr(line, 4)
          seen[section] = 1
          continue
        }
        if (line == "") continue
        content[section] = content[section] line "\n"

        ticked = line ~ /^[ \t]*[-*][ \t]+\[[xX]\]/
        if (section == "Linked issue") {
          if (line ~ /#[0-9]+|\/issues\/[0-9]+|^[ \t]*[0-9]+$/ || tolower(line) ~ /small fix/) issue = 1
        } else if (section == "AI use") {
          if (line ~ /^[ \t]*[-*][ \t]+\[[ xX]\][ \t]+No AI tools were used/) {
            boxes += ticked
          } else if (line ~ /^[ \t]*[-*][ \t]+\[[ xX]\][ \t]+AI tools helped/) {
            boxes += ticked
            helped += ticked
          } else {
            detail = 1
          }
        } else if (section == "Before you submit") {
          if (ticked && line ~ /read, run and understood every line/) understood = 1
        }
      }

      present("What and why")
      if (present("Linked issue") && !issue)
        print "\"Linked issue\" names no issue; write its number, or \"small fix\""
      present("How I tested it")
      if (present("AI use")) {
        if (boxes != 1) print "tick exactly one box under \"AI use\""
        else if (helped && !detail) print "\"AI use\" says AI tools helped but not which or for what"
      }
      if (present("Before you submit") && !understood)
        print "the box about reading, running and understanding every line is not ticked"
    }
  '
)

while IFS= read -r problem; do
  [ -z "$problem" ] || report "$problem"
done <<PROBLEMS
$problems
PROBLEMS

exit "$failed"
