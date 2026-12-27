#!/usr/bin/env bash
# Checks clean-machine.sh against a stub podman, which answers each step by its label.
# Stub bodies are quoted so that they expand when the stub runs.
# shellcheck disable=SC2016
set -euo pipefail

pkg=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
script=$pkg/tests/clean-machine.sh
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT

fail() {
  printf 'FAIL %s\n' "$*" >&2
  if [ -e "$work/case/out" ]; then
    cat "$work/case/out" "$work/case/err" >&2
  fi
  exit 1
}

expect() {
  [ "$2" = "$3" ] || fail "$1"$'\n'"expected: $2"$'\n'"found: $3"
}

tools=$work/tools
mkdir "$tools" "$work/old" "$work/new"
for tool in bash cat comm cut dirname grep mkdir rm sed sh sleep sort tail timeout; do
  ln -s "$(command -v "$tool")" "$tools/$tool"
done
echo old >"$work/old/install.sh"
echo new >"$work/new/install.sh"

stubs=$work/stubs
mkdir "$stubs" "$work/systemctl"
cat >"$stubs/podman" <<'STUB'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"$CASE/calls"
case "$1 ${2:-}" in
  'container exists') [ -e "$CASE/running" ] ;;
  'run --rm')
    printf '%s\0' "$@" >"$CASE/run"
    : >"$CASE/running"
    ;;
  'rm --force') rm -f "$CASE/running" ;;
  'exec '*)
    label=${!#}
    printf '%s\n' "$label" >>"$CASE/steps"
    if [ -e "$CASE/answer/$label" ]; then
      cat "$CASE/answer/$label"
    fi
    if [ -e "$CASE/status/$label" ]; then
      exit "$(<"$CASE/status/$label")"
    fi
    ;;
  *)
    echo "podman $*" >>"$CASE/unexpected"
    exit 99
    ;;
esac
STUB
# Kept apart, so that a case can leave podman out and still record a systemctl call.
cat >"$work/systemctl/systemctl" <<'STUB'
#!/bin/sh
echo "systemctl $*" >>"$CASE/unexpected"
exit 99
STUB
chmod +x "$stubs/podman" "$work/systemctl/systemctl"

old=1111111111111111111111111111111111111111
new=2222222222222222222222222222222222222222
left='/home/tester/.config/airspace/machine.toml
/home/tester/.local/state/airspace/ledger.jsonl'

# A case in which every step goes well.
new_case() {
  rm -rf -- "$work/case"
  mkdir -p "$work/case/answer" "$work/case/status"
  answer booted running
  answer user 1000
  answer before /home/tester/.bashrc
  answer install 'airspace ran this job'
  answer old-version "$old"
  answer run 'ran in the container'
  ends_with held 75
  answer held-after "$old"
  answer new-version "$new"
  answer upgrade-after "$new"
  answer rollback-after "$old"
  answer job-ends survived
  answer uninstall 'uninstall.sh: the state is kept'
  answer left "/home/tester/.bashrc
$left"
  answer refusal 'install.sh: airspace needs systemd 254 or newer; this machine has 252.'
  answer after /home/tester/.bashrc
  path=$stubs:$work/systemctl:$tools
}

answer() {
  printf '%s\n' "$2" >"$work/case/answer/$1"
}

ends_with() {
  echo "$2" >"$work/case/status/$1"
}

run() {
  : >"$work/case/calls"
  : >"$work/case/steps"
  status=0
  env -i HOME="$work/case/home" CASE="$work/case" PATH="$path" \
    bash "$script" "$@" >"$work/case/out" 2>"$work/case/err" || status=$?
  [ ! -e "$work/case/unexpected" ] || fail "an unexpected call: $(<"$work/case/unexpected")"
}

full() {
  run image:1 "$work/old" "$work/new"
}

# The name in the run line, and every call that can end a container.
expect_removed() {
  local name
  name=$(grep -m1 -oE 'airspace-clean-[0-9]+-[0-9]+' "$work/case/calls") || fail "$1: no name"
  expect "$1: exactly the named container is removed, last" "rm --force --time 0 $name" \
    "$(grep -E '^(rm|stop|kill|container rm|container stop|system|pod) ' "$work/case/calls")"
  expect "$1: the removal is the last call" "rm --force --time 0 $name" "$(tail -n 1 "$work/case/calls")"
}

steps_of() {
  sed -n 's/^\(ok  \|FAIL\) \([a-z-]*\):.*/\1 \2/p' "$work/case/out" | sed 's/  */ /'
}

# Argument checks come before podman is touched.
mkdir "$work/empty" "$work/co:lon"
echo x >"$work/co:lon/install.sh"
for case_name in none two four unknown empty-image old-empty new-empty colon; do
  new_case
  case $case_name in
    none) run ;;
    two) run image:1 "$work/old" ;;
    four) run image:1 "$work/old" "$work/new" extra ;;
    unknown) run --privileged image:1 "$work/old" "$work/new" ;;
    empty-image) run '' "$work/old" "$work/new" ;;
    old-empty) run image:1 "$work/empty" "$work/new" ;;
    new-empty) run image:1 "$work/old" "$work/empty" ;;
    colon) run image:1 "$work/co:lon" "$work/new" ;;
  esac
  expect "$case_name: exits 64" 64 "$status"
  expect "$case_name: calls no podman" '' "$(<"$work/case/calls")"
done

new_case
path=$work/systemctl:$tools
full
expect 'without podman it exits 2' 2 "$status"
expect 'without podman it says why' 'clean-machine.sh: podman is needed' "$(<"$work/case/err")"

new_case
full
expect 'a good run exits 0' 0 "$status"
expect 'a good run reports each step' "$(printf 'ok %s\n' container user install run job held \
  upgrade rollback job-ends uninstall left)" "$(steps_of)"
expect_removed 'a good run'
mapfile -d '' -t line <"$work/case/run"
name=${line[7]}
[[ $name =~ ^airspace-clean-[0-9]+-[0-9]+$ ]] || fail "the container name is $name"
expect 'the run line' "$(printf '%s\n' run --rm --systemd=always --detach --security-opt \
  label=disable --name "$name" --volume "$work/old:/assets/old:ro" \
  --volume "$work/new:/assets/new:ro" image:1 sh -c)" "$(printf '%s\n' "${line[@]:0:15}")"
expect 'the run line ends with one script' 16 "${#line[@]}"
first_name=$name
new_case
full
mapfile -d '' -t line <"$work/case/run"
[ "${line[7]}" != "$first_name" ] || fail 'the container name is used again'
grep -qF -- '--user tester ' "$work/case/calls" || fail 'no step runs as the user'
grep -qF "upgrade --when-safe --no-ci-fence --to $old" "$work/case/calls" ||
  fail 'the rollback does not name the old version'
grep -qF 'sh -s -- --yes --no-ci-fence' "$work/case/calls" ||
  fail 'the second install does not pass --no-ci-fence'

# What goes wrong, the step that says so, and whether the run goes on to uninstall.
while read -r label kind value step goes_on; do
  new_case
  case $kind in
    status) ends_with "$label" "$value" ;;
    answer) answer "$label" "$value" ;;
  esac
  full
  expect "$label $value: exits 1" 1 "$status"
  expect "$label $value: the step that fails" "FAIL $step" "$(steps_of | grep '^FAIL' | head -n 1)"
  reached=no
  if grep -qx uninstall "$work/case/steps"; then
    reached=yes
  fi
  expect "$label $value: goes on" "$goes_on" "$reached"
  expect_removed "$label $value"
done <<CASES
user status 1 user no
install status 1 install no
install answer nothing install no
old-version answer nothing install no
run status 1 run yes
job-runs status 1 job yes
held status 0 held yes
held status 1 held yes
held-after status 1 held yes
held-after answer $new held yes
upgrade status 75 upgrade yes
new-version answer $old upgrade yes
upgrade-after status 1 upgrade yes
rollback status 1 rollback yes
rollback-after answer $new rollback yes
job-ends status 1 job-ends yes
uninstall status 75 uninstall yes
left answer /home/tester/.local/bin/aspc left yes
left answer /run/user/1000/airspace/aspc.sock left yes
left answer /run/user/1000/airspace-jobs.lock left yes
CASES

new_case
ends_with booted 1
answer booted starting
# The stub's run makes the container; removing the mark makes it look ended.
cat >"$work/case/gone" <<'STUB'
#!/bin/sh
rm -f "$CASE/running"
echo starting
STUB
mkdir "$work/case/bin"
sed 's|    label=${!#}|&\n    [ "$label" != booted ] \|\| sh "$CASE/gone"|' "$stubs/podman" >"$work/case/bin/podman"
chmod +x "$work/case/bin/podman"
path=$work/case/bin:$work/systemctl:$tools
full
expect 'a container that ends while starting exits 1' 1 "$status"
expect 'a container that ends while starting is said' 'FAIL container' "$(steps_of)"
expect_removed 'a container that ends'

new_case
ends_with refusal 1
run --expect-refusal debian:12 "$work/old" "$work/new"
expect 'a refusal exits 0' 0 "$status"
expect 'a refusal reports its steps' "$(printf 'ok %s\n' container user refusal nothing-written)" \
  "$(steps_of)"
expect 'a refusal runs only the install' "$(printf '%s\n' booted user before refusal after)" \
  "$(<"$work/case/steps")"
expect_removed 'a refusal'

while read -r what step; do
  new_case
  ends_with refusal 1
  case $what in
    installed) ends_with refusal 0 ;;
    other-message) answer refusal 'install.sh: airspace runs on Linux only' ;;
    wrote) answer after /home/tester/new-file ;;
  esac
  run --expect-refusal debian:12 "$work/old" "$work/new"
  expect "$what: exits 1" 1 "$status"
  expect "$what: the step that fails" "FAIL $step" "$(steps_of | grep '^FAIL')"
  expect_removed "$what"
done <<'CASES'
installed refusal
other-message refusal
wrote nothing-written
CASES

echo 'clean-machine-self-test: ok'
