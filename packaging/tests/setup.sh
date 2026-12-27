#!/usr/bin/env bash
# The whole path with a real bundle and daemon: the generated install.sh, the MCP server, a second
# version and uninstall, all in temporary folders. Needs the debug binaries and bwrap.
set -euo pipefail

# Set here and not by the caller, so that no run can hang CI.
if [ "${1:-}" != --bounded ]; then
  exec timeout --kill-after=10 120 bash "${BASH_SOURCE[0]}" --bounded
fi

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
target=${CARGO_TARGET_DIR:-$root/target}
[[ $target == /* ]] || target=$root/$target
debug=$target/debug
for program in aspc airspaced; do
  [ -x "$debug/$program" ] || {
    echo "FAIL: build first: $debug/$program is missing" >&2
    exit 1
  }
done

real_home=$HOME
# Short, because a socket path holds 107 bytes.
t=$(mktemp -d /tmp/asp.XXXXXX)
unit=airspace-t$$.service
holder=airspace-t$$-jobs.service
stubs=$t/stubs
tools=$t/tools

cleanup() {
  local file
  for file in "$t/daemon.pid" "$t/other.pid"; do
    if [ -s "$file" ]; then
      kill "$(<"$file")" 2>/dev/null || true
    fi
  done
  rm -rf -- "$t"
}
trap cleanup EXIT
trap 'exit 143' HUP INT TERM

fail() {
  printf 'FAIL: %s\n' "$1" >&2
  local file
  for file in "$t/out" "$t/err" "$t/unexpected" "$t/daemon.log"; do
    if [ -s "$file" ]; then
      printf -- '--- %s\n' "${file##*/}" >&2
      tail -n 30 "$file" >&2
    fi
  done
  exit 1
}

expect() {
  [ "$2" = "$3" ] || fail "$1"$'\n'"expected: $2"$'\n'"found: $3"
}

# What this machine's own airspace consists of. Its state folder changes while it works, so only
# the owner file is searched for this test's folder.
real_places() {
  local path
  for path in .local/bin/aspc .local/bin/airspaced .local/lib/airspace .config/airspace \
    .config/systemd/user .cursor/mcp.json; do
    if [ -e "$real_home/$path" ] || [ -L "$real_home/$path" ]; then
      find "$real_home/$path" -printf '%p %y %s %T@ %l\n'
    fi
  done | LC_ALL=C sort
}
before=$(real_places)

mkdir -p "$stubs" "$tools" "$t/home" "$t/run" "$t/config" "$t/xdg" "$t/tmp" "$t/project"
chmod 700 "$t/run"
for tool in sh bash basename bwrap cat chmod cp cut dirname find git getconf grep gzip head id \
  install jq ln mkdir mktemp mv paste readlink realpath rm sed setsid sha256sum sleep sort stat \
  tar tr uname wc; do
  found=$(command -v "$tool") || fail "$tool is needed"
  ln -s "$found" "$tools/$tool"
done

# The daemon gets its own cgroup namespace, where it is in no service, so it never asks the host's
# systemd about one. That also leaves it with no delegated cgroup.
cat >"$stubs/systemctl" <<STUB
#!/bin/sh
t='$t'
unit='$unit'
holder='$holder'
STUB
cat >>"$stubs/systemctl" <<'STUB'
printf '%s\n' "$*" >>"$t/calls"
running() {
  [ -s "$t/daemon.pid" ] && kill -0 "$(cat "$t/daemon.pid")" 2>/dev/null
}
# Waits up to 10 seconds for the condition in "$@".
until_true() {
  n=0
  until "$@"; do
    n=$((n + 1))
    [ "$n" -lt 100 ] || exit 1
    sleep 0.1
  done
}
stopped() {
  ! running
}
start() {
  : >"$t/daemon.pid"
  setsid bwrap --dev-bind / / --unshare-cgroup -- \
    sh -c 'echo $$ >"$0"; exec "$1"' "$t/daemon.pid" "$t/prefix/bin/airspaced" \
    </dev/null >>"$t/daemon.log" 2>&1 &
  until_true test -s "$t/daemon.pid"
}
stop() {
  if running; then
    kill "$(cat "$t/daemon.pid")"
    until_true stopped
  fi
}
case "$*" in
  --version | '--user --version') echo 'systemd 255 (stub)' ;;
  # The user manager's group, under which setup looks for the controllers.
  '--user show -p ControlGroup --value') echo "/../../..$t/cgroup" ;;
  "--user show -p ControlGroup --value $unit" | "--user show -p ControlGroup --value $holder") ;;
  '--user show -p Environment' | "--user show -p Environment $unit") echo Environment= ;;
  "--user show -p NFileDescriptorStore --value $unit") echo 0 ;;
  '--user daemon-reload') ;;
  '--user show -p UnitPath --value') echo "$t/units" ;;
  "--user show -p Id --value -- $unit") echo "$unit" ;;
  "--user show -p LoadState --value -- $unit")
    if [ -e "$t/units/$unit" ]; then echo loaded; else echo not-found; fi
    ;;
  "--user show -p FragmentPath --value -- $unit")
    if [ -e "$t/units/$unit" ]; then echo "$t/units/$unit"; else echo; fi
    ;;
  "--user show -p ActiveState --value -- $unit")
    if running; then echo active; else echo inactive; fi
    ;;
  "--user restart $unit")
    stop
    start
    ;;
  "--user stop $unit") stop ;;
  "--user stop $holder") ;;
  "--user is-active --quiet $unit") running || exit 3 ;;
  "--user is-active --quiet $holder") exit 3 ;;
  "--user enable $unit")
    mkdir -p "$t/units/default.target.wants"
    ln -s "$t/units/$unit" "$t/units/default.target.wants/$unit"
    ;;
  "--user disable --no-reload $unit") rm -f "$t/units/default.target.wants/$unit" ;;
  "--user reset-failed $unit" | "--user clean --what=fdstore $unit") ;;
  'is-active systemd-oomd')
    echo inactive
    exit 3
    ;;
  *)
    echo "systemctl $*" >>"$t/unexpected"
    exit 99
    ;;
esac
STUB
mkdir "$t/cgroup"
echo 'cpu memory pids' >"$t/cgroup/cgroup.controllers"

cat >"$stubs/loginctl" <<STUB
#!/bin/sh
t='$t'
uid='$(id -u)'
STUB
cat >>"$stubs/loginctl" <<'STUB'
case "$*" in
  "show-user $uid --property=Linger") echo "Linger=$(cat "$t/linger")" ;;
  enable-linger | 'enable-linger --no-ask-password') echo yes >"$t/linger" ;;
  *)
    echo "loginctl $*" >>"$t/unexpected"
    exit 99
    ;;
esac
STUB
echo no >"$t/linger"

cat >"$stubs/curl" <<STUB
#!/usr/bin/env bash
t='$t'
STUB
cat >>"$stubs/curl" <<'STUB'
url=${14:-}
if [ "$#" -ne 14 ] || [ "${*:1:12}" != '-q --proto =https --proto-redir =https --tlsv1.2 -fL --retry 3 --user-agent  -o' ] ||
  [[ $url != https://github.com/mayberuk/airspace/releases/download/v*/airspace-*.tar.gz ]]; then
  echo "curl $*" >>"$t/unexpected"
  exit 99
fi
cp "$SERVE/${url##*/}" "${13}"
STUB

# Stands in for the release build of bundle.sh.
cat >"$stubs/cargo" <<STUB
#!/bin/sh
t='$t'
debug='$debug'
STUB
cat >>"$stubs/cargo" <<'STUB'
if [ "$*" != "build --release --locked --manifest-path $t/repo/Cargo.toml -p aspc -p airspaced" ]; then
  echo "cargo $*" >>"$t/unexpected"
  exit 99
fi
mkdir -p "$CARGO_TARGET_DIR/release"
cp "$debug/aspc" "$debug/airspaced" "$CARGO_TARGET_DIR/release/"
STUB
chmod +x "$stubs"/*

printf '[cpu]\nheadroom_threads = 0\n\n[dashboard]\nenabled = false\n\n[enforcement]\nconflicts = []\n' \
  >"$t/config/machine.toml"

# Everything under test starts from an empty environment, with every airspace folder temporary.
isolated() {
  env -i HOME="$t/home" TMPDIR="$t/tmp" AIRSPACE_STATE_DIR="$t/state" \
    AIRSPACE_SOCKET="$t/run/airspace.sock" AIRSPACE_CONFIG="$t/config/machine.toml" \
    AIRSPACE_LIB_DIR="$t/lib" AIRSPACE_UNIT="$unit" PREFIX="$t/prefix" SYSTEMD_USER_DIR="$t/units" \
    XDG_RUNTIME_DIR="$t/run" XDG_CONFIG_HOME="$t/xdg" PATH="$stubs:$tools" "$@"
}

# Runs a command in the project folder; the result is in $status, $t/out and $t/err.
run() {
  status=0
  (cd "$t/project" && isolated "$@") >"$t/out" 2>"$t/err" </dev/null || status=$?
}

repo=$t/repo
mkdir "$repo"
cp -r "$root/packaging" "$repo/packaging"
echo '[workspace]' >"$repo/Cargo.toml"
in_repo() {
  isolated git -C "$repo" -c user.name=t -c user.email=t@example.invalid "$@"
}
in_repo init --quiet
in_repo add -A
in_repo commit --quiet -m first

# Leaves install.sh, and the archive it downloads, in the folder $1.
release() {
  local out=$t/$1 version archive hash
  mkdir -p "$out/tree/licenses"
  isolated CARGO_TARGET_DIR="$t/target" bash "$repo/packaging/bundle.sh" "$out/tree/bundle" \
    >"$t/out" 2>"$t/err" || fail "bundle.sh failed for the $1 release"
  for name in LICENSE NOTICE THIRD-PARTY.txt; do
    echo "$name of the $1 release" >"$out/tree/licenses/$name"
  done
  version=$(jq -r .version "$out/tree/bundle/MANIFEST.json")
  archive=airspace-$version-$(uname -m)-unknown-linux-gnu.tar.gz
  tar -cf - -C "$out/tree" bundle licenses | gzip -1 >"$out/$archive"
  hash=$(sha256sum <"$out/$archive")
  printf '%s  airspace-%s-%s-unknown-linux-gnu.tar.gz\n' \
    "${hash%% *}" "$version" x86_64 "${hash%% *}" "$version" aarch64 >"$out/SHA256SUMS"
  isolated bash "$repo/packaging/make-bootstrap.sh" "$version" "$out/SHA256SUMS" "$out/install.sh"
}

# The one-line install: the generated script on the stdin of sh.
install_release() {
  status=0
  (cd "$t/project" && isolated SERVE="$t/$1" sh -s -- --yes <"$t/$1/install.sh") \
    >"$t/out" 2>"$t/err" || status=$?
}

release first
first=$(in_repo rev-parse HEAD)

# With no delegated cgroup, two checks of the real doctor fail, and setup then runs no first job.
no_cgroup='aspc: aspc doctor found a fault: cgroup-v2 (no delegated cgroup subtree), delegation (no delegated cgroup subtree)'
install_release first
expect 'the install ends at the two doctor checks that need a cgroup' 1 "$status"
grep -qxF "$no_cgroup" "$t/err" || fail 'the install does not name the failed checks'
expect 'the first version is current' "$first" "$(readlink "$t/lib/current")"
expect 'aspc is linked' "$t/lib/current/bin/aspc" "$(readlink "$t/prefix/bin/aspc")"
expect 'airspaced is linked' "$t/lib/current/bin/airspaced" "$(readlink "$t/prefix/bin/airspaced")"
[ -L "$t/units/default.target.wants/$unit" ] || fail 'the unit is not enabled'
expect 'lingering is turned on' yes "$(<"$t/linger")"
expect 'the license files are kept' 'LICENSE of the first release' "$(<"$t/lib/licenses/$first/LICENSE")"
daemon=$(<"$t/daemon.pid")
kill -0 "$daemon" || fail 'the daemon does not run'
aspc=$t/prefix/bin/aspc

run "$aspc" --json doctor
expect 'doctor exits 1' 1 "$status"
expect 'only the cgroup checks of doctor fail' 'cgroup-v2 delegation' \
  "$(jq -r '[.checks[] | select(.ok | not) | .name] | join(" ")' "$t/out")"

run "$aspc" run --label 'first job' -- /bin/echo 'airspace ran this job'
expect 'the first job succeeds' 0 "$status"
grep -qxF 'airspace ran this job' "$t/out" || fail 'the first job is not printed'

mcp_start() {
  coproc MCP { cd "$t/project" && isolated "$aspc" mcp "$@" 2>>"$t/err"; }
  # coproc sets this from its own name.
  # shellcheck disable=SC2153
  mcp_pid=$MCP_PID
  mcp_id=0
  mcp_call initialize '{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}'
  expect 'the MCP server introduces itself' airspace "$(jq -r .result.serverInfo.name <<<"$reply")"
  printf '{"jsonrpc":"2.0","method":"notifications/initialized"}\n' >&"${MCP[1]}"
}

# Leaves the answer to this request in $reply.
mcp_call() {
  mcp_id=$((mcp_id + 1))
  jq -cn --argjson id "$mcp_id" --arg method "$1" --argjson params "$2" \
    '{jsonrpc: "2.0", id: $id, method: $method, params: $params}' >&"${MCP[1]}"
  while IFS= read -r -t 40 reply <&"${MCP[0]}"; do
    if [ "$(jq -r .id <<<"$reply")" = "$mcp_id" ]; then
      return 0
    fi
  done
  fail "the MCP server did not answer $1"
}

mcp_tool() {
  mcp_call tools/call "$(jq -cn --arg name "$1" --argjson arguments "$2" '{name: $name, arguments: $arguments}')"
  expect "the $1 tool succeeds: $reply" false "$(jq -r '.result.isError // false' <<<"$reply")"
  content=$(jq -c .result.structuredContent <<<"$reply")
}

mcp_tools() {
  mcp_call tools/list '{}'
  jq -r '[.result.tools[].name] | join(" ")' <<<"$reply"
}

mcp_stop() {
  local in=${MCP[1]}
  exec {in}>&-
  wait "$mcp_pid" || fail 'the MCP server did not end cleanly'
}

mcp_start
listed=$(mcp_tools)
expect 'without --allow-submit nothing submits' 'status queue why result log' "$listed"
mcp_stop

mcp_start --allow-submit
listed=$(mcp_tools)
expect 'with --allow-submit the tools submit' 'status queue why result log run gate cancel' "$listed"
mcp_tool run '{"argv":["/bin/echo","said over mcp"]}'
job=$(jq -r .id <<<"$content")
mcp_tool result "$(jq -cn --arg id "$job" '{id: $id, wait_seconds: 30}')"
expect 'the job is waited for' "$job finished 0" \
  "$(jq -r '"\(.id) \(.state) \(.exit_code)"' <<<"$content")"
mcp_tool log "$(jq -cn --arg id "$job" '{id: $id}')"
expect "the job's log is read" 'said over mcp' "$(jq -r .text <<<"$content")"
mcp_stop

in_repo commit --quiet --allow-empty -m second
second=$(in_repo rev-parse HEAD)
release second

kept() {
  expect "$1: the first version stays current" "$first" "$(readlink "$t/lib/current")"
  expect "$1: aspc stays linked" "$t/lib/current/bin/aspc" "$(readlink "$t/prefix/bin/aspc")"
  expect "$1: the daemon is not restarted" "$daemon" "$(<"$t/daemon.pid")"
  kill -0 "$daemon" || fail "$1: the daemon does not run"
  expect "$1: no unit is stopped or started" '' \
    "$(grep -E -- '^--user (start|stop|restart|enable|disable) ' "$t/calls" || true)"
  grep -q 'is not switched to; once there is a program that pauses CI jobs' "$t/out" ||
    fail "$1: setup does not say that the switch waits"
}

# The run that imports the second version checks the install too, so it ends at doctor. The next
# one has only the switch left, and that waits.
: >"$t/calls"
install_release second
expect 'the import ends at the two doctor checks' 1 "$status"
grep -qxF "$no_cgroup" "$t/err" || fail 'the import does not name the failed checks'
[ -x "$t/lib/$second/bin/aspc" ] || fail 'the second version is not beside the first'
kept import

: >"$t/calls"
install_release second
expect 'a waiting switch exits 75' 75 "$status"
kept 'waiting switch'

config=$(<"$t/config/machine.toml")
# A daemon in a service leaves this behind; the one here runs in none, so the test makes it.
: >"$t/run/${unit%.service}-jobs.lock"
run bash "$t/lib/current/uninstall.sh"
expect 'uninstall exits 0' 0 "$status"
if kill -0 "$daemon" 2>/dev/null; then
  fail 'uninstall leaves the daemon running'
fi
: >"$t/daemon.pid"
expect 'uninstall leaves only machine.toml, the state folder and empty folders' \
  "$t/config/machine.toml" \
  "$(find "$t/home" "$t/lib" "$t/prefix" "$t/units" "$t/run" "$t/xdg" "$t/config" ! -type d)"
expect 'machine.toml is unchanged' "$config" "$(<"$t/config/machine.toml")"
[ -d "$t/state" ] || fail 'uninstall removed the state folder'

# A daemon that the uninstalled unit does not run keeps its socket.
# The child shell expands the script.
# shellcheck disable=SC2016
isolated bwrap --dev-bind / / --unshare-cgroup -- \
  sh -c 'echo $$ >"$0"; exec "$1"' "$t/other.pid" "$debug/airspaced" \
  </dev/null >>"$t/daemon.log" 2>&1 &
ln -s "$debug/aspc" "$t/prefix/bin/aspc"
answers() {
  isolated "$t/prefix/bin/aspc" --no-local queue >/dev/null 2>&1
}
for ((try = 0; try < 100; try++)); do
  ! answers || break
  sleep 0.1
done
answers || fail 'the other daemon does not answer'
# uninstall.sh removes the link, so the daemon is asked through the build.
run bash "$root/packaging/uninstall.sh"
expect 'uninstall beside another daemon exits 0' 0 "$status"
[ -S "$t/run/airspace.sock" ] || fail "uninstall removed another daemon's socket"
isolated "$debug/aspc" --no-local queue >/dev/null 2>&1 || fail 'the other daemon is cut off'
# Without an aspc nothing can ask the daemon, which still listens.
[ ! -e "$t/prefix/bin/aspc" ] || fail 'uninstall beside another daemon left aspc'
run bash "$root/packaging/uninstall.sh"
expect 'uninstall without aspc exits 0' 0 "$status"
[ -S "$t/run/airspace.sock" ] || fail "uninstall without aspc removed a live socket"
grep -qF 'as a process listens on it' "$t/err" || fail 'the kept socket is not reported'
kill "$(<"$t/other.pid")"
for ((try = 0; try < 100; try++)); do
  kill -0 "$(<"$t/other.pid")" 2>/dev/null || break
  sleep 0.1
done
run bash "$root/packaging/uninstall.sh"
[ ! -e "$t/run/airspace.sock" ] || fail 'uninstall keeps a socket that nothing listens on'

[ ! -s "$t/unexpected" ] || fail 'a stub got a call it does not expect'

# Every process under test carries this state folder, and a job's shim runs from the lib folder.
left() {
  grep -lsaF -- "AIRSPACE_STATE_DIR=$t/state" /proc/[0-9]*/environ || true
  find /proc/[0-9]*/exe -maxdepth 0 -lname "$t/*" 2>/dev/null || true
}
for ((try = 0; try < 50; try++)); do
  remaining=$(left)
  [ -n "$remaining" ] || break
  sleep 0.1
done
expect 'no process of the test is left' '' "$remaining"

expect "the real HOME's airspace files are untouched" "$before" "$(real_places)"
if grep -qsF -- "$t" "$real_home/.local/state/airspace/daemon.json"; then
  fail "the live state folder names this test's folder"
fi

echo 'setup: ok'
