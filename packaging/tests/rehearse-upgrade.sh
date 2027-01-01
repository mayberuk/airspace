#!/usr/bin/env bash
# Rehearses the first switch and the way back on a private copy of the state folder, with its own
# units, socket, config, HOME and folders, through the user manager and `aspc upgrade`.
# upgrade reloads that manager, which acts on every service of the account, hence --agreed.
# Checks handed to eval read their variables when they run, which shellcheck cannot see.
# shellcheck disable=SC2016,SC2034
set -euo pipefail

usage() {
  echo "usage: rehearse-upgrade.sh --old-bin DIR --old-unit FILE --bundle DIR --state DIR --agreed" >&2
}
die() {
  local code=$1
  shift
  echo "rehearse-upgrade.sh: $*" >&2
  exit "$code"
}

old_bin=
old_unit=
bundle=
source_state=
agreed=0
while [ $# -gt 0 ]; do
  case $1 in
    --agreed) agreed=1 ;;
    --old-bin | --old-unit | --bundle | --state)
      [ $# -ge 2 ] || die 64 "$1 needs a value"
      case $1 in
        --old-bin) old_bin=$2 ;;
        --old-unit) old_unit=$2 ;;
        --bundle) bundle=$2 ;;
        --state) source_state=$2 ;;
      esac
      shift
      ;;
    *)
      usage
      exit 64
      ;;
  esac
  shift
done
[ "$agreed" -eq 1 ] ||
  die 64 "this reloads the user manager, which acts on every service of the account; agree a time, then pass --agreed"
if [ -z "$old_bin" ] || [ -z "$old_unit" ] || [ -z "$bundle" ] || [ -z "$source_state" ]; then
  usage
  exit 64
fi
for tool in systemctl python3 bwrap timeout; do
  command -v "$tool" >/dev/null || die 69 "$tool is missing"
done
for file in "$old_bin/aspc" "$old_bin/airspaced" "$bundle/bin/aspc" "$bundle/bin/airspaced" \
  "$bundle/units/airspace.service" "$bundle/units/airspace-jobs.service" "$bundle/MANIFEST.json" \
  "$old_unit"; do
  [ -f "$file" ] || die 65 "$file is missing"
done
[ -d "$source_state" ] || die 65 "$source_state is not a folder"
source_state=$(realpath -- "$source_state")
bundle=$(realpath -- "$bundle")
[ ! -e "$source_state/switch.json" ] || die 65 "a switch is in progress in $source_state"
commit=$(python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1]))["commit"])' \
  "$bundle/MANIFEST.json") || die 65 "the bundle's manifest names no commit"

unit=airspace-r$$.service
holder=airspace-r$$-jobs.service
tag=rehearsal-$$
runtime=${XDG_RUNTIME_DIR:-/run/user/$(id -u)}
manager=$runtime/systemd/user

case ${AIRSPACE_UNIT:-airspace.service} in
  "$unit" | "$holder") die 65 "$unit is the live service" ;;
esac
live=(
  "$source_state"
  "$HOME/.local/state/airspace" "${XDG_STATE_HOME:-$HOME/.local/state}/airspace"
  "${AIRSPACE_STATE_DIR:-$HOME/.local/state/airspace}"
  "$HOME/.local/lib/airspace" "${AIRSPACE_LIB_DIR:-$HOME/.local/lib/airspace}"
  "$HOME/.config/airspace" "${XDG_CONFIG_HOME:-$HOME/.config}/airspace"
  "$HOME/.config/systemd/user" "${SYSTEMD_USER_DIR:-$HOME/.config/systemd/user}"
  "$HOME/.local/bin" "${PREFIX:-$HOME/.local}/bin"
  "$runtime/airspace" "$runtime/systemd"
)
temp=$(realpath -m -- "${TMPDIR:-/tmp}")
for folder in "${live[@]}"; do
  folder=$(realpath -m -- "$folder")
  if [[ $temp == "$folder" || $temp == "$folder"/* ]]; then
    die 65 "the temporary folder $temp is inside $folder, which is live"
  fi
done
for name in "$unit" "$holder"; do
  state=$(systemctl --user show -p LoadState --value "$name") || die 69 "the user manager does not answer"
  if [ -e "$manager/$name" ] || [ -L "$manager/$name" ] || [ -e "$manager/$name.d" ] ||
    [ "$state" != not-found ]; then
    die 65 "a unit named $name already exists"
  fi
done

work=$(mktemp -d "$temp/airspace-rehearsal.XXXXXX")
[[ $work != *[[:space:]%]* ]] || die 65 "$work cannot be written into a unit file"
# Short, because a socket path has a small limit.
shm=$(mktemp -d "/dev/shm/airspace-r$$.XXXXXX")
echo "note: the rehearsal's files are in $work"

failures=0
pass() { echo "PASS $*"; }
skip() { echo "SKIP $*"; }
fail() {
  echo "FAIL $*"
  failures=$((failures + 1))
}
# check TEXT CMD...: one line for the outcome, and CMD's status for the caller.
check() {
  local text=$1
  shift
  if "$@"; then
    pass "$text"
  else
    fail "$text"
    return 1
  fi
}

# Every change this script makes to the manager is between these two.
installed=0
upgrade_pid=
# A whole switch and its way back, each step at its own limit, take less.
upgrade_end_limit=900
declare -A client_of=()

release() {
  [ ! -p "$shm/$1.fifo" ] || echo 1<>"$shm/$1.fifo"
}
upgrade_held() {
  jobs -pr | grep -x "$upgrade_pid" >/dev/null
}
# An upgrade that has begun its switch only notes a signal and goes on using the manager.
end_upgrade() {
  local try
  [ -n "$upgrade_pid" ] || return 0
  if upgrade_held; then echo "note: waiting for the upgrade to end"; fi
  for ((try = 0; try < upgrade_end_limit * 10; try++)); do
    upgrade_held || break
    sleep 0.1
  done
  if upgrade_held; then
    echo "note: the upgrade did not end in ${upgrade_end_limit}s and is killed"
    kill -KILL "$upgrade_pid" 2>/dev/null || true
  fi
  wait "$upgrade_pid" 2>/dev/null || true
  upgrade_pid=
}
teardown() {
  local fifo pid name running
  for fifo in "$shm"/*.fifo; do
    [ ! -p "$fifo" ] || echo 1<>"$fifo"
  done
  # Only jobs the shell still holds, as a reaped process id can name a stranger.
  running=$(jobs -pr)
  for pid in $running; do
    kill "$pid" 2>/dev/null || true
  done
  end_upgrade
  if [ -s "$shm/first.left" ]; then
    pid=$(<"$shm/first.left")
    if [ "$(cat "/proc/$pid/comm" 2>/dev/null)" = sleep ]; then kill "$pid" 2>/dev/null || true; fi
  fi
  [ "$installed" -eq 1 ] || return 0
  installed=0
  systemctl --user stop "$unit" >/dev/null 2>&1 || true
  # The holder refuses a manual stop, so its own process is ended instead.
  pid=$(systemctl --user show -p MainPID --value "$holder" 2>/dev/null) || pid=0
  if [[ $pid =~ ^[1-9][0-9]*$ ]]; then kill "$pid" 2>/dev/null || true; fi
  for name in "$unit" "$holder"; do
    if [ -L "$manager/$name" ]; then rm -f -- "$manager/$name"; fi
  done
  rm -f -- "$manager/$unit.d/rehearsal.conf" "$runtime/airspace-r$$-jobs.lock"
  rmdir -- "$manager/$unit.d" 2>/dev/null || true
  # The unit preserves its runtime folder over a stop.
  if [ -d "$runtime/airspace-r$$" ]; then
    rmdir -- "${runtime:?}/airspace-r$$" || echo "note: left $runtime/airspace-r$$"
  fi
  systemctl --user daemon-reload || true
  systemctl --user reset-failed "$unit" "$holder" >/dev/null 2>&1 || true
}
finish() {
  # A second interrupt must not cut the teardown short.
  trap '' INT TERM
  teardown
  rm -f -- "$shm"/* "$shm"/.[!.]* 2>/dev/null || true
  rmdir -- "$shm" 2>/dev/null || true
}
trap finish EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

snapshot() {
  find "$source_state" -mindepth 1 \( -type f -o -type l \) -printf '%i\t%s\t%T@\t%P\n' >"$1"
}

# A live daemon goes on with its own files while this runs; anything else that differs is a failure.
source_unchanged() {
  snapshot "$work/source.after"
  python3 -I - "$work/source.before" "$work/source.after" "$source_state" "$live_daemon" "$tag" <<'PY'
import os, re, sys

before_file, after_file, root, live, tag = sys.argv[1:]

def load(path):
    rows = (line.rstrip("\n").split("\t", 3) for line in open(path, errors="surrogateescape"))
    return {name: (inode, int(size), mtime) for inode, size, mtime, name in rows}

writers = set()
for pid in filter(str.isdigit, os.listdir("/proc")):
    try:
        for fd in os.listdir(f"/proc/{pid}/fd"):
            target = os.readlink(f"/proc/{pid}/fd/{fd}")
            if target.startswith(root + "/"):
                with open(f"/proc/{pid}/fdinfo/{fd}") as info:
                    flags = next(line for line in info if line.startswith("flags:"))
                if int(flags.split()[1], 8) & 3:
                    writers.add(target)
    except OSError:
        continue

# What a running daemon removes, and what it writes. daemon.json and the like it writes only as it
# starts, so a change to those is not excused.
passing = r"(runs|hooks|instances)/.+|ledger\.[^/]+\.jsonl|maintenance\.json|\.airspace-\d+-\d+\.tmp"
kept = r"(ledger|waits|decisions|utilisation)\.jsonl(\.1)?|estimates\.json"
removes = re.compile(passing)
writes = re.compile(f"{passing}|{kept}")

before, after = load(before_file), load(after_file)
failed = False
for name in sorted(before.keys() | after.keys()):
    old, new = before.get(name), after.get(name)
    if old == new:
        continue
    path = os.path.join(root, name)
    mine = tag in name
    if new and os.path.isfile(path):
        with open(path, "rb") as file:
            mine = mine or tag.encode() in file.read()
    if new is None:
        daemons = live == "1" and removes.fullmatch(name)
    else:
        grew = old is None or new[1] >= old[1] or new[0] != old[0]
        daemons = path in writers or (live == "1" and grew and writes.fullmatch(name))
    if daemons and not mine:
        print(f"note: the live daemon {'wrote' if new else 'removed'} {name}")
    else:
        print(f"note: changed in the source: {name}")
        failed = True
sys.exit(failed)
PY
}

# Every version's daemon holds this open; an installed one may not write daemon.json.
daemon_holds() {
  [ -n "$(find /proc/[0-9]*/fd -maxdepth 1 -lname "$1/engine.lock" -print -quit 2>/dev/null)" ]
}

live_daemon=0
if daemon_holds "$source_state"; then live_daemon=1; fi

home=$work/home
lib=$home/.local/lib/airspace
copy=$home/.local/state/airspace
socket=$shm/aspc.sock
mkdir -p "$copy" "$home/.local/bin" "$home/.config/airspace" "$work/units" "$work/repo" "$work/box"
printf '%s\n' '[cpu]' 'headroom_threads = 0' '[dashboard]' 'enabled = false' \
  '[enforcement]' 'conflicts = []' "recheck = '1s'" >"$home/.config/airspace/machine.toml"
cp -- "$old_bin/aspc" "$old_bin/airspaced" "$home/.local/bin/"
chmod +x "$home/.local/bin/aspc" "$home/.local/bin/airspaced"
old_sum=$(sha256sum <"$home/.local/bin/airspaced")

# $1 the folder, $2 the process id, $3 the exit code, $4 `leave` to leave a process behind.
job=$work/job.sh
cat >"$job" <<'JOB'
if [ "${4-}" = leave ]; then
  setsid sleep 120 </dev/null >/dev/null 2>&1 &
  echo $! >"$1/$2.left"
fi
exec 9<>"$1/$2.fifo"
echo $$ >"$1/$2.pid"
read -rt 300 _ <&9 || exit 99
exit "$3"
JOB

# What the old unit sets for the live machine is dropped; the drop-in below sets the private values.
if grep -qE '\\$' "$old_unit"; then die 65 "$old_unit has a continued line"; fi
awk '/^\[/ { install = ($0 == "[Install]") }
  install { next }
  /^[[:space:]]*(Environment|EnvironmentFile|Exec[A-Za-z]*|RuntimeDirectory|StateDirectory|WorkingDirectory)[[:space:]]*=/ { next }
  { print }' "$old_unit" | sed "s/airspace-jobs\.service/$holder/g" >"$work/units/$unit"
if grep -qE 'airspace(-jobs)?\.service' "$work/units/$unit"; then
  die 65 "the old unit still names the live service"
fi
if grep -qF "$holder" "$work/units/$unit"; then
  cp -- "$bundle/units/airspace-jobs.service" "$work/units/$holder"
fi

export HOME=$home PREFIX=$home/.local AIRSPACE_LIB_DIR=$lib SYSTEMD_USER_DIR=$work/units
export XDG_CONFIG_HOME=$home/.config XDG_STATE_HOME=$home/.local/state AIRSPACE_UNIT=$unit
export AIRSPACE_STATE_DIR=$copy AIRSPACE_SOCKET=$socket
export AIRSPACE_CONFIG=$home/.config/airspace/machine.toml
unset AIRSPACE_JOB_ID

A=$home/.local/bin/aspc
aspc() { timeout 60 "$A" "$@"; }
field() { python3 -I -c "import json,sys; d=json.load(sys.stdin); $1"; }
# Without --no-local, status answers from an engine of its own while no daemon is up, and that
# engine takes the state folder from the daemon that is starting.
status() { aspc --no-local status --json; }
status_field() { status | field "$1"; }
answers() { status >/dev/null 2>&1; }
main_pid() { systemctl --user show -p MainPID --value "${1:-$unit}"; }
current() { basename -- "$(readlink -- "$lib/current")"; }

# Bounded so that nothing here can hang the rehearsal.
wait_for() {
  local try
  for ((try = 0; try < 600; try++)); do
    if "$@"; then return 0; fi
    sleep 0.1
  done
  return 1
}
exists() { [ -e "$1" ]; }
queued_one() { [ "$(status_field 'print(len(d["queued"]))' 2>/dev/null)" -ge 1 ] 2>/dev/null; }

# start NAME CMD...: a client in the background whose job waits on $shm/NAME.fifo.
start() {
  local name=$1
  shift
  mkfifo "$shm/$name.fifo"
  "$@" >"$work/client-$name.log" 2>&1 &
  client_of[$name]=$!
}
held_run() {
  local name=$1 code=$2
  shift 2
  start "$name" "$A" run --no-local --id "$tag-$name" --threads 1 "$@" -- bash "$job" "$shm" "$name" "$code"
}
ended_with() {
  local name=$1 code=$2 status=0
  wait "${client_of[$name]}" || status=$?
  [ "$status" -eq "$code" ]
}

upgrades=0
upgrade_log=
start_upgrade() {
  upgrades=$((upgrades + 1))
  upgrade_log=$work/upgrade-$upgrades.log
  "$lib/$commit/bin/aspc" upgrade --when-safe --no-ci-fence "$@" >"$upgrade_log" 2>&1 &
  upgrade_pid=$!
}
upgrade_running() { kill -0 "$upgrade_pid" 2>/dev/null; }
upgrade_status() {
  local status=0
  wait "$upgrade_pid" || status=$?
  upgrade_pid=
  return "$status"
}
show_upgrade() { sed 's/^/note: upgrade: /' "$upgrade_log"; }
switched_to() {
  local name=$1
  if upgrade_status && [ "$(current)" = "$name" ]; then return 0; fi
  show_upgrade
  return 1
}
# still_waiting PID NAME: after a few seconds the upgrade has neither ended nor changed anything.
still_waiting() {
  sleep 5
  upgrade_running && [ "$(main_pid)" = "$1" ] && [ "$(current 2>/dev/null)" = "$2" ]
}

totals() {
  # Longer than any history, so that nothing leaves the period between two readings.
  aspc report --days 36500 --json |
    field "print(json.dumps({k: d.get(k) for k in '$1'.split()}, sort_keys=True))"
}
# How each request ended, as attaching to it tells. The old version's `why` does not say.
finished() {
  local name status
  for name in "$@"; do
    status=0
    aspc --no-local attach "$tag-$name" >/dev/null 2>&1 || status=$?
    echo "$name $status"
  done
}
one_job() {
  aspc run --no-local --id "$tag-$1" --threads 1 -- true >"$work/client-$1.log" 2>&1
}
runs_commit() {
  [ "$(aspc version --json | field 'print(d["server_commit"])')" = "$commit" ]
}
doctor_checks() {
  aspc --json doctor 2>/dev/null || true
}
new_doctor_failures() {
  doctor_checks | python3 -I -c '
import json, sys
passed = {row["name"] for row in json.loads(sys.argv[1])["checks"] if row["ok"]}
for row in json.load(sys.stdin)["checks"]:
    if row["name"] in passed and not row["ok"]:
        print("✗", row["name"], row["detail"])
' "$1"
}
in_holder() {
  grep -q "/$holder/jobs/req-" "/proc/$(<"$shm/$1.pid")/cgroup"
}

# The old version ends what the copy says is unfinished. It runs where it can see no other
# process, reach no other socket and write only the copy, so it cannot signal a live job.
close_out() {
  cat >"$work/closeout.sh" <<'BOX'
aspc=$1 daemon=$2
ids() {
  timeout 30 "$aspc" --no-local status --json |
    python3 -I -c 'import json,sys; d=json.load(sys.stdin)
print(*(e["id"] for key in ("running", "queued", "gates") for e in d.get(key, [])))'
}
"$daemon" &
pid=$!
for ((try = 0; try < 300; try++)); do
  if listed=$(ids 2>/dev/null); then break; fi
  kill -0 "$pid" 2>/dev/null || exit 1
  sleep 0.1
done
for ((try = 0; try < 300; try++)); do
  listed=$(ids) || exit 1
  if [ -z "$listed" ] && [ -z "$(cat /proc/$pid/task/*/children 2>/dev/null)" ]; then
    kill -TERM "$pid"
    wait "$pid" || true
    exit 0
  fi
  for id in $listed; do
    timeout 30 "$aspc" --no-local cancel "$id" || true
  done
  sleep 0.2
done
kill -TERM "$pid"
exit 1
BOX
  env XDG_RUNTIME_DIR="$work/box" timeout 200 bwrap --die-with-parent --unshare-pid --unshare-net \
    --unshare-ipc --ro-bind / / --proc /proc --dev /dev --tmpfs /run --bind "$work" "$work" \
    --bind "$shm" "$shm" bash "$work/closeout.sh" "$A" "$home/.local/bin/airspaced" \
    >>"$work/closeout.log" 2>&1
}
closed_for_good() {
  local lines
  close_out || return 1
  lines=$(wc -l <"$copy/ledger.jsonl" 2>/dev/null) || lines=0
  close_out || return 1
  # A second start that still had something to end would have recorded it.
  [ ! -e "$copy/ledger.jsonl" ] ||
    { [ "$(wc -l <"$copy/ledger.jsonl")" -ge "$lines" ] &&
      tail -n "+$((lines + 1))" "$copy/ledger.jsonl" |
      python3 -I -c 'import json,sys
kinds = {json.loads(line)["rec"]["type"] for line in sys.stdin}
extra = kinds - {"daemon_started", "daemon_stopped"}
extra and print("note: still being ended:", *sorted(extra))
sys.exit(bool(extra))'; }
}

start_old() {
  mkdir -p "$manager/$unit.d"
  installed=1
  ln -s "$work/units/$unit" "$manager/$unit"
  ln -s "$work/units/$holder" "$manager/$holder"
  # The bundle's unit says %h/.local/bin, which the manager expands to the live HOME, and names
  # the live runtime folder, which stopping it would remove.
  {
    echo '[Service]'
    echo 'ExecStart='
    echo "ExecStart=$home/.local/bin/airspaced"
    echo 'UnsetEnvironment=AIRSPACE_JOB_ID'
    printf 'Environment=%s\n' "HOME=$home" "XDG_CONFIG_HOME=$XDG_CONFIG_HOME" \
      "XDG_STATE_HOME=$XDG_STATE_HOME" "AIRSPACE_STATE_DIR=$copy" "AIRSPACE_SOCKET=$socket" \
      "AIRSPACE_CONFIG=$AIRSPACE_CONFIG"
    echo 'RuntimeDirectory='
    echo "RuntimeDirectory=airspace-r$$"
  } >"$manager/$unit.d/rehearsal.conf"
  systemctl --user daemon-reload && systemctl --user start "$unit" && wait_for answers
}

# Returns early once nothing further can be rehearsed.
rehearse() {
  local enforcement before_doctor before_report new_doctor legacy was now left pid holder_pid
  local history_keys='gates slowest_units held_windows' return_history return_codes

  check "copied the state folder" cp -a --reflink=auto "$source_state/." "$copy/" || return 0
  if [ -n "$(find "$copy" -type l -lname "$source_state/*" -print -quit)" ]; then
    fail "the copy holds a link back into the source state folder"
    return 0
  fi
  check "the old version closed the copy's unfinished work and leases" closed_for_good || {
    # Not printed: a teardown's output can hold what a job was given.
    echo "note: see $work/closeout.log"
    return 0
  }
  check "the old version starts on the copy and answers" start_old || return 0
  enforcement=$(status_field 'print(d["enforcement"]["state"])')
  check "a job and a gate ran on the old version" eval \
    'one_job old && aspc gate --no-local --repo "$work/repo" -- true >"$work/client-gate.log" 2>&1' || return 0
  before_report=$(totals "$history_keys")
  before_doctor=$(doctor_checks)

  check "the bundle imported and the old install was kept as legacy" eval \
    '"$bundle/bin/aspc" import "$bundle" >"$work/import.log" 2>&1 && compgen -G "$lib/legacy-*" >/dev/null' || {
    sed 's/^/note: import: /' "$work/import.log"
    return 0
  }
  legacy=$(basename -- "$(compgen -G "$lib/legacy-*")")
  was=$(current 2>/dev/null) || was=

  if [ "$enforcement" = advisory ]; then
    held_run first 10
  else
    start first "$A" run --no-local --id "$tag-first" --threads 1 -- bash "$job" "$shm" first 10 leave
  fi
  wait_for exists "$shm/first.pid" || { fail "a job started on the old version"; return 0; }
  pid=$(main_pid)
  start_upgrade
  check "upgrade waits while a job runs" still_waiting "$pid" "$was" ||
    { show_upgrade; return 0; }

  # Holds a connection open, as a client would that had just connected, so the old daemon's
  # socket stays hidden long enough for another to arrive.
  mkfifo "$shm/unpark.fifo"
  park() {
    python3 -I -c 'import socket,sys
s = socket.socket(socket.AF_UNIX); s.connect(sys.argv[1])
open(sys.argv[3], "w").close(); open(sys.argv[2]).read()' \
      "$socket" "$shm/unpark.fifo" "$shm/parked" &
    wait_for exists "$shm/parked" || true
  }
  park
  release first
  local leftover="a process left in the old job group holds the switch back and is named"
  if [ "$enforcement" = advisory ]; then
    skip "$leftover (no job group here)"
  else
    left=$(<"$shm/first.left")
    named() { grep -qE "processes left in the job group: .*\b$left \(" "$upgrade_log"; }
    alive() { [ "$(cat "/proc/$left/comm" 2>/dev/null)" = sleep ]; }
    named_or_ended() { named || ! alive; }
    wait_for named_or_ended || true
    if named; then
      pass "$leftover"
    elif ! alive; then
      skip "$leftover (the old version ended it itself)"
    else
      fail "$leftover"
      show_upgrade
    fi
    if alive; then kill "$left"; fi
  fi
  check "the job on the old version ended with its own code" ended_with first 10 || true

  local hidden=
  hidden_or_done() {
    hidden=$(find "$shm" -maxdepth 1 -type s -name '.*' -print -quit)
    [ -n "$hidden" ] || ! upgrade_running
  }
  wait_for hidden_or_done || true
  if [ -n "$hidden" ]; then
    held_run late 17 --socket "$hidden"
    if wait_for exists "$shm/late.pid" && timeout 5 bash -c ': >"$1"' _ "$shm/unpark.fifo" &&
      still_waiting "$pid" "$was"; then
      release late
      check "a run from a client that connected during close-off finished before the switch" \
        ended_with late 17 || true
    else
      release late
      fail "a run from a client that connected during close-off finished before the switch"
    fi
  else
    skip "a run from a client that connected during close-off finished before the switch (the old version is blocked, not closed off)"
  fi
  if ! check "upgrade switched to the new version" switched_to "$commit"; then
    check "the rollback left the old version running" eval \
      'wait_for answers && [ "$(sha256sum <"/proc/$(main_pid)/exe")" = "$old_sum" ]' || true
    return 0
  fi

  check "version reports the new commit" runs_commit || true
  if new_doctor=$(new_doctor_failures "$before_doctor"); then
    check "doctor reports no new failure" test -z "$new_doctor" || echo "note: $new_doctor"
  else
    fail "doctor returned unreadable checks"
  fi
  # A gate ran just before the first reading, so a zero count means the totals were never there.
  check "report totals are unchanged by the switch" eval \
    '[[ $before_report == *"\"count\": "[1-9]* ]] && [ "$(totals "$history_keys")" = "$before_report" ]' || true
  if [ "$enforcement" = advisory ]; then
    skip "enforcement is not downgraded (it was already advisory)"
  else
    check "enforcement is not downgraded" test \
      "$(status_field 'print(d["enforcement"]["state"])')" = "$enforcement" || true
  fi

  holder_pid=$(main_pid "$holder")
  now=$(status_field 'print(d["enforcement"]["state"])')
  held_run restarted 11 --rejoin-for 2m
  start shard "$A" gate --no-local --rejoin-for 2m --repo "$work/repo" -- bash "$job" "$shm" shard 0
  if ! wait_for exists "$shm/restarted.pid" || ! wait_for exists "$shm/shard.pid"; then
    fail "a run and a shard started on the new version"
    return 0
  fi
  if [ "$now" = advisory ]; then
    skip "jobs run in the holder's groups (no job group here)"
  else
    check "jobs run in the holder's groups" in_holder restarted || true
  fi
  aspc hold starts --for 10m >/dev/null 2>&1 || true
  held_run queued 13 --rejoin-for 2m
  check "a request waits in the queue" wait_for queued_one || return 0
  check "the new version restarts" eval 'systemctl --user restart "$unit" && wait_for answers' || return 0
  aspc release starts >/dev/null 2>&1 || true
  wait_for exists "$shm/queued.pid" || true
  release restarted
  release shard
  release queued
  check "a run, a shard and a queued request came through the restart" eval \
    'ended_with restarted 11 && ended_with shard 0 && ended_with queued 13' || true
  check "the holder kept its process across the restart" test "$(main_pid "$holder")" = "$holder_pid" ||
    true

  held_run back 14 --rejoin-for 2m
  wait_for exists "$shm/back.pid" || { fail "a job started before the return"; return 0; }
  pid=$(main_pid)
  start_upgrade --to "$legacy"
  check "a return to the old version is held back while a job runs" still_waiting "$pid" "$commit" ||
    show_upgrade
  kill -TERM "$upgrade_pid" 2>/dev/null || true
  upgrade_status || true
  release back
  check "the job that held the return back ended with its own code" ended_with back 14 || true

  return_history="$history_keys waiting_per_day"
  # Each job above was given its own exit code.
  return_codes=$'old 0\nfirst 10\nrestarted 11\nqueued 13\nback 14'
  before_report=$(totals "$return_history")
  start_upgrade --to "$legacy"
  check "returned to the old version" switched_to "$legacy" || return 0
  check "the old version opens the new state and reports the same history" eval \
    '[ "$(totals "$return_history")" = "$before_report" ] && [ "$(finished old first restarted queued back)" = "$return_codes" ]' || true
  check "a job ran after the return" one_job returned || true

  start_upgrade --to "$commit"
  check "went forward again" switched_to "$commit" || return 0
  check "a job ran on the new version again" eval 'runs_commit && one_job forward' || true
}
snapshot "$work/source.before"
rehearse
teardown
check "the source state folder was not written" source_unchanged || true

echo "note: left $work"
if [ "$failures" -ne 0 ]; then
  echo "rehearse-upgrade.sh: $failures check(s) failed" >&2
  exit 1
fi
