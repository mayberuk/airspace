#!/usr/bin/env bash
# Stub bodies are quoted so that they expand when the stub runs.
# shellcheck disable=SC2016
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
pkg=$(dirname "$here")
root=$(dirname "$pkg")
work=$(mktemp -d)
failures=0

fail() {
  echo "FAIL: $*" >&2
  failures=$((failures + 1))
}

# Stubs record any call, so a dry run that reaches the real tools shows up in $work/calls.
mkdir -p "$work/stubs" "$work/home" "$work/prefix" "$work/units"
for tool in cargo systemctl; do
  {
    echo '#!/bin/sh'
    echo "echo \"$tool \$*\" >> \"\$STUB_CALLS\""
  } >"$work/stubs/$tool"
  chmod +x "$work/stubs/$tool"
done
echo 'case "$*" in *is-active*) exit 3 ;; esac' >>"$work/stubs/systemctl"

# Only these, and never the real tools that reach the account, its units or its agents.
tools=$work/tools
mkdir -p "$tools"
for tool in bash env sh cp mkdir ln mv rm readlink dirname basename install sed touch mktemp cat \
  id grep wc find realpath sha256sum; do
  ln -s "$(command -v "$tool")" "$tools/$tool"
done
stub() {
  printf '#!/bin/sh\n%s\n' "$2" >"$1"
  chmod +x "$1"
}
stub "$tools/sleep" ':'
stub "$tools/systemctl" 'echo "systemctl $*" >>"$STUB_CALLS"
case "$*" in *"$STUB_FAIL"*) exit 1 ;; esac'
# Answers only the one query the scripts may make, so that other arguments print nothing.
linger_query="show-user $(id -u) --property=Linger"
for folder in "$work/stubs" "$tools"; do
  stub "$folder/loginctl" 'echo "loginctl $*" >>"$STUB_CALLS"
[ "$*" = "'"$linger_query"'" ] || exit 64
[ -z "$FAKE" ] || [ ! -e "$FAKE/linger" ] || cat "$FAKE/linger"
[ -z "$FAKE" ] || [ ! -e "$FAKE/linger-fails" ] || exit 1'
done
for tool in claude codex; do
  stub "$tools/$tool" 'echo "'"$tool"' $*" >>"$STUB_CALLS"'
done

# Runs a script from packaging/ with every path confined to $work; sets $status and $out.
# state_env holds the state folder variables a case wants; the caller's own never leak in.
state_env=()
run_script() {
  local script=$1
  shift
  status=0
  env -u CARGO_TARGET_DIR -u AIRSPACE_STATE_DIR -u XDG_CONFIG_HOME -u XDG_STATE_HOME \
    -u AIRSPACE_LIB_DIR -u AIRSPACE_UNIT -u AIRSPACE_CONFIG -u FAKE \
    AIRSPACE_SOCKET="$work/aspc.sock" \
    "${state_env[@]}" HOME="$work/home" PREFIX="$work/prefix" SYSTEMD_USER_DIR="$work/units" \
    XDG_RUNTIME_DIR="$work/run" STUB_CALLS="$work/calls" PATH="$work/stubs:$tools" \
    bash "$pkg/$script" "$@" >"$work/out" 2>"$work/err" || status=$?
  out=$(<"$work/out")
}

expect_eq() {
  local name=$1 expected=$2 actual=$3
  if [ "$expected" != "$actual" ]; then
    fail "$name"
    diff <(printf '%s\n' "$expected") <(printf '%s\n' "$actual") >&2 || true
  fi
}

expect_untouched() {
  local name=$1
  expect_eq "$name: no file created under home, prefix or unit dir" "" \
    "$(find "$work/home" "$work/prefix" "$work/units" -mindepth 1)"
  if [ -e "$work/calls" ]; then
    fail "$name: a real tool was called: $(<"$work/calls")"
  fi
}

lib=$work/home/.local/lib/airspace
build_step="+ bash $root/packaging/bundle.sh BUNDLE"
import_step="+ BUNDLE/bin/aspc import BUNDLE"
unit_step="+ install -D -m 0644 $lib/COMMIT/units/airspace.service $work/units/airspace.service"
holder_step="+ install -D -m 0644 $lib/COMMIT/units/airspace-jobs.service $work/units/airspace-jobs.service"
link_steps="+ mkdir -p $work/prefix/bin $lib
+ ln -sfn $lib/current/bin/aspc $work/prefix/bin/.aspc.new
+ mv -T $work/prefix/bin/.aspc.new $work/prefix/bin/aspc
+ ln -sfn $lib/current/bin/airspaced $work/prefix/bin/.airspaced.new
+ mv -T $work/prefix/bin/.airspaced.new $work/prefix/bin/airspaced
+ ln -sfn COMMIT $lib/.current.new
+ mv -T $lib/.current.new $lib/current
+ systemctl --user daemon-reload
+ systemctl --user restart airspace.service"
install_plan="$build_step
$import_step
$unit_step
$holder_step
$link_steps"
enable_step="+ systemctl --user enable airspace.service"

run_script install.sh --dry-run
expect_eq "install --dry-run exits 0" 0 "$status"
expect_eq "install --dry-run prints the plan and no enable step" "$install_plan" "$out"
expect_untouched "install --dry-run"

run_script install.sh --dry-run --enable
expect_eq "install --dry-run --enable exits 0" 0 "$status"
expect_eq "install --dry-run --enable ends with the enable step" "$install_plan
$enable_step" "$out"
expect_untouched "install --dry-run --enable"

run_script install.sh --enable --dry-run
expect_eq "install --enable --dry-run matches the other flag order" "$install_plan
$enable_step" "$out"
expect_untouched "install --enable --dry-run"

touch "$work/units/airspace-jobs.service"
run_script install.sh --dry-run
expect_eq "install leaves an installed holder unit alone" "$build_step
$import_step
$unit_step
$link_steps" "$out"
rm -f -- "$work/units/airspace-jobs.service"

unstarted_plan="$build_step
$import_step
$unit_step
$holder_step
${link_steps%$'\n'+ systemctl --user daemon-reload*}"
run_script install.sh --dry-run --no-start
expect_eq "install --dry-run --no-start exits 0" 0 "$status"
expect_eq "install --dry-run --no-start plans no systemctl call and claims no install" \
  "$unstarted_plan" "$out"
expect_untouched "install --dry-run --no-start"

for flags in "--enable --no-start" "--no-start --enable" "--enable --no-start --help"; do
  # shellcheck disable=SC2086
  run_script install.sh $flags
  expect_eq "install $flags exits 64" 64 "$status"
  expect_eq "install $flags prints no plan" "" "$out"
  expect_eq "install $flags says why" "install.sh: --enable and --no-start exclude each other" \
    "$(head -n 1 "$work/err")"
  expect_untouched "install $flags"
done

for bad in "--bogus" "--bundle"; do
  run_script install.sh --dry-run "$bad"
  expect_eq "install rejects '$bad' with 64" 64 "$status"
  expect_eq "install prints no plan for '$bad'" "" "$out"
  expect_untouched "install $bad"
done

state_env=(AIRSPACE_UNIT='../x.service')
for script_name in install.sh uninstall.sh; do
  run_script "$script_name" --dry-run
  expect_eq "$script_name rejects a unit name with a path with 64" 64 "$status"
  expect_eq "$script_name prints no plan for it" "" "$out"
  expect_untouched "$script_name with a bad unit name"
done
state_env=()

run_script install.sh --dry-run --bundle "$work/no-such-bundle"
expect_eq "install rejects a missing bundle folder with 64" 64 "$status"
expect_eq "install prints no plan for a missing bundle" "" "$out"
expect_untouched "install with a missing bundle"

# Real installs from a stand-in bundle, on a PATH that holds no cargo.
# Its aspc copies the bundle into the layout, and answers or not as the daemon would.
make_bundle() {
  mkdir -p "$1/bin" "$1/units"
  stub "$1/bin/aspc" 'case "$1" in
  import)
    [ -z "$STUB_IMPORT_STATUS" ] || exit "$STUB_IMPORT_STATUS"
    mkdir -p "$AIRSPACE_LIB_DIR"
    cp -r "$2" "$AIRSPACE_LIB_DIR/COMMIT"
    [ -z "$STUB_FOREIGN" ] || { mkdir -p "${STUB_FOREIGN%/*}" && echo foreign >"$STUB_FOREIGN"; }
    echo COMMIT ;;
  *)
    echo "aspc $*" >>"$STUB_CALLS"
    exit "$STUB_DAEMON_STATUS" ;;
esac'
  stub "$1/bin/airspaced" ':'
  cp "$pkg/airspace.service" "$pkg/airspace-jobs.service" "$1/units/"
}

# A fresh machine under $work/case; `stub_env` shapes what the stand-ins do.
new_machine() {
  machine=$(mktemp -d "$work/case.XXXXXX")
  make_bundle "$machine/bundle"
  stub_env=()
}
install_on_machine() {
  status=0
  env -i "${stub_env[@]}" HOME="$machine/home" PREFIX="$machine/prefix" \
    SYSTEMD_USER_DIR="$machine/units" AIRSPACE_LIB_DIR="$machine/lib" \
    STUB_CALLS="$machine/calls" STUB_FAIL="${stub_fail:-nothing-fails}" \
    STUB_DAEMON_STATUS="${stub_daemon:-0}" PATH="${machine_path:-$tools}" \
    "$tools/bash" "${script:-$pkg/install.sh}" "$@" >"$work/out" 2>"$work/err" || status=$?
  out=$(<"$work/out")
}
links_of() {
  local path
  for path in "$machine/prefix/bin/aspc" "$machine/prefix/bin/airspaced" "$machine/lib/current"; do
    if [ -L "$path" ]; then
      echo "${path#"$machine"/} -> $(readlink "$path")"
    elif [ -e "$path" ]; then
      echo "${path#"$machine"/} is a file"
    fi
  done
}
calls() {
  if [ -e "$machine/calls" ]; then cat "$machine/calls"; fi
}
all_links() {
  echo "prefix/bin/aspc -> $machine/lib/current/bin/aspc
prefix/bin/airspaced -> $machine/lib/current/bin/airspaced
lib/current -> COMMIT"
}
started="systemctl --user daemon-reload
systemctl --user restart airspace.service
aspc --no-local queue"

new_machine
install_on_machine --bundle "$machine/bundle"
expect_eq "a first install exits 0" 0 "$status"
expect_eq "a first install links the new version" "$(all_links)" "$(links_of)"
expect_eq "a first install starts the daemon it linked and enables nothing" "$started" "$(calls)"
for unit in airspace.service airspace-jobs.service; do
  expect_eq "a first install writes $unit" "$(<"$pkg/$unit")" "$(<"$machine/units/$unit")"
done

not_started() {
  echo "airspace is installed and not started; to start it, run: systemctl --user daemon-reload && systemctl --user enable --now $1"
}
for unit in airspace.service trial.service; do
  new_machine
  stub_env=(AIRSPACE_UNIT="$unit")
  stub_daemon=69 install_on_machine --no-start --bundle "$machine/bundle"
  expect_eq "--no-start ($unit) exits 0" 0 "$status"
  expect_eq "--no-start ($unit) keeps every link" "$(all_links)" "$(links_of)"
  expect_eq "--no-start ($unit) calls neither systemctl nor the daemon" "" "$(calls)"
  expect_eq "--no-start ($unit) says how to start it" "$(not_started "$unit")" \
    "$(tail -n 1 <<<"$out")"
  for file in "prefix/bin/aspc" "prefix/bin/airspaced"; do
    [ -x "$machine/$file" ] || fail "--no-start ($unit): $file leads nowhere"
  done
  for file in "units/$unit" "units/${unit%.service}-jobs.service"; do
    [ -f "$machine/$file" ] || fail "--no-start ($unit): $file is not installed"
  done
done

new_machine
install_on_machine --enable --bundle "$machine/bundle"
expect_eq "--enable also starts it at login" "$started
systemctl --user enable airspace.service" "$(calls)"

new_machine
stub_daemon=69 install_on_machine --enable --bundle "$machine/bundle"
expect_eq "a daemon that never answers exits 1" 1 "$status"
expect_eq "a daemon that never answers leaves no link" "" "$(links_of)"
expect_eq "a daemon that never answers is asked for 30 seconds, then stopped" \
  "150 systemctl --user stop airspace.service" \
  "$(grep -c '^aspc --no-local queue$' "$machine/calls") $(tail -n 1 "$machine/calls")"
grep -qF "the links were removed" "$work/err" || fail "the removal of the links is not reported"

for failing in "restart airspace.service" "daemon-reload"; do
  new_machine
  stub_fail=$failing install_on_machine --bundle "$machine/bundle"
  expect_eq "a failed $failing exits 1" 1 "$status"
  expect_eq "a failed $failing leaves no link" "" "$(links_of)"
done

new_machine
stub "$machine/mv" 'case "$3" in */lib/current) exit 1 ;; esac
exec /usr/bin/mv "$@"'
machine_path=$machine:$tools install_on_machine --bundle "$machine/bundle"
expect_eq "a failed link change exits 1" 1 "$status"
expect_eq "a failed link change takes back the earlier links" "" "$(links_of)"

new_machine
stub "$machine/mv" 'case "$3" in */lib/current) exit 1 ;; esac
exec /usr/bin/mv "$@"'
machine_path=$machine:$tools install_on_machine --no-start --bundle "$machine/bundle"
expect_eq "--no-start with a failed link change exits 1" 1 "$status"
expect_eq "--no-start with a failed link change leaves no link" "" "$(links_of)"
expect_eq "--no-start with a failed link change calls no systemctl" "" "$(calls)"
grep -qF "did not start" "$work/err" && fail "--no-start blames a daemon it never started"

new_machine
mkdir -p "$machine/prefix/bin" "$machine/lib"
ln -s "$machine/lib/current/bin/aspc" "$machine/prefix/bin/aspc"
ln -s OLDER "$machine/lib/.current.new"
install_on_machine --bundle "$machine/bundle"
expect_eq "an install interrupted between links is finished" 0 "$status"
expect_eq "the finished install has every link" "$(all_links)" "$(links_of)"

# Another program's unit: refused, left byte for byte, and nothing linked, stopped or started.
expect_refused() {
  local name=$1 file=$machine/units/airspace.service
  expect_eq "$name: exits 1" 1 "$status"
  expect_eq "$name: links nothing and calls no systemctl" "" "$(links_of)$(calls)"
  [ ! -e "$machine/units/airspace-jobs.service" ] || fail "$name: wrote the holder unit"
  expect_eq "$name: says why" \
    "install.sh: $file is not from this release. Version COMMIT was imported, but the file was not changed and nothing was linked or started. If it belongs to another program, leave it alone." \
    "$(<"$work/err")"
}
foreign_sum=$(echo foreign | sha256sum)

new_machine
stub_env=(STUB_FOREIGN="$machine/units/airspace.service")
install_on_machine --bundle "$machine/bundle"
expect_refused "a unit written during the import"
expect_eq "a unit written during the import is kept" "$foreign_sum" \
  "$(sha256sum <"$machine/units/airspace.service")"

new_machine
mkdir "$machine/units"
echo foreign >"$machine/units/airspace.service"
install_on_machine --bundle "$machine/bundle"
expect_refused "a foreign unit"
expect_eq "a foreign unit is kept" "$foreign_sum" "$(sha256sum <"$machine/units/airspace.service")"

for target in absent other; do
  new_machine
  mkdir "$machine/units"
  [ "$target" = absent ] || echo foreign >"$machine/other"
  ln -s "$machine/$target" "$machine/units/airspace.service"
  install_on_machine --bundle "$machine/bundle"
  expect_refused "a link to an $target file"
  expect_eq "a link to an $target file is kept" "$machine/$target" \
    "$(readlink "$machine/units/airspace.service")"
  [ "$target" = other ] || [ ! -e "$machine/$target" ] || fail "wrote through a dangling link"
done

for unit in airspace.service trial.service; do
  new_machine
  stub_env=(AIRSPACE_UNIT="$unit")
  stub_daemon=69 install_on_machine --bundle "$machine/bundle"
  expect_eq "an interrupted first install ($unit) leaves its unit" "1 yes" \
    "$status $([ -f "$machine/units/$unit" ] && echo yes)"
  install_on_machine --bundle "$machine/bundle"
  expect_eq "a rerun over an identical $unit exits 0" 0 "$status"
  expect_eq "a rerun over an identical $unit links the version" "$(all_links)" "$(links_of)"
done

new_machine
mkdir "$machine/no-systemctl"
for tool in "$tools"/*; do
  [ "${tool##*/}" = systemctl ] || cp -P "$tool" "$machine/no-systemctl/"
done
machine_path=$machine/no-systemctl install_on_machine --bundle "$machine/bundle"
expect_eq "a missing systemctl exits 1" 1 "$status"
expect_eq "a missing systemctl links nothing" "" "$(links_of)"
grep -qF "systemctl is missing" "$work/err" || fail "a missing systemctl is not named"
machine_path=$machine/no-systemctl install_on_machine --no-start --bundle "$machine/bundle"
expect_eq "--no-start needs no systemctl" 0 "$status"
expect_eq "--no-start without systemctl links the version" "$(all_links)" "$(links_of)"

new_machine
stub_env=(STUB_IMPORT_STATUS=65)
install_on_machine --bundle "$machine/bundle"
expect_eq "a refused import keeps its exit code" 65 "$status"
expect_eq "a refused import links and starts nothing" "" "$(links_of)$(calls)"

for existing in plain-aspc plain-daemon foreign-link current-link; do
  new_machine
  mkdir -p "$machine/prefix/bin" "$machine/lib/OLDER"
  case $existing in
    plain-aspc) echo old >"$machine/prefix/bin/aspc" ;;
    plain-daemon) echo old >"$machine/prefix/bin/airspaced" ;;
    foreign-link) ln -s /opt/airspace/aspc "$machine/prefix/bin/aspc" ;;
    current-link) ln -s OLDER "$machine/lib/current" ;;
  esac
  before=$(links_of)
  install_on_machine --enable --bundle "$machine/bundle"
  expect_eq "$existing: exits 0" 0 "$status"
  client=$machine/lib/COMMIT/bin/aspc
  [ "$existing" != current-link ] || client=aspc
  expect_eq "$existing: ends with the no-CI hint and upgrade command" \
    "no CI on this machine? add --no-ci-fence
imported COMMIT; to switch to it, run: $client upgrade --when-safe" \
    "$(tail -n 2 <<<"$out")"
  expect_eq "$existing: changes no link" "$before" "$(links_of)"
  expect_eq "$existing: starts and enables nothing" "" "$(calls)"
  [ ! -e "$machine/units" ] || fail "$existing: wrote a unit"
  grep -qF -- "--enable is ignored" "$work/err" || fail "$existing: --enable is dropped silently"
  install_on_machine --bundle "$machine/bundle"
  plain="$status $out $(<"$work/err")"
  install_on_machine --no-start --bundle "$machine/bundle"
  expect_eq "$existing: --no-start changes nothing about it" "$plain" "$status $out $(<"$work/err")"
  expect_eq "$existing: --no-start changes no link" "$before" "$(links_of)"
  expect_eq "$existing: --no-start calls nothing" "" "$(calls)"
done

new_machine
stub_env=(AIRSPACE_UNIT=trial.service)
install_on_machine --bundle "$machine/bundle"
expect_eq "a renamed unit pulls in its own holder" "Wants=trial-jobs.service
After=trial-jobs.service" "$(grep trial "$machine/units/trial.service")"
[ -e "$machine/units/trial-jobs.service" ] || fail "the renamed holder is not installed"
grep -qF "restart trial.service" "$machine/calls" || fail "the renamed unit is not started"

# Without --bundle the script builds one, imports it and removes the copy it built.
new_machine
mkdir -p "$machine/checkout/packaging"
cp "$pkg/install.sh" "$machine/checkout/packaging/"
printf '%s\n' "$(declare -f stub make_bundle)" "pkg=$pkg" 'make_bundle "$1"' \
  >"$machine/checkout/packaging/bundle.sh"
ln -s "$(command -v chmod)" "$machine/chmod"
mkdir "$machine/tmp"
stub_env=(TMPDIR="$machine/tmp")
machine_path=$tools:$machine script=$machine/checkout/packaging/install.sh install_on_machine
expect_eq "a build and install exits 0" 0 "$status"
expect_eq "a build and install links the new version" "$(all_links)" "$(links_of)"
expect_eq "the built bundle's files are removed" "" "$(find "$machine/tmp" -type f)"

new_machine
mkdir -p "$machine/lib/COMMIT"
cp "$pkg/install.sh" "$machine/lib/COMMIT/"
script=$machine/lib/COMMIT/install.sh install_on_machine
expect_eq "building without a checkout is refused with 64" 64 "$status"
grep -qF -- "--bundle DIR" "$work/err" || fail "the refusal does not name --bundle"

uninstall_plan="+ systemctl --user stop airspace.service
+ systemctl --user disable --no-reload airspace.service
+ systemctl --user reset-failed airspace.service
+ systemctl --user clean --what=fdstore airspace.service
+ rm -f -- $work/home/.local/state/airspace/daemon.json
+ rm -f -- $work/prefix/bin/aspc $work/prefix/bin/airspaced $work/units/airspace.service
+ systemctl --user daemon-reload"

mkdir -p "$work/prefix/bin"
touch "$work/prefix/bin/aspc" "$work/prefix/bin/airspaced" "$work/units/airspace.service"
run_script uninstall.sh --dry-run
expect_eq "uninstall --dry-run exits 0" 0 "$status"
expect_eq "uninstall --dry-run prints the plan" "$uninstall_plan
If you connected agents: claude plugin uninstall airspace@airspace; codex mcp remove airspace; remove airspace from ~/.cursor/mcp.json" "$out"
for installed in prefix/bin/aspc prefix/bin/airspaced units/airspace.service; do
  [ -e "$work/$installed" ] || fail "uninstall --dry-run removed $installed"
done
if [ -e "$work/calls" ]; then
  fail "uninstall --dry-run called a real tool: $(<"$work/calls")"
fi

run_script uninstall.sh --bogus
expect_eq "uninstall rejects an unknown flag with 64" 64 "$status"
expect_eq "uninstall prints no plan for an unknown flag" "" "$out"
[ -e "$work/prefix/bin/aspc" ] || fail "uninstall --bogus removed a file"

# Each rung of the state folder rule, with the real removal against the stubbed systemctl.
pointer=$work/home/.config/airspace/state-dir
mkdir -p "$work/home/.config/airspace" "$work/xdg-config/airspace" \
  "$work/home/.local/state/airspace" "$work/xdg-state/airspace" "$work/named" "$work/from-env"
printf '%s\n' "$work/named" >"$work/xdg-config/airspace/state-dir"

removes_owner() {
  local name=$1 folder=$2
  touch "$folder/daemon.json" "$folder/ledger.jsonl"
  run_script uninstall.sh
  expect_eq "uninstall exits 0 ($name)" 0 "$status"
  [ ! -e "$folder/daemon.json" ] || fail "uninstall left the owner file ($name)"
  [ -e "$folder/ledger.jsonl" ] || fail "uninstall removed the ledger ($name)"
  case $out in
    "+ systemctl --user stop airspace.service"*"-- $folder/daemon.json"*) ;;
    *) fail "uninstall did not remove the owner file after the stop ($name): $out" ;;
  esac
}

removes_owner "default" "$work/home/.local/state/airspace"
state_env=("XDG_STATE_HOME=$work/xdg-state")
removes_owner "XDG_STATE_HOME" "$work/xdg-state/airspace"
state_env=("XDG_CONFIG_HOME=$work/xdg-config" "XDG_STATE_HOME=$work/xdg-state")
removes_owner "pointer file" "$work/named"
state_env+=("AIRSPACE_STATE_DIR=$work/from-env")
removes_owner "AIRSPACE_STATE_DIR" "$work/from-env"
state_env=()

for bad in '' 'relative\n' '/srv/a\n/srv/b\n' '/srv/a\n\n'; do
  # shellcheck disable=SC2059
  printf "$bad" >"$pointer"
  touch "$work/prefix/bin/aspc" "$work/home/.local/state/airspace/daemon.json"
  : >"$work/calls"
  run_script uninstall.sh
  expect_eq "uninstall exits 65 for the pointer '$bad'" 65 "$status"
  grep -qF -- "$pointer" "$work/err" || fail "uninstall does not name the pointer file for '$bad'"
  [ -e "$work/home/.local/state/airspace/daemon.json" ] || fail "uninstall used the default for '$bad'"
  [ -e "$work/prefix/bin/aspc" ] || fail "uninstall removed a binary for '$bad'"
  [ ! -s "$work/calls" ] || fail "uninstall called a real tool for '$bad'"
done

commit=0123456789abcdef0123456789abcdef01234567
versions=$work/home/.local/lib/airspace
lay_out() {
  local name
  for name in "$commit" "$commit-dirty" legacy-0123abcd not-a-version; do
    mkdir -p "$versions/$name/bin" "$versions/$name/units" "$versions/$name/saved/trial.service.d"
    touch "$versions/$name"/{MANIFEST.json,install.sh,uninstall.sh,bin/aspc,bin/airspaced} \
      "$versions/$name"/units/{airspace.service,airspace-jobs.service} \
      "$versions/$name"/saved/{machine.toml,trial.service,trial.service.d/10.conf}
  done
  ln -sfn "$commit" "$versions/current"
  ln -sfn legacy-0123abcd "$versions/previous"
  touch "$work/units/trial.service" "$work/units/trial-jobs.service"
}
state_env=(AIRSPACE_UNIT=trial.service)
rm -f -- "$work/home/.config/airspace/state-dir" "$work/calls"

lay_out
run_script uninstall.sh --dry-run
expect_eq "a dry run of the layout exits 0" 0 "$status"
expect_eq "a dry run removes no version file" 40 "$(find "$versions" -type f | wc -l)"
[ -L "$versions/current" ] || fail "a dry run removed a link"

# A shim of a job that outlived the daemon still runs from its version.
# A copy of bash, as a multi-call coreutils binary exits under another name. It waits on a FIFO so
# that it stays one process with no child.
cp "$BASH" "$versions/$commit-dirty/bin/aspc"
chmod +x "$versions/$commit-dirty/bin/aspc"
mkfifo "$work/shim.fifo"
"$versions/$commit-dirty/bin/aspc" -c 'read -rt 30 _ <>"$0"' "$work/shim.fifo" &
shim=$!
kill -0 "$shim" || fail "the stand-in shim did not start"
run_script uninstall.sh
expect_eq "uninstall of the layout exits 0" 0 "$status"
expect_eq "uninstall keeps a version that runs and a folder that is not a version" \
  "20" "$(find "$versions" -type f | wc -l)"
expect_eq "only the version that runs and the other folder keep files" \
  "$versions/$commit-dirty
$versions/not-a-version" \
  "$(find "$versions" -type f | sed -E "s|($versions/[^/]+)/.*|\1|" | sort -u)"
grep -qF "keeping $versions/$commit-dirty" "$work/err" || fail "the kept version is not reported"
expect_eq "uninstall removes current and previous" "" "$(find "$versions" -type l)"
[ ! -e "$work/units/trial.service" ] || fail "uninstall left the service unit"
[ ! -e "$work/units/trial-jobs.service" ] || fail "uninstall left the holder unit"
grep -qF "systemctl --user stop trial.service" "$work/calls" || fail "uninstall stopped another unit"
kill "$shim"
wait "$shim" 2>/dev/null || true
state_env=()

# A machine with a holder, a systemctl that keeps unit state and a stand-in cgroup tree. The
# group names climb out of /sys/fs/cgroup, so the script reads and writes files under $fake.
holder_machine() {
  new_machine
  fake=$machine/fake
  holder_group=$fake/cg/airspace-jobs.service
  service_group=$fake/cg/airspace.service
  dropin=$machine/run/systemd/user/airspace-jobs.service.d/50-uninstall.conf
  mkdir -p "$holder_group/jobs" "$service_group" "$machine/units" "$machine/prefix/bin" \
    "$machine/home/.config/airspace" "$machine/state"
  echo "/../../..$holder_group" >"$fake/group.airspace-jobs.service"
  echo "/../../..$service_group" >"$fake/group.airspace.service"
  echo "populated 1" >"$holder_group/cgroup.events"
  echo "populated 0" >"$holder_group/jobs/cgroup.events"
  echo "populated 0" >"$service_group/cgroup.events"
  touch "$fake/active.airspace.service" "$fake/active.airspace-jobs.service" \
    "$machine/units/airspace.service" "$machine/units/airspace-jobs.service" \
    "$machine/prefix/bin/aspc" "$machine/prefix/bin/airspaced" \
    "$machine/state/daemon.json" "$machine/state/ledger.jsonl"
  echo "$machine/state" >"$machine/home/.config/airspace/state-dir"
  stub "$machine/prefix/bin/aspc" 'echo "aspc $*" >>"$STUB_CALLS"
[ ! -e "$FAKE/no-answer" ] || exit 69
[ ! -e "$FAKE/queue" ] || cat "$FAKE/queue"'
  stub "$machine/systemctl" 'echo "systemctl $*" >>"$STUB_CALLS"
[ "$1" = --user ] || exit 64
verb=$2
for unit; do :; done
case $verb in
  show)
    case "$*" in
      *NFileDescriptorStore*) [ ! -e "$FAKE/stored" ] || cat "$FAKE/stored" ;;
      *) cat "$FAKE/group.$unit" ;;
    esac ;;
  reset-failed) rm -f "$FAKE/failed.$unit" ;;
  clean)
    [ ! -e "$FAKE/active.$unit" ] && [ ! -e "$FAKE/failed.$unit" ] || exit 1
    [ ! -e "$SYSTEMD_USER_DIR/airspace.service" ] || echo present >"$FAKE/unit-at-clean" ;;
  is-active) [ -e "$FAKE/active.$unit" ] ;;
  start) : >"$FAKE/active.$unit" ;;
  disable) ;;
  daemon-reload) cat "$XDG_RUNTIME_DIR"/systemd/user/airspace-jobs.service.d/*.conf >"$FAKE/at-reload" ;;
  stop)
    [ ! -e "$FAKE/refuses.$unit" ] || exit 1
    rm -f "$FAKE/active.$unit"
    if [ "$unit" = airspace-jobs.service ]; then
      [ -e "$SYSTEMD_USER_DIR/$unit" ] && echo present >"$FAKE/unit-at-stop"
      [ -e "$FAKE/leftover" ] || echo "populated 0" >"$FAKE/cg/$unit/cgroup.events"
    fi ;;
  *) exit 64 ;;
esac'
  # Time passing is what lets a killed group empty, unless a case says it never does.
  stub "$machine/sleep" 'jobs=$FAKE/cg/airspace-jobs.service/jobs
if [ ! -e "$FAKE/unkillable" ] && [ -e "$jobs/cgroup.kill" ]; then
  echo "populated 0" >"$jobs/cgroup.events"
fi
if [ ! -e "$FAKE/unkillable" ] && [ -e "$FAKE/cg/airspace.service/cgroup.kill" ]; then
  echo "populated 0" >"$FAKE/cg/airspace.service/cgroup.events"
fi'
}
extra_env=()
uninstall_on_machine() {
  stub_env=(FAKE="$fake" XDG_RUNTIME_DIR="$machine/run" "${extra_env[@]}")
  script=$pkg/uninstall.sh machine_path=$machine:$tools install_on_machine "$@"
}
kept() {
  local file
  for file in units/airspace.service units/airspace-jobs.service prefix/bin/aspc \
    prefix/bin/airspaced home/.config/airspace/state-dir state/daemon.json state/ledger.jsonl; do
    [ -e "$machine/$file" ] || fail "$1: removed $file"
  done
}
show_calls="systemctl --user show -p ControlGroup --value airspace-jobs.service
systemctl --user show -p ControlGroup --value airspace.service
systemctl --user show -p ControlGroup --value airspace-jobs.service
systemctl --user is-active --quiet airspace.service
aspc --no-local queue --json
systemctl --user stop airspace.service
systemctl --user is-active --quiet airspace.service"
holder_calls="systemctl --user disable --no-reload airspace.service
systemctl --user daemon-reload
systemctl --user stop airspace-jobs.service
systemctl --user is-active --quiet airspace-jobs.service
systemctl --user reset-failed airspace.service
systemctl --user clean --what=fdstore airspace.service
loginctl $linger_query"
announcement="uninstall.sh: reloading the user manager once, which acts on every service of this account, so that airspace-jobs.service can be stopped"

expect_uninstalled() {
  local name=$1 file
  expect_eq "$name: exits 0" 0 "$status"
  for file in units/airspace.service units/airspace-jobs.service prefix/bin/aspc \
    prefix/bin/airspaced home/.config/airspace/state-dir state/daemon.json; do
    [ ! -e "$machine/$file" ] || fail "$name: left $file"
  done
  [ -e "$machine/state/ledger.jsonl" ] || fail "$name: removed the state"
  [ ! -e "$dropin" ] || fail "$name: left the drop-in"
  expect_eq "$name: the drop-in was in place at the reload" "[Unit]
RefuseManualStop=no" "$(cat "$fake/at-reload")"
  expect_eq "$name: the holder unit file was there when it stopped" present "$(cat "$fake/unit-at-stop")"
  expect_eq "$name: the store is cleaned while the unit file is there" present \
    "$(cat "$fake/unit-at-clean")"
  case $out in
    *"$announcement"*"+ systemctl --user daemon-reload"*) ;;
    *) fail "$name: the reload is not announced before it happens: $out" ;;
  esac
}

holder_machine
uninstall_on_machine
expect_uninstalled "an idle uninstall"
expect_eq "an idle uninstall reloads once, between the service stop and the holder stop" \
  "$show_calls
$holder_calls" "$(calls)"

agents_line="If you connected agents: claude plugin uninstall airspace@airspace; codex mcp remove airspace; remove airspace from ~/.cursor/mcp.json"
linger_line="Lingering stays on; if nothing else needs it: loginctl disable-linger"

holder_machine
uninstall_on_machine --dry-run
expect_eq "a dry run with a holder exits 0" 0 "$status"
expect_eq "a dry run with a holder prints the whole plan" "+ systemctl --user stop airspace.service
+ systemctl --user disable --no-reload airspace.service
$announcement
+ mkdir -p ${dropin%/*}
+ write RefuseManualStop=no to $dropin
+ systemctl --user daemon-reload
+ systemctl --user stop airspace-jobs.service
+ rm -f -- $dropin
+ systemctl --user reset-failed airspace.service
+ systemctl --user clean --what=fdstore airspace.service
+ rm -f -- $machine/state/daemon.json
+ rm -f -- $machine/prefix/bin/aspc $machine/prefix/bin/airspaced $machine/units/airspace.service $machine/units/airspace-jobs.service
+ rm -f -- $machine/home/.config/airspace/state-dir
uninstall.sh: the state is kept in $machine/state
$agents_line" "$out"
expect_eq "a dry run with a holder calls nothing" "" "$(calls)"
[ ! -e "$machine/run" ] || fail "a dry run wrote a drop-in"
kept "a dry run with a holder"

for where in "$holder_group/jobs" "$service_group"; do
  where=${where##*/}
  holder_machine
  group=$service_group
  [ "$where" != jobs ] || group=$holder_group/jobs
  echo "populated 1" >"$group/cgroup.events"
  uninstall_on_machine
  expect_eq "jobs in $where: refused with 75" 75 "$status"
  grep -qF -- "--stop-jobs" "$work/err" || fail "jobs in $where: the refusal does not name --stop-jobs"
  expect_eq "jobs in $where: the service is started again and nothing else happens" "$show_calls
systemctl --user start airspace.service" "$(calls)"
  [ ! -e "$group/cgroup.kill" ] || fail "jobs in $where: killed without --stop-jobs"
  [ ! -e "$machine/run" ] || fail "jobs in $where: wrote a drop-in"
  kept "jobs in $where"

  holder_machine
  group=$service_group
  [ "$where" != jobs ] || group=$holder_group/jobs
  echo "populated 1" >"$group/cgroup.events"
  uninstall_on_machine --stop-jobs
  expect_uninstalled "--stop-jobs with jobs in $where"
  expect_eq "--stop-jobs kills the group $where" 1 "$(cat "$group/cgroup.kill")"
done

holder_machine
echo "populated 1" >"$holder_group/jobs/cgroup.events"
touch "$fake/unkillable"
uninstall_on_machine --stop-jobs
expect_eq "jobs that will not die: exits 1" 1 "$status"
expect_eq "jobs that will not die: neither reload nor holder stop" "$show_calls" "$(calls)"
kept "jobs that will not die"

holder_machine
touch "$fake/leftover"
uninstall_on_machine
expect_eq "a process left in the holder: exits 1" 1 "$status"
grep -qF "processes are left in airspace-jobs.service" "$work/err" ||
  fail "a process left in the holder is not reported"
[ ! -e "$dropin" ] || fail "a process left in the holder: left the drop-in"
kept "a process left in the holder"

holder_machine
touch "$fake/refuses.airspace-jobs.service"
echo "populated 0" >"$holder_group/cgroup.events"
uninstall_on_machine
expect_eq "a holder that does not stop: exits 1" 1 "$status"
[ ! -e "$dropin" ] || fail "a holder that does not stop: left the drop-in"
kept "a holder that does not stop"

holder_machine
touch "$fake/refuses.airspace.service"
uninstall_on_machine --stop-jobs
expect_eq "a service that does not stop: exits 1" 1 "$status"
expect_eq "a service that does not stop: nothing after the stop" "$show_calls" "$(calls)"
[ ! -e "$service_group/cgroup.kill" ] || fail "a service that does not stop was killed"
kept "a service that does not stop"

queue_of_two='{"type":"queue","entries":[{"position":1,"id":"a"},{"position":2,"id":"b"}]}'
before_stop=${show_calls%$'\n'systemctl --user stop airspace.service*}

holder_machine
echo "$queue_of_two" >"$fake/queue"
uninstall_on_machine
expect_eq "queued work: refused with 75" 75 "$status"
grep -qF "drop 2 queued jobs" "$work/err" || fail "queued work: the refusal does not count it"
grep -qF -- "--stop-jobs" "$work/err" || fail "queued work: the refusal does not name --stop-jobs"
expect_eq "queued work: the daemon is not stopped" "$before_stop" "$(calls)"
expect_eq "queued work: a refusal says nothing is left" "" "$out"
kept "queued work"

holder_machine
echo "$queue_of_two" >"$fake/queue"
uninstall_on_machine --stop-jobs
expect_uninstalled "--stop-jobs with queued work"
grep -qF "dropping 2 queued jobs" "$work/err" || fail "--stop-jobs does not say what it drops"

# A daemon that is not there to answer leaves its queue in the store of the service manager.
for how in stopped failed silent; do
  holder_machine
  if [ "$how" = silent ]; then
    touch "$fake/no-answer"
  else
    mv "$fake/active.airspace.service" "$fake/was-active"
    [ "$how" != failed ] || touch "$fake/failed.airspace.service"
  fi
  echo 3 >"$fake/stored"
  uninstall_on_machine
  expect_eq "stored inputs, daemon $how: refused with 75" 75 "$status"
  grep -qF "drop 3 stored launch inputs" "$work/err" ||
    fail "stored inputs, daemon $how: the refusal does not count them"
  if grep -qF "user stop" "$machine/calls"; then
    fail "stored inputs, daemon $how: stopped a unit"
  fi
  kept "stored inputs, daemon $how"

  uninstall_on_machine --stop-jobs
  expect_uninstalled "--stop-jobs with stored inputs, daemon $how"
  grep -qF "dropping 3 stored launch inputs" "$work/err" ||
    fail "stored inputs, daemon $how: --stop-jobs does not say what it drops"
done

# Without an answer there is no telling whether jobs run, so a machine with a holder keeps it all.
holder_machine
rm -f -- "$fake"/group.*
uninstall_on_machine --stop-jobs
expect_eq "a manager that does not answer: exits 69" 69 "$status"
expect_eq "a manager that does not answer: only asked about the holder" \
  "systemctl --user show -p ControlGroup --value airspace-jobs.service" "$(calls)"
grep -qF "does not answer" "$work/err" || fail "a manager that does not answer is not reported"
kept "a manager that does not answer"

# What is printed after the last removal.
closing() {
  after=${out##*$'\n'+ }
  if [[ $after == *$'\n'* ]]; then
    printf '%s\n' "${after#*$'\n'}"
  fi
}

holder_machine
echo Linger=yes >"$fake/linger"
mkdir -p "$machine/home/.config/airspace"
touch "$machine/home/.config/airspace/machine.toml"
uninstall_on_machine
expect_eq "everything left: each is said" "uninstall.sh: the state is kept in $machine/state
uninstall.sh: the machine config is kept in $machine/home/.config/airspace/machine.toml
$linger_line
$agents_line" "$(closing)"
[ -e "$machine/home/.config/airspace/machine.toml" ] || fail "uninstall removed machine.toml"

for how in off failing missing; do
  holder_machine
  echo "$machine/no-state" >"$machine/home/.config/airspace/state-dir"
  case $how in
    off) echo Linger=no >"$fake/linger" ;;
    failing)
      echo Linger=yes >"$fake/linger"
      touch "$fake/linger-fails"
      ;;
    missing) mv "$tools/loginctl" "$work/loginctl.aside" ;;
  esac
  uninstall_on_machine
  expect_eq "nothing left, lingering $how: exits 0" 0 "$status"
  expect_eq "nothing left, lingering $how: only the agents line" "$agents_line" "$(closing)"
  [ "$how" != missing ] || mv "$work/loginctl.aside" "$tools/loginctl"
done

for variable in AIRSPACE_CONFIG XDG_CONFIG_HOME; do
  holder_machine
  config=$machine/elsewhere/airspace/machine.toml
  mkdir -p "${config%/*}"
  touch "$config"
  if [ "$variable" = AIRSPACE_CONFIG ]; then
    extra_env=(AIRSPACE_CONFIG="$config")
  else
    extra_env=(XDG_CONFIG_HOME="$machine/elsewhere")
    echo "$machine/state" >"$machine/elsewhere/airspace/state-dir"
  fi
  uninstall_on_machine
  extra_env=()
  expect_eq "machine.toml named by $variable" "uninstall.sh: the state is kept in $machine/state
uninstall.sh: the machine config is kept in $config
$agents_line" "$(closing)"
done

license_names=(LICENSE NOTICE OFL-Inter.txt OFL-JetBrainsMono.txt RUST-STD.html THIRD-PARTY.txt)
license_folder() {
  local name
  mkdir -p "$1"
  for name in "${license_names[@]}"; do
    touch "$1/$name"
  done
}
# Every file and link under the folder, so that a case states all that stays.
left_under() {
  (cd "$1" && find . ! -type d | LC_ALL=C sort)
}
every_file_in() {
  local folder name
  for folder; do
    for name in "${license_names[@]}"; do
      echo "./$folder/$name"
    done
  done
}

holder_machine
licenses=$machine/lib/licenses
for name in "$commit" "$commit-dirty" legacy-0123abcd not-a-version; do
  license_folder "$licenses/$name"
done
touch "$licenses/$commit/unknown"
license_folder "$machine/outside"
linked=1111111111111111111111111111111111111111
ln -s "$machine/outside" "$licenses/$linked"
ln -sf "$machine/outside/NOTICE" "$licenses/legacy-0123abcd/NOTICE"
before=$(left_under "$licenses")
uninstall_on_machine --dry-run
expect_eq "a dry run removes no license file" "$before" "$(left_under "$licenses")"
uninstall_on_machine
expect_eq "uninstall with licenses exits 0" 0 "$status"
expect_eq "uninstall removes the license files by name and nothing else" "./$commit/unknown
./$linked
./legacy-0123abcd/NOTICE
$(every_file_in not-a-version)" "$(left_under "$licenses")"
expect_eq "a linked license folder keeps its files" "$(every_file_in . | sed 's|^\./\./|./|')" \
  "$(left_under "$machine/outside")"
[ -d "$licenses/$commit-dirty" ] || fail "uninstall removed an emptied license folder"

holder_machine
license_folder "$machine/outside/$commit"
mkdir -p "$machine/lib"
ln -s "$machine/outside" "$machine/lib/licenses"
uninstall_on_machine
expect_eq "a linked licenses folder: exits 0" 0 "$status"
expect_eq "a linked licenses folder keeps its files" "$(every_file_in "$commit")" \
  "$(left_under "$machine/outside")"

service_unit="[Unit]
Description=airspace scheduler daemon
Wants=airspace-jobs.service
After=airspace-jobs.service

[Service]
Type=notify
ExecStart=%h/.local/bin/airspaced
KillMode=process
OOMPolicy=continue
Restart=on-failure
RuntimeDirectory=airspace
RuntimeDirectoryPreserve=yes
NotifyAccess=main
FileDescriptorStoreMax=2048
FileDescriptorStorePreserve=yes

[Install]
WantedBy=default.target"
holder_unit="[Unit]
Description=airspace job group (stopping this does not stop jobs)
RefuseManualStop=yes

[Service]
Type=exec
ExecStart=/usr/bin/sleep infinity
Delegate=yes
DelegateSubgroup=holder
KillMode=process
OOMPolicy=continue
Restart=no"
expect_eq "airspace.service has exactly the agreed lines" "$service_unit" "$(<"$pkg/airspace.service")"
expect_eq "airspace-jobs.service has exactly the agreed lines" "$holder_unit" \
  "$(<"$pkg/airspace-jobs.service")"

recursive_rm='(^|[^[:alnum:]_])rm[[:space:]]+(-[[:alpha:]]*[rR]|--recursive)|rmdir'
if grep -nE "$recursive_rm" "$pkg/install.sh" "$pkg/uninstall.sh"; then
  fail "a script removes directories"
fi

if command -v systemd-analyze >/dev/null 2>&1; then
  mkdir -p "$work/verify/.local/bin"
  printf '#!/bin/sh\nexit 0\n' >"$work/verify/.local/bin/airspaced"
  chmod +x "$work/verify/.local/bin/airspaced"
  for unit in airspace.service airspace-jobs.service; do
    sed "s|%h|$work/verify|" "$pkg/$unit" >"$work/verify/$unit"
  done
  # A CI runner has no user session, and systemd-analyze needs a runtime folder.
  mkdir -p "$work/verify/run"
  if ! verify_out=$(XDG_RUNTIME_DIR="$work/verify/run" systemd-analyze --user verify \
    "$work/verify/airspace.service" "$work/verify/airspace-jobs.service" 2>&1); then
    fail "systemd-analyze rejected a unit: $verify_out"
  fi
  if [ -n "$verify_out" ]; then
    fail "systemd-analyze warned about a unit: $verify_out"
  fi
fi

if [ "$failures" -ne 0 ]; then
  echo "$failures check(s) failed" >&2
  exit 1
fi
echo "install-dry-run: ok"
