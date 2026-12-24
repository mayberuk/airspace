#!/usr/bin/env bash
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

# Runs a script from packaging/ with every path confined to $work; sets $status and $out.
# state_env holds the state folder variables a case wants; the caller's own never leak in.
state_env=()
run_script() {
  local script=$1
  shift
  status=0
  env -u CARGO_TARGET_DIR -u AIRSPACE_STATE_DIR -u XDG_CONFIG_HOME -u XDG_STATE_HOME \
    "${state_env[@]}" HOME="$work/home" PREFIX="$work/prefix" SYSTEMD_USER_DIR="$work/units" \
    STUB_CALLS="$work/calls" PATH="$work/stubs:$PATH" \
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

install_head="+ cargo build --release --locked --manifest-path $root/Cargo.toml -p aspc -p airspaced
+ install -D -m 0755 $root/target/release/aspc $work/prefix/bin/aspc
+ install -D -m 0755 $root/target/release/airspaced $work/prefix/bin/airspaced
+ install -D -m 0644 $root/packaging/airspace.service $work/units/airspace.service"
holder_step="+ install -D -m 0644 $root/packaging/airspace-jobs.service $work/units/airspace-jobs.service"
reload_step="+ systemctl --user daemon-reload"
install_plan="$install_head
$holder_step
$reload_step"
enable_step="+ systemctl --user enable --now airspace.service"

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
expect_eq "install leaves an installed holder unit alone" "$install_head
$reload_step" "$out"
rm -f -- "$work/units/airspace-jobs.service"

run_script install.sh --bogus --dry-run
expect_eq "install rejects an unknown flag with 64" 64 "$status"
expect_eq "install prints no plan for an unknown flag" "" "$out"
expect_untouched "install --bogus"

uninstall_plan="+ systemctl --user stop airspace.service
+ systemctl --user disable airspace.service
+ rm -f -- $work/home/.local/state/airspace/daemon.json
+ rm -f -- $work/prefix/bin/aspc $work/prefix/bin/airspaced $work/units/airspace.service
+ systemctl --user daemon-reload"

mkdir -p "$work/prefix/bin"
touch "$work/prefix/bin/aspc" "$work/prefix/bin/airspaced" "$work/units/airspace.service"
run_script uninstall.sh --dry-run
expect_eq "uninstall --dry-run exits 0" 0 "$status"
expect_eq "uninstall --dry-run prints the plan" "$uninstall_plan" "$out"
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

service_unit="[Unit]
Description=airspace scheduler daemon
Wants=airspace-jobs.service
After=airspace-jobs.service

[Service]
Type=simple
ExecStart=%h/.local/bin/airspaced
KillMode=process
OOMPolicy=continue
Restart=on-failure
RuntimeDirectory=airspace
RuntimeDirectoryPreserve=yes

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
  if ! verify_out=$(systemd-analyze --user verify "$work/verify/airspace.service" \
    "$work/verify/airspace-jobs.service" 2>&1); then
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
