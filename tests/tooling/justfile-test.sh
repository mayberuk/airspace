#!/bin/sh
# Runs the justfile's recipes: tooling over stub steps, and the real secret scan when it needs
# no download.
set -eu

root=$(cd "$(dirname "$0")/../.." && pwd)
work=$(mktemp -d)
trap 'rm -r -- "${work:?}"' EXIT
failed=0

fail() {
  printf 'FAIL %s\n' "$1" >&2
  failed=1
}

mkdir -p "$work/bin" "$work/offline" "$work/tests/identity" "$work/tests/tooling"
cp "$root/justfile" "$work/justfile"

# step FILE NAME records NAME, and fails when FAILING names it.
step() {
  # shellcheck disable=SC2016
  printf '#!/bin/sh\necho %s >>"$STEPS"\n[ "$FAILING" != %s ]\n' "$2" "$2" >"$1"
}

printf '#!/bin/sh\nprintf "a.sh\\0"\n' >"$work/bin/git"
step "$work/bin/shellcheck" shellcheck
chmod +x "$work/bin/git" "$work/bin/shellcheck"
step "$work/tests/tooling/comments-gate.sh" comments-gate
step "$work/tests/identity/icons-test.sh" icons-test
step "$work/tests/tooling/a-test.sh" a-test
step "$work/tests/tooling/b-test.sh" b-test
step "$work/tests/tooling/docs-check-test.sh" docs-check-test
# shellcheck disable=SC2016 # the stub expands these when it runs
printf '#!/bin/sh\necho "$1" >>"$STEPS"\n[ "$FAILING" != "$1" ]\n' >"$work/tests/tooling/with-tool.sh"

# tooling FAILING
tooling() {
  : >"$work/steps"
  status=0
  PATH=$work/bin:$PATH STEPS=$work/steps FAILING=$1 \
    just --justfile "$work/justfile" --working-directory "$work" tooling >"$work/out" 2>&1 || status=$?
}

tooling none
[ "$status" -eq 0 ] || fail "tooling: exit $status: $(cat "$work/out")"
[ "$(cat "$work/steps")" = "shellcheck
comments-gate
icons-test
a-test
b-test
actionlint" ] || fail "tooling ran: $(cat "$work/steps")"

for failing in shellcheck comments-gate icons-test a-test b-test actionlint; do
  tooling "$failing"
  [ "$status" -ne 0 ] || fail "tooling passed although $failing failed"
done

# A stub curl keeps the scan off the network, so it runs only when gitleaks is already cached.
printf '#!/bin/sh\nexit 1\n' >"$work/offline/curl"
chmod +x "$work/offline/curl"
status=0
output=$(cd "$root" && PATH=$work/offline:$PATH just secrets 2>&1) || status=$?
case $output in
  *'with-tool: cannot download '* | *'with-tool: no gitleaks build for '*)
    echo 'justfile-test: skipped the secret scan, because gitleaks is not cached'
    ;;
  *) [ "$status" -eq 0 ] || fail "just secrets: exit $status: $output" ;;
esac

exit "$failed"
