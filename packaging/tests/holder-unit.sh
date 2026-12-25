#!/usr/bin/env bash
# Runs the real daemon and shim under the user's systemd, as a pair of units with this process's id
# in their names. It never reloads the manager: that would act on every service of the account.
set -euo pipefail

require=0
case "${1:-}" in
  "") ;;
  --require) require=1 ;;
  *)
    echo "usage: holder-unit.sh [--require]" >&2
    exit 64
    ;;
esac

if ! systemctl --user show -p Version >/dev/null 2>&1 || [ ! -d "${XDG_RUNTIME_DIR:-}" ]; then
  echo "skipped: no user manager"
  exit "$require"
fi

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
bin=${CARGO_TARGET_DIR:-$root/target}/debug
for program in aspc airspaced; do
  if [ ! -x "$bin/$program" ]; then
    echo "holder-unit: missing $bin/$program; run: cargo build -p aspc -p airspaced" >&2
    exit 1
  fi
done

name=airspace-t$$
service=$name.service
holder=$name-jobs.service
other=$name-b.service
other_holder=$name-b-jobs.service
unitdir=$XDG_RUNTIME_DIR/systemd/user

show() { systemctl --user show -p "$2" --value -- "$1"; }

for unit in "$service" "$holder" "$other" "$other_holder"; do
  if [ -e "$unitdir/$unit" ] || [ "$(show "$unit" LoadState)" != not-found ]; then
    echo "holder-unit: $unit already exists" >&2
    exit 1
  fi
done

work=$(mktemp -d)
state=$work/state
checks=0
created=0
clients=()

cleanup() {
  local status=$?
  set +e
  if [ "$status" -ne 0 ]; then
    echo "holder-unit: failed; state is in $work" >&2
    journalctl --user -u "$service" -u "$holder" -n 40 --no-pager >&2
  fi
  # One at a time: a unit that was never made fails the whole request.
  systemctl --user stop "$service" 2>/dev/null
  systemctl --user stop "$other" 2>/dev/null
  [ -n "${outside:-}" ] && kill "$outside" 2>/dev/null
  for fifo in "$work"/*.fifo; do [ -p "$fifo" ] && echo 1<>"$fifo"; done
  for client in "${clients[@]}"; do kill "$client" 2>/dev/null; done
  if [ -n "${jobs:-}" ]; then
    for leaf in "$jobs"/req-*/*/; do
      [ -e "$leaf/cgroup.kill" ] && echo 1 >"$leaf/cgroup.kill"
    done
  fi
  # The unit refuses a manual stop, and ends by itself once its own process is gone.
  if [ "$created" -eq 1 ]; then
    for unit in "$holder" "$other_holder"; do
      pid=$(show "$unit" MainPID)
      [ "${pid:-0}" -gt 0 ] && kill "$pid"
    done
  fi
  rm -f -- "$unitdir/$service" "$unitdir/$holder" "$XDG_RUNTIME_DIR/$name-jobs.lock" \
    "$unitdir/$other" "$unitdir/$other_holder" "$XDG_RUNTIME_DIR/$name-b-jobs.lock"
  for unit in "$service" "$holder" "$other" "$other_holder"; do
    systemctl --user reset-failed "$unit" 2>/dev/null
  done
  rmdir "$XDG_RUNTIME_DIR/$name" "$XDG_RUNTIME_DIR/$name-b" 2>/dev/null
  exit "$status"
}
trap cleanup EXIT

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

expect_eq() {
  [ "$2" = "$3" ] || fail "$1: expected '$2', found '$3'"
  checks=$((checks + 1))
}

wait_until() {
  local what=$1
  shift
  for _ in $(seq 300); do
    if "$@"; then return 0; fi
    sleep 0.1
  done
  fail "timed out waiting for $what"
}

# run_in DIR PROGRAM ARGS: a daemon or client that uses the state folder and socket in DIR.
run_in() {
  local dir=$1
  shift
  env -u AIRSPACE_JOB_ID AIRSPACE_STATE_DIR="$dir/state" AIRSPACE_SOCKET="$dir/aspc.sock" \
    AIRSPACE_CONFIG="$work/machine.toml" "$@"
}
aspc() { run_in "$work" "$bin/aspc" "$@"; }

enforcing() { aspc status --json 2>/dev/null | grep -q '"enforcement":{"state":"cgroup"'; }

printf '%s\n' '[cpu]' 'headroom_threads = 0' '[dashboard]' 'enabled = false' \
  '[enforcement]' 'conflicts = []' "recheck = '1s'" >"$work/machine.toml"
mkdir -p "$unitdir"
created=1

# make_pair NAME DIR: a service and its holder; the daemon keeps its state and socket in DIR.
make_pair() {
  sed -e "s|airspace-jobs\.service|$1-jobs.service|" \
    -e "s|^RuntimeDirectory=airspace\$|RuntimeDirectory=$1|" \
    -e "s|^ExecStart=.*|ExecCondition=/bin/sh -c 'exit 0'\nExecStartPre=-/bin/true\nExecStart=$bin/airspaced|" \
    -e "s|^\[Service\]\$|&\nEnvironment=AIRSPACE_STATE_DIR=$2/state AIRSPACE_SOCKET=$2/aspc.sock AIRSPACE_CONFIG=$work/machine.toml|" \
    "$root/packaging/airspace.service" >"$unitdir/$1.service"
  cp "$root/packaging/airspace-jobs.service" "$unitdir/$1-jobs.service"
}
make_pair "$name" "$work"

# Without the holder that Wants= would start first, so the daemon has to start it.
systemctl --user --job-mode=ignore-dependencies start "$service"
wait_until "enforcement" enforcing
expect_eq "the holder after the service" active "$(show "$holder" ActiveState)"
holder_pid=$(show "$holder" MainPID)
echo "a service started before its holder started it"
jobs=/sys/fs/cgroup$(show "$holder" ControlGroup)/jobs
own=/sys/fs/cgroup$(show "$service" ControlGroup)

# Limits a run gets from --mem 64MiB, and a processor limit set on its group here.
memory_max=$(((64 + 512) * 1024 * 1024))
cpu_max="150000 100000"

leaf_of() { find "$jobs/req-$1" -mindepth 1 -maxdepth 1 -type d 2>/dev/null; }
holds_command() { [ -n "$(leaf_of "$1")" ] && [ "$(wc -l <"$(leaf_of "$1")/cgroup.procs")" -eq 2 ]; }
started_at() { sed 's/.*) //' "/proc/$1/stat" | cut -d' ' -f20; }

# start_job ID CODE: a job of two processes, a shell and its sleep.
start_job() {
  aspc run --no-local --no-fallback --id "$1" --threads 2 --mem 64MiB \
    -- sh -c "sleep 20; exit $2" >"$work/$1.out" 2>&1 &
  clients+=($!)
  wait_until "job $1" holds_command "$1"
  echo "$cpu_max" >"$(leaf_of "$1")/cpu.max"
}

# facts ID: everything about a job that a restart of the service must not change.
facts() {
  local leaf pid shell shim
  leaf=$(leaf_of "$1")
  shell=$(head -n 1 "$leaf/cgroup.procs")
  while read -r pid; do
    printf 'process %s started %s in %s\n' "$pid" "$(started_at "$pid")" "$(cut -d: -f3 "/proc/$pid/cgroup")"
  done <"$leaf/cgroup.procs"
  shim=$(sed 's/.*) //' "/proc/$shell/stat" | cut -d' ' -f2)
  printf 'shim %s started %s in %s\n' "$shim" "$(started_at "$shim")" "$(cut -d: -f3 "/proc/$shim/cgroup")"
  printf 'memory.max %s\ncpu.max %s\ncpu.weight %s\nrequest weight %s\n' "$(<"$leaf/memory.max")" \
    "$(<"$leaf/cpu.max")" "$(<"$leaf/cpu.weight")" "$(<"$leaf/../cpu.weight")"
}

# check_placement ID: the layout itself, so that equal facts cannot be equally wrong.
check_placement() {
  local group
  group=${jobs#/sys/fs/cgroup}
  expect_eq "processes of $1 in its own group" 2 \
    "$(facts "$1" | grep -cE "^process .* in $group/req-$1/j-[0-9A-Za-z-]+\$")"
  expect_eq "shim of $1 in the shims group" 1 "$(facts "$1" | grep -c "^shim .* in $group/shims\$")"
  expect_eq "limits of $1" "memory.max $memory_max cpu.max $cpu_max cpu.weight 200 request weight 200" \
    "$(facts "$1" | tail -n 4 | tr '\n' ' ' | sed 's/ $//')"
}

daemon_is_new() {
  local pid
  pid=$(show "$service" MainPID)
  [ "$pid" != 0 ] && [ "$pid" != "$1" ] && [ "$(show "$service" ActiveState)" = active ] && enforcing
}

restart() { systemctl --user restart "$service"; }
crash() { kill -KILL "$(show "$service" MainPID)"; }
stop_start() {
  systemctl --user stop "$service"
  expect_eq "the service after a stop" inactive "$(show "$service" ActiveState)"
  systemctl --user start "$service"
}

# All started before the first step: a restarted daemon holds new jobs back while it follows old ones.
ids=(r-one r-two r-three)
codes=(11 12 13)
for at in "${!ids[@]}"; do
  start_job "${ids[$at]}" "${codes[$at]}"
  check_placement "${ids[$at]}"
done
all_facts() { for id in "${ids[@]}"; do facts "$id"; done; }
before=$(all_facts)

for step in restart crash stop_start; do
  daemon=$(show "$service" MainPID)
  "$step"
  wait_until "the daemon after $step" daemon_is_new "$daemon"
  expect_eq "jobs after $step" "$before" "$(all_facts)"
  expect_eq "jobs the daemon follows after $step" "${#ids[@]}" \
    "$(aspc status --json | grep -o '"id":"r-[a-z]*"' | sort -u | wc -l)"
  expect_eq "controllers under $service after $step" "" "$(<"$own/cgroup.subtree_control")"
  expect_eq "groups under $service after $step" "" "$(find "$own" -mindepth 1 -type d)"
  echo "$step: ${#ids[@]} running jobs kept their processes, groups and limits"
done
# A second daemon in the first one's own group, where a job without a group of its own would be.
guest=$work/guest
mkdir "$guest"
groups_before=$(find "$jobs" -type d | sort)
# shellcheck disable=SC2016
run_in "$guest" sh -c 'echo $$ >"$0/cgroup.procs"; echo $$ >"$2"; exec "$1"' "$own" \
  "$bin/airspaced" "$guest/pid" >"$guest/log" 2>&1 &
guest_shell=$!
# Without its socket the client would answer from the state folder by itself.
guest_answers() { [ -S "$guest/aspc.sock" ] && run_in "$guest" "$bin/aspc" status --json >"$guest/status" 2>/dev/null; }
wait_until "the second daemon" guest_answers
guest_pid=$(<"$guest/pid")
clients+=("$guest_pid")
expect_eq "group of the second daemon" "${own#/sys/fs/cgroup}" "$(cut -d: -f3 "/proc/$guest_pid/cgroup")"
grep -q "\"state\":\"advisory\",\"reason\":\"no job group: this process is not the main process of $service\"" \
  "$guest/status" || fail "the second daemon reports $(<"$guest/status")"
expect_eq "group of a job of the second daemon" "${own#/sys/fs/cgroup}" \
  "$(run_in "$guest" "$bin/aspc" run --no-local -- cut -d: -f3 /proc/self/cgroup)"
kill "$guest_pid"
wait "$guest_shell" || true
expect_eq "job groups after the second daemon" "$groups_before" "$(find "$jobs" -type d | sort)"
expect_eq "jobs after the second daemon" "$before" "$(all_facts)"
echo "a second daemon inside the service's group got no holder"

expect_eq "the holder's process" "$holder_pid" "$(show "$holder" MainPID)"

for at in "${!ids[@]}"; do
  status=0
  wait "${clients[$at]}" || status=$?
  expect_eq "exit code of ${ids[$at]} ($(<"$work/${ids[$at]}.out"))" "${codes[$at]}" "$status"
done

start_job r-killed 0
leaf=$(leaf_of r-killed)
job=$(basename "$leaf")
# Exactly one match: two names on two lines are not a file.
killed_record() { record=$(compgen -G "$state/runs/r-killed/$job.*.exit") && [ -s "$record" ]; }
echo 1 >"$leaf/cgroup.kill"
wait_until "an exit record after the group was killed" killed_record
grep -q '"exit_code":null,"signal":9' "$record" || fail "the exit record says $(<"$record")"
checks=$((checks + 1))
leaf_is_gone() { [ -z "$(leaf_of r-killed)" ]; }
wait_until "the killed job's group to be removed" leaf_is_gone

start_job r-limit 0
# Below what the two sleeping processes already use, so the kernel kills them without any load.
echo 4096 >"$(leaf_of r-limit)/memory.max"
status=0
wait "${clients[-1]}" || status=$?
expect_eq "exit code of a run killed at its limit ($(<"$work/r-limit.out"))" 71 "$status"
grep -q "memory_cap: the kernel killed this run for memory at a lower limit set inside the run; it had not reached its limit of 576MiB (stated --mem 64MiB)" \
  "$work/r-limit.out" || fail "the run killed below its limit says $(<"$work/r-limit.out")"
checks=$((checks + 1))

# hold_job ID CODE ARGS: one process, which ends with CODE when it is released.
declare -A client_of
hold_job() {
  local id=$1 code=$2
  shift 2
  mkfifo "$work/$id.fifo"
  # shellcheck disable=SC2016
  aspc run --no-local --no-fallback --id "$id" --threads 1 "$@" -- \
    bash -c 'echo $$ >"$0.pid"; read -rt 60 _ <>"$0.fifo"; exit "$1"' "$work/$id" "$code" \
    >"$work/$id.out" 2>&1 &
  client_of[$id]=$!
  clients+=($!)
}
release() { echo 1<>"$work/$1.fifo"; }
is_held() { [ -s "$work/$1.pid" ]; }
hold_limited_job() {
  hold_job "$1" "$2" --mem 64MiB
  wait_until "job $1" is_held "$1"
  echo "$cpu_max" >"$(leaf_of "$1")/cpu.max"
}
expect_exit() {
  local status=0
  wait "${client_of[$1]}" || status=$?
  expect_eq "exit code of $1 ($(<"$work/$1.out"))" "$2" "$status"
}
group_of() { cut -d: -f3 "/proc/$(<"$work/$1.pid")/cgroup"; }
status_says() { aspc status --json 2>/dev/null | grep -qF -- "$1"; }
holder_is_down() { [ "$(show "$holder" ActiveState)" != active ] && status_says "$holder is not active"; }
holder_is_back() {
  [ "$(show "$holder" ActiveState)" = active ] && [ "$(show "$holder" MainPID)" != "$holder_pid" ] && enforcing
}
expect_limits() {
  expect_eq "group of $1" "${jobs#/sys/fs/cgroup}/req-$1" "$(dirname "$(group_of "$1")")"
  expect_eq "memory limit of $1" "$memory_max" "$(<"$(leaf_of "$1")/memory.max")"
}

for signal in TERM KILL; do
  low=${signal,,}
  hold_limited_job "r-$low" 21
  before=$(facts "r-$low")
  daemon=$(show "$service" MainPID)
  groups_before=$(find "$jobs" -type d | sort)

  for verb in stop restart; do
    if systemctl --user "$verb" "$holder" 2>/dev/null; then fail "systemd did a $verb of the holder"; fi
    expect_eq "the holder's process after a refused $verb" "$holder_pid" "$(show "$holder" MainPID)"
  done

  kill "-$signal" "$holder_pid"
  wait_until "the holder to end after $signal" holder_is_down
  if systemctl --user start "$holder" 2>/dev/null; then fail "the holder started with a job inside"; fi
  expect_eq "job after the holder's $signal and a failed start" "$before" "$(facts "r-$low")"
  left="it starts again when these end: "
  status_says "$left" || fail "status does not say '$left': $(aspc status --json)"
  status_says "$(<"$work/r-$low.pid") bash" || fail "status does not name the job's process"
  # A warning makes doctor exit with a failure.
  doctor=$(aspc doctor 2>&1 || true)
  grep -qF -- "$left" <<<"$doctor" || fail "doctor does not say '$left': $doctor"
  checks=$((checks + 3))

  hold_job "r-free-$low" 22
  wait_until "a job without limits" is_held "r-free-$low"
  expect_eq "group of a job started while the holder is down" "${own#/sys/fs/cgroup}" \
    "$(group_of "r-free-$low")"
  hold_job "r-wait-$low" 23 --mem 64MiB
  wait_until "the sized run to wait" status_says "no limit can be set for its --mem: $holder is not active"
  expect_eq "groups while the holder is down" "$groups_before" "$(find "$jobs" -type d | sort)"
  expect_eq "the daemon after the holder's $signal" "$daemon" "$(show "$service" MainPID)"

  if [ "$signal" = KILL ]; then
    # A restarted daemon has no environment to start a waiting run with.
    aspc cancel r-wait-kill >/dev/null
    release r-free-kill
    expect_exit r-free-kill 22
    systemctl --user restart "$service"
    wait_until "the daemon after a restart without a holder" status_says "$left"
    expect_eq "job after a restart without a holder" "$before" "$(facts r-kill)"
    [ "$(show "$holder" ActiveState)" != active ] || fail "the holder started with a job inside"
  fi

  release "r-$low"
  expect_exit "r-$low" 21
  wait_until "the holder to come back" holder_is_back
  holder_pid=$(show "$holder" MainPID)

  if [ "$signal" = TERM ]; then
    wait_until "the waiting run" is_held r-wait-term
    expect_limits r-wait-term
    free_pid=$(<"$work/r-free-term.pid")
    free_start=$(started_at "$free_pid")
    systemctl --user restart "$service"
    wait_until "the daemon after a restart" daemon_is_new "$daemon"
    expect_eq "the job without limits after a restart" "$free_start in ${own#/sys/fs/cgroup}" \
      "$(started_at "$free_pid") in $(group_of r-free-term)"
    release r-free-term
    expect_exit r-free-term 22
    release r-wait-term
    expect_exit r-wait-term 23
  else
    hold_limited_job r-next 24
    expect_limits r-next
    release r-next
    expect_exit r-next 24
  fi
  echo "holder ended by $signal: jobs kept their limits, and it came back after the last one"
done

mkdir "$work/b"
make_pair "$name-b" "$work/b"
systemctl --user start "$other"
other_aspc() { run_in "$work/b" "$bin/aspc" "$@"; }
other_enforcing() { [ -S "$work/b/aspc.sock" ] && other_aspc status --json | grep -q '"enforcement":{"state":"cgroup"'; }
wait_until "the second pair" other_enforcing
expect_eq "group of a job of the second pair" "$(show "$other_holder" ControlGroup)/jobs/req-r-other" \
  "$(dirname "$(other_aspc run --no-local --id r-other --mem 64MiB -- cut -d: -f3 /proc/self/cgroup)")"
expect_eq "jobs of the first pair" "" "$(find "$jobs" -mindepth 1 -maxdepth 1 -name 'req-*')"
echo "a second service uses its own holder"

mkdir "$work/c"
AIRSPACE_STATE_DIR=$work/c/state AIRSPACE_SOCKET=$work/c/aspc.sock AIRSPACE_CONFIG=$work/machine.toml \
  systemd-run --user --quiet --scope --unit="$name-outside" "$bin/airspaced" >"$work/c/log" 2>&1 &
outside=$!
outside_answers() { [ -S "$work/c/aspc.sock" ] && run_in "$work/c" "$bin/aspc" status --json >"$work/c/status" 2>/dev/null; }
wait_until "the daemon outside a service" outside_answers
grep -q '"state":"advisory","reason":"no delegated cgroup subtree"' "$work/c/status" ||
  fail "the daemon outside a service reports $(<"$work/c/status")"
expect_eq "a job of the daemon outside a service" ran \
  "$(run_in "$work/c" "$bin/aspc" run --no-local -- printf ran)"
kill "$outside"
wait "$outside" || true
outside=
echo "a daemon outside a service runs jobs without limits"

echo "holder-unit: ok ($checks checks)"
