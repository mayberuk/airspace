#!/usr/bin/env bash
set -euo pipefail

fail() {
    printf 'dashboard demo: %s\n' "$*" >&2
    exit 1
}

check_body() {
    local path=$1 fragment=$2
    [[ $(<"$demo_dir/http.body") == *"$fragment"* ]] || fail "$path: missing $fragment"
}

check_http() {
    local path=$1 expected=$2 received
    shift 2
    # A user's curl config can add credentials to the tokenless request.
    if ! received=$(curl --disable --silent --show-error --noproxy '*' --max-time 12 \
        --output "$demo_dir/http.body" --write-out '%{http_code}' \
        "$@" "$url$path"); then
        fail "$path: request failed"
    fi
    [[ $received == "$expected" ]] || fail "$path: expected HTTP $expected, got $received"
}

check_page() {
    local path=$1 fragment=$2
    shift 2
    check_http "$path" 200 "$@"
    check_body "$path" "$fragment"
}

smoke_test() {
    check_page / 'Running <span class="n">2</span>'
    check_body / 'units/race.sh'
    check_body / '8 held for build'
    check_body / '<span class="res">database</span>'
    check_page /gates 'Gates <span class="n">2</span>'
    check_http /gates/latest 302
    check_page /gates/latest 'data-region="timeline"' --location --max-redirs 1
    check_body /gates/latest 'integration'
    check_page /profiles 'href="/profiles/gaming" data-profile="gaming"'
    check_body /profiles 'href="/profiles/away" data-profile="away"'
    check_page /history '22<span>gates this week</span>'
    check_body /history 'data-cmd="aspc config set memory.mode enforce"'
    check_body /history '<code>units/slow.sh</code>'
    check_page /assets/app.css '.as.view-only [data-write]'
    check_page /assets/app.js 'const tokenKey = "airspace.token"'
    check_http /api/hold_starts 401 --header 'Content-Type: application/json' --data '{}'
    jq -e '. == {code: "token_required", message: "remote writes require the dashboard token"}' \
        "$demo_dir/http.body" >/dev/null ||
        fail '/api/hold_starts: expected token_required'
    status_has '.holds.starts == null' || fail '/api/hold_starts: starts were held'

    "$demo/seed.sh" idle
    check_page / '<b>Nothing running</b>'
    status_has '.gates == [] and .running == [] and .queued == []' ||
        fail 'idle: demo requests still active'
    "$demo/seed.sh" idle "$demo_dir"
    check_http /gates/latest 302
    check_page /gates/latest '<b>No gates running</b>' --location --max-redirs 1
}

cleanup() {
    local result=$?
    trap '' INT TERM
    if [[ -f $demo_dir/ready ]]; then
        unlink "$demo_dir/ready" || true
    fi
    # A submitter still connecting must exit before the daemon's last cancellation snapshot.
    for pid in "${gate_pids[@]}"; do
        kill "$pid" 2>/dev/null || true
        wait "$pid" 2>/dev/null || true
    done
    if [[ -n $daemon_pid && -S $AIRSPACE_SOCKET ]] && kill -0 "$daemon_pid" 2>/dev/null; then
        if ! "$demo/seed.sh" idle "$demo_dir"; then
            printf 'dashboard demo: could not cancel all demo gates\n' >&2
            (( result != 0 )) || result=1
        fi
        if [[ $held == yes ]]; then
            timeout 3s "$aspc" release threads build >/dev/null || {
                (( result != 0 )) || result=1
            }
        fi
    fi
    if [[ -n $daemon_pid ]]; then
        kill "$daemon_pid" 2>/dev/null || true
        wait "$daemon_pid" 2>/dev/null || true
    fi
    if [[ -S $AIRSPACE_SOCKET ]]; then
        unlink "$AIRSPACE_SOCKET" || {
            (( result != 0 )) || result=1
        }
    fi
    exit "$result"
}

daemon_ready() {
    [[ -S $AIRSPACE_SOCKET && $(<"$demo_dir/daemon.log") == *"dashboard $url"* ]] &&
        timeout 2s "$aspc" status > /dev/null
}

status_has() {
    local status
    status=$(timeout 2s "$aspc" --json status) && jq -e "$1" <<<"$status" >/dev/null
}

wait_for() {
    local message=$1 end=$((SECONDS + 15))
    shift
    until "$@"; do
        if ! kill -0 "$daemon_pid" 2>/dev/null || (( SECONDS >= end )); then
            fail "$message (see $demo_dir)"
        fi
        sleep 0.2
    done
}

submit_gate() {
    exec timeout --kill-after=1s 295s "$aspc" gate "$1" --repo "$demo/repo" --client dashboard-demo \
        --fail-fast --guard report --no-local --deadline "$2"
}

case $#:${1-} in
    0:) smoke=no ;;
    1:--smoke) smoke=yes ;;
    *) fail "usage: $0 [--smoke]" ;;
esac

demo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
cd -- "$demo/../../.."
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-${CARGO_BUILD_TARGET_DIR:-target}}
if [[ $CARGO_TARGET_DIR != /* ]]; then
    CARGO_TARGET_DIR=$PWD/$CARGO_TARGET_DIR
fi
cargo build --locked -p airspaced -p aspc
aspc=$CARGO_TARGET_DIR/debug/aspc

umask 077
demo_dir=$(mktemp -d "${TMPDIR:-/tmp}/airspace-dashboard.XXXXXXXX")
demo_dir=$(cd -- "$demo_dir" && pwd -P)
export AIRSPACE_STATE_DIR=$demo_dir/state
export AIRSPACE_SOCKET=$demo_dir/aspc.sock
export AIRSPACE_CONFIG=$demo_dir/machine.toml
url=http://127.0.0.1:7499

cat >"$AIRSPACE_CONFIG" <<'TOML'
[dashboard]
listen = "127.0.0.1:7499"

[enforcement]
mode = "advisory"
conflicts = []

[profiles.gaming]
keep_cpus = "0-7,16-23"
max_threads = 12
margin = "8GiB"
new_work = "hold-heavy"
priority = { api = "low" }

[profiles.away]
new_work = "hold-all"

[stop]
grace = "1s"
TOML

printf '%s\n' "$aspc" >"$demo_dir/aspc.path"
"$demo/history.sh" "$AIRSPACE_STATE_DIR"

daemon_pid=
gate_pids=()
held=no
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
"$CARGO_TARGET_DIR/debug/airspaced" >"$demo_dir/daemon.log" 2>&1 &
daemon_pid=$!
wait_for "daemon did not serve $url" daemon_ready

timeout 3s "$aspc" hold threads 8 --purpose build --for 1h
held=yes
(submit_gate race 20s) >"$demo_dir/race.log" 2>&1 ||
    fail "race gate did not finish (see $demo_dir/race.log)"
status_has 'any(.serial[].proposals[];
    .step == "race" and .unit == "units/race.sh" and .failed_in_parallel and .passed_alone)' ||
    fail "guard did not report the demo race (see $demo_dir/race.log)"

(submit_gate compile 4m30s) >"$demo_dir/compile.log" 2>&1 &
gate_pids+=("$!")
wait_for 'compile gate did not start' status_has \
    'any(.gates[]; .client == "dashboard-demo" and .gate == "compile" and .state == "running")'

(submit_gate integration 4m30s) >"$demo_dir/integration.log" 2>&1 &
gate_pids+=("$!")
wait_for 'integration gate did not start with a database wait' status_has \
    'any(.gates[]; .client == "dashboard-demo" and .gate == "integration" and .state == "running")
     and any(.queued[]; .gate == "integration" and .need.kind == "resource" and .need.name == "database")'

: >"$demo_dir/ready"
printf 'Dashboard %s\nDemo state %s\n' "$url" "$demo_dir"
if [[ $smoke == yes ]]; then
    smoke_test
else
    wait "$daemon_pid"
fi
