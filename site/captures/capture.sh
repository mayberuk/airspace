#!/bin/sh
# Take the site's terminal and dashboard captures from a private demo daemon.
# usage: capture.sh BIN_DIR, where BIN_DIR holds aspc and airspaced.
set -eu

port=7498
url=http://127.0.0.1:$port/

refuse() {
    printf 'capture: %s\n' "$1" >&2
    exit 2
}

fail() {
    printf 'capture: %s\n' "$1" >&2
    exit 1
}

[ $# -eq 1 ] || refuse 'usage: capture.sh BIN_DIR'
bin=$(cd -- "$1" 2>/dev/null && pwd -P) || refuse "no such folder: $1"
for name in aspc airspaced; do
    [ -x "$bin/$name" ] || refuse "missing binary $name in $1"
done
[ -z "${AIRSPACE_JOB_ID:-}" ] ||
    refuse 'AIRSPACE_JOB_ID is set; run this outside an airspace job'
python3 -I -c '
import socket, sys
probe = socket.socket()
probe.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
try:
    probe.bind(("127.0.0.1", int(sys.argv[1])))
except OSError:
    sys.exit(1)
' "$port" || refuse "port $port on 127.0.0.1 is taken"
for tool in node npm script unshare flock curl timeout; do
    command -v "$tool" >/dev/null || refuse "missing binary $tool"
done
chrome=${CHROME:-/usr/bin/google-chrome}
[ -x "$chrome" ] || refuse "missing binary $chrome (set CHROME)"

captures=$(cd -- "$(dirname -- "$0")" && pwd -P)
site=${captures%/*}
cache_root=${AIRSPACE_SITE_CACHE:-${site%/*}/target/site-cache}
case $cache_root in
    /*) ;;
    *) cache_root=$PWD/$cache_root ;;
esac
cache=$cache_root/captures
if ! cmp -s "$captures/package-lock.json" "$cache/package-lock.json" ||
    [ ! -d "$cache/node_modules/puppeteer-core" ]; then
    mkdir -p "$cache"
    cp "$captures/package.json" "$captures/package-lock.json" "$cache/"
    PUPPETEER_SKIP_DOWNLOAD=1 npm ci --prefix "$cache" --ignore-scripts --no-audit --no-fund >&2
fi
# A version manager's shim needs the real HOME, which the browser does not get.
node=$(node -p process.execPath)
unshare=$(command -v unshare)
script=$(command -v script)

real_user=$(id -un)
real_host=$(uname -n)
real_home=$HOME

# Not under TMPDIR: it can sit inside the home folder, and the captures print these paths.
work=$(mktemp -d /tmp/airspace-demo.XXXXXXXX)
work=$(cd -- "$work" && pwd -P)
for folder in home config state run tmp repos raw stage; do
    mkdir -m 700 "$work/$folder"
done
cp "$captures/machine.toml" "$work/machine.toml"
cp -R "$captures/repos/orders-api" "$captures/repos/storefront" "$work/repos/"
orders=$work/repos/orders-api
storefront=$work/repos/storefront
printf 'capture: demo folder %s\n' "$work"

# Replaces the calling shell, so that a background call's pid is the program's own.
demo() {
    exec env -i \
        PATH="$bin:/usr/local/bin:/usr/bin:/bin" \
        HOME="$work/home" \
        XDG_CONFIG_HOME="$work/config" \
        XDG_STATE_HOME="$work/home/state" \
        XDG_RUNTIME_DIR="$work/run" \
        TMPDIR="$work/tmp" \
        AIRSPACE_STATE_DIR="$work/state" \
        AIRSPACE_SOCKET="$work/run/aspc.sock" \
        AIRSPACE_CONFIG="$work/machine.toml" \
        LANG=C.UTF-8 \
        SHELL=/bin/sh \
        TERM=xterm-256color \
        "$@"
}

aspc() (demo timeout 10 aspc --no-local "$@")

daemon_pid=
client_pids=
isolated=

# Give a process this script started ten seconds to leave before killing it.
stop_pid() {
    kill "$1" 2>/dev/null || true
    tries=0
    while kill -0 "$1" 2>/dev/null && [ "$tries" -lt 50 ]; do
        sleep 0.2
        tries=$((tries + 1))
    done
    kill -KILL "$1" 2>/dev/null || true
    wait "$1" 2>/dev/null || true
}

request_ids() {
    aspc --json status | python3 -I -c '
import json, sys
status = json.load(sys.stdin)
print(*sorted({row["id"] for key in ("gates", "queued", "running") for row in status[key]}))
'
}

cancel_all() {
    tries=0
    while [ "$tries" -lt 40 ]; do
        ids=$(request_ids) || return 1
        [ -n "$ids" ] || return 0
        for id in $ids; do
            aspc cancel "$id" >/dev/null 2>&1 || true
        done
        sleep 0.2
        tries=$((tries + 1))
    done
    return 1
}

cleanup() {
    result=$?
    trap '' INT TERM HUP
    set +e
    # A client still connecting must be gone before the last cancellation.
    for pid in $client_pids; do
        stop_pid "$pid"
    done
    if [ -n "$isolated" ] && kill -0 "$daemon_pid" 2>/dev/null; then
        if ! cancel_all; then
            printf 'capture: could not cancel every demo request\n' >&2
            [ "$result" -ne 0 ] || result=1
        fi
    fi
    [ -z "$daemon_pid" ] || stop_pid "$daemon_pid"
    printf 'capture: demo folder left at %s\n' "$work"
    exit "$result"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP

# The dashboard prints the host's name, so the daemon gets its own. $0 expands in the inner shell.
# shellcheck disable=SC2016
(demo "$unshare" --user --map-current-user --keep-caps --uts \
    sh -c 'hostname workstation && exec "$0"' "$bin/airspaced") >"$work/daemon.log" 2>&1 &
daemon_pid=$!

tries=0
until [ -S "$work/run/aspc.sock" ] && grep -q "dashboard ${url%/}" "$work/daemon.log" &&
    aspc status >/dev/null 2>&1; do
    if ! kill -0 "$daemon_pid" 2>/dev/null || [ "$tries" -ge 75 ]; then
        cat "$work/daemon.log" >&2
        fail 'the demo daemon did not start'
    fi
    sleep 0.2
    tries=$((tries + 1))
done

host=$(aspc --json status |
    python3 -I -c 'import json, sys; print(json.load(sys.stdin)["host"]["name"])')
[ "$host" = workstation ] || fail 'the demo daemon is not isolated'
isolated=yes

mkfifo "$work/input"
# Held open so that script never sees end of input and echoes it into the recording.
exec 3<>"$work/input"

# record ID FOLDER 'aspc ARGS': run it on a 96 column terminal and convert what it printed.
record() {
    (cd "$2" && demo timeout 90 "$script" -qefc "stty cols 96 rows 1000 && exec $3" /dev/null) \
        <&3 >"$work/raw/$1" || {
        cat "$work/raw/$1" >&2
        fail "$1: the command failed"
    }
    python3 -B "$captures/ansi.py" "$work/raw/$1" "$work/stage/$1.html" "$work/stage/$1.txt"
}

record guard "$orders" 'aspc --no-local gate check --guard write'
grep -q 'checks/unit/invoice-numbers.sh' "$orders/airspace.serial.toml" 2>/dev/null || {
    cat "$work/stage/guard.txt" >&2
    fail 'the guard did not propose the unit that fails beside another shard'
}

aspc hold threads 4 --purpose video-call --for 1h >/dev/null
(cd "$orders" && demo aspc --no-local gate final --client claude-code --deadline 4m) \
    >"$work/final.log" 2>&1 3>&- &
client_pids="$client_pids $!"
(cd "$storefront" && demo aspc --no-local gate e2e --client codex --deadline 4m) \
    >"$work/e2e.log" 2>&1 3>&- &
client_pids="$client_pids $!"

# Prints the id of the waiting gate once the scene is as the captions describe it.
scene() {
    aspc --json status | python3 -I -c '
import json, sys
status = json.load(sys.stdin)
gates = {gate["client"]: gate["id"] for gate in status["gates"] if gate["state"] == "running"}
running = sorted(entry.get("step") for entry in status["running"])
needs = [(entry["need"]["kind"], entry["need"].get("name")) for entry in status["queued"]]
if (set(gates) != {"claude-code", "codex"} or running != ["e2e", "e2e", "integration"]
        or needs != [("resource", "database")]):
    sys.exit(1)
print(gates["claude-code"])
'
}

tries=0
until waiting=$(scene); do
    if [ "$tries" -ge 100 ]; then
        aspc status >&2 || true
        cat "$work/final.log" "$work/e2e.log" >&2
        fail 'the demo gates did not reach one running pair with a database wait'
    fi
    sleep 0.3
    tries=$((tries + 1))
done

record status "$orders" 'aspc --no-local status'
record why "$orders" "aspc --no-local why $waiting"
aspc --json status >"$work/status.json"
token=$(aspc dashboard token)

shot() (
    export HOME="$work/home" XDG_CONFIG_HOME="$work/config" XDG_STATE_HOME="$work/home/state"
    export XDG_RUNTIME_DIR="$work/run" TMPDIR="$work/tmp" CHROME="$chrome"
    export AIRSPACE_SITE_CACHE="$cache_root" AIRSPACE_DASHBOARD_TOKEN="$token"
    exec timeout 60 "$node" "$captures/shot.mjs" --url "$url" --size "$2" --scheme dark \
        --scale 2 --type webp --out "$work/stage/$1.webp"
)
shot now 1280x800 >"$work/stage/now.page"
shot now-phone 390x844 >"$work/stage/now-phone.page"
scene >/dev/null || fail 'the scene changed while it was being captured'

for id in now now-phone; do
    size=$(wc -c <"$work/stage/$id.webp")
    [ "$size" -lt 90000 ] || fail "$id: the image is $size bytes, over 90000"
done

REAL_USER=$real_user REAL_HOST=$real_host REAL_HOME=$real_home python3 -I - "$work/stage" <<'PY' || exit 1
import os
import sys
from pathlib import Path

stage = Path(sys.argv[1])
private = [os.environ[name] for name in ("REAL_USER", "REAL_HOST", "REAL_HOME")]
private += [os.environ["REAL_HOST"].split(".")[0], "/home/"]
files = [(name, f"{name}.{kind}") for name in ("guard", "status", "why") for kind in ("html", "txt")]
files += [(name, f"{name}.page") for name in ("now", "now-phone")]
for capture, file in files:
    text = (stage / file).read_text(encoding="utf-8")
    if any(needle and needle in text for needle in private):
        sys.exit(f"capture: private text in {capture}")
PY

python3 -I - "$work" <<'PY'
import html
import json
import re
import sys
from pathlib import Path

work = Path(sys.argv[1])
status = json.loads((work / "status.json").read_text())
threads = status["host"]["threads"]
held = sum(hold["threads"] for hold in status["holds"]["threads"])
running = len(status["running"])


def lines(capture):
    return (work / "stage" / f"{capture}.txt").read_text().splitlines()


def free_on_page(capture):
    page = html.unescape((work / "stage" / f"{capture}.page").read_text())
    return int(re.search(rf"{threads} threads: [^\"]*?(\d+) free\.", page)[1])


# Read from the text shown: a later status query can report a different count.
idle = int(re.search(r"(\d+) idle ", "\n".join(lines("status")))[1])
guard_summary = re.search(r"(\d+)/(\d+) steps passed", "\n".join(lines("guard")))
waits = int(re.match(r"(\d+) wait records?", lines("why")[0])[1])
captures = [
    ("guard", "terminal",
     "Demo data. Look for the unit that failed beside another shard and then passed when run alone.",
     "Terminal output of the orders-api check gate. checks/unit/invoice-numbers.sh fails in "
     "parallel, passes alone and becomes a serial proposal; the gate passes with "
     f"{guard_summary[1]} of {guard_summary[2]} steps."),
    ("status", "terminal",
     "Demo data. Look at the queued line, which names the waiting shard and the resource it needs.",
     f"Output of aspc status on a {threads}-thread host named workstation: {running} shards "
     f"running, {held} threads held for video-call, {idle} threads idle, and "
     "1 orders-api integration shard waiting for the database."),
    ("why", "terminal",
     "Demo data. Each wait record says when the gate waited and names the database as the reason.",
     f"Output of aspc why for the orders-api gate: {waits} wait record{'s' * (waits != 1)} "
     "naming the database resource, with queue position, busy threads and available memory."),
    ("now", "image",
     "Demo data. Look at the waiting row, where one shard waits for the database while two gates run.",
     "The dashboard's Now page: the orders-api and storefront gates running, one orders-api shard "
     f"waiting for the database, {free_on_page('now')} of {threads} threads free and {held} held "
     "for video-call."),
    ("now-phone", "image",
     "Demo data. Look at how the Now page fits its running work onto a phone screen.",
     "The dashboard's Now page at phone width: the orders-api and storefront gates running, one "
     f"orders-api shard waiting for the database, {free_on_page('now-phone')} of {threads} threads "
     f"free and {held} held for video-call."),
]
sizes = {"now": (2560, 1600), "now-phone": (780, 1688)}
entries = []
for capture, kind, caption, alt in captures:
    fields = {"id": capture, "kind": kind}
    fields["file"] = f"img/{capture}.webp" if kind == "image" else f"captures/{capture}"
    if kind == "image":
        fields["width"], fields["height"] = sizes[capture]
    fields |= {"caption": caption, "alt": alt}
    body = "".join(f"{key} = {json.dumps(value, ensure_ascii=False)}\n" for key, value in fields.items())
    entries.append(f"[[capture]]\n{body}")
(work / "stage" / "captures.toml").write_text("\n".join(entries), encoding="utf-8")
PY

mkdir -p "$site/data/captures" "$site/static/img"
for id in guard status why; do
    cp "$work/stage/$id.html" "$work/stage/$id.txt" "$site/data/captures/"
done
cp "$work/stage/now.webp" "$work/stage/now-phone.webp" "$site/static/img/"
cp "$work/stage/captures.toml" "$site/data/captures.toml"
printf 'capture: wrote 5 captures and %s\n' "$site/data/captures.toml"
