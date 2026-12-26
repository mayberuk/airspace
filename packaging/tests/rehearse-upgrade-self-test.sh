#!/usr/bin/env bash
# Runs rehearse-upgrade.sh against a stand-in user manager, with the debug binaries in both roles.
# Nothing here reaches the real manager: the runtime folder is private.
# Functions taken from the script by eval read variables and stubs that shellcheck cannot see used.
# shellcheck disable=SC2016,SC2034,SC2329
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
pkg=$(dirname "$here")
if ! bwrap_error=$(bwrap --die-with-parent --unshare-pid --unshare-net --unshare-ipc \
  --ro-bind / / --proc /proc --dev /dev --tmpfs /run true 2>&1); then
  echo "rehearse-upgrade-self-test.sh: needs bwrap (package bubblewrap), allowed to make namespaces: $bwrap_error" >&2
  exit 1
fi
bin=${CARGO_TARGET_DIR:-$(dirname "$pkg")/target}/debug
for name in aspc airspaced; do
  [ -x "$bin/$name" ] || {
    echo "rehearse-upgrade-self-test.sh: build first; $bin/$name is missing" >&2
    exit 1
  }
done

t=$(mktemp -d)
stand=$t/stand
mkdir -p "$stand" "$t/run/systemd/user" "$t/tmp" "$t/home" "$t/old"
unset DBUS_SESSION_BUS_ADDRESS NOTIFY_SOCKET "${!AIRSPACE_@}"
export XDG_RUNTIME_DIR=$t/run

failures=0
fail() {
  echo "FAIL: $*" >&2
  failures=$((failures + 1))
}
expect_eq() {
  local name=$1 expected=$2 actual=$3
  if [ "$expected" != "$actual" ]; then
    fail "$name"
    diff <(printf '%s\n' "$expected") <(printf '%s\n' "$actual") >&2 || true
  fi
}

# Runs units as plain processes, keeps their passed descriptors over a restart as the real
# manager does, and refuses every name but the rehearsal's.
cat >"$stand/stand.py" <<'PY'
import array, fcntl, glob, json, os, re, shlex, signal, socket, subprocess, sys, threading, traceback

base = os.path.dirname(os.path.abspath(__file__))
control = os.path.join(base, "control.sock")

def run_unit(fds, argv):
    high = [fcntl.fcntl(fd, fcntl.F_DUPFD, 200) for fd in json.loads(fds)]
    for place, fd in enumerate(high, 3):
        os.dup2(fd, place)
    if high:
        os.environ["LISTEN_PID"] = str(os.getpid())
    os.execv(argv[0], argv)

def client(argv):
    with socket.socket(socket.AF_UNIX) as conn:
        conn.connect(control)
        conn.sendall(json.dumps(argv).encode())
        conn.shutdown(socket.SHUT_WR)
        code, out = json.loads(conn.makefile().read())
    sys.stdout.write(out)
    sys.exit(code)

class Unit:
    def __init__(self, name):
        self.name, self.proc, self.stopped, self.store = name, None, False, []
        self.ready = threading.Event()
        self.notify = os.path.join(base, "n-" + name)
        inbox = socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM)
        inbox.bind(self.notify)
        self.table()
        threading.Thread(target=self.listen, args=(inbox,), daemon=True).start()

    def table(self):
        rows = ["FDNAME TYPE DEVNO INODE RDEVNO PATH FLAGS"]
        rows += [f"{name} reg 0:1 {os.fstat(fd).st_ino} - - -" for name, fd in self.store]
        path = os.path.join(base, "fdstore-" + self.name)
        with open(path + ".new", "w") as file:
            file.write("\n".join(rows if self.store else []) + "\n")
        os.replace(path + ".new", path)

    def listen(self, inbox):
        while True:
            data, extra, _, _ = inbox.recvmsg(65536, socket.CMSG_SPACE(253 * 4))
            fds = array.array("i")
            for level, kind, raw in extra:
                if level == socket.SOL_SOCKET and kind == socket.SCM_RIGHTS:
                    fds.frombytes(raw[: len(raw) - len(raw) % 4])
            said = dict(line.split("=", 1) for line in data.decode().split("\n") if "=" in line)
            if said.get("FDSTORE") == "1":
                self.store += [(said.get("FDNAME", "stored"), fd) for fd in fds]
                fds = []
            if said.get("FDSTOREREMOVE") == "1":
                for name, fd in [e for e in self.store if e[0] == said.get("FDNAME")]:
                    self.store.remove((name, fd))
                    os.close(fd)
            self.table()
            for fd in fds:
                os.close(fd)
            if said.get("READY") == "1":
                self.ready.set()

    def settings(self):
        manager = os.path.join(os.environ["XDG_RUNTIME_DIR"], "systemd/user")
        found = {"ExecStart": [], "Environment": [], "UnsetEnvironment": [], "Wants": []}
        files = [os.path.join(manager, self.name)]
        files += sorted(glob.glob(os.path.join(manager, self.name + ".d", "*.conf")))
        for path in files:
            if not os.path.exists(path):
                continue
            for line in open(path):
                key, eq, value = line.strip().partition("=")
                if not eq:
                    continue
                if key not in ("ExecStart", "Environment", "UnsetEnvironment", "Wants"):
                    found[key] = value
                elif value:
                    found[key] += shlex.split(value)
                else:
                    found[key] = []
        return found if os.path.exists(files[0]) else None

    def state(self):
        if self.proc is None or self.stopped:
            return "inactive"
        status = self.proc.poll()
        return "active" if status is None else "failed" if status else "inactive"

    def start(self):
        if self.state() == "active":
            return 0
        settings = self.settings()
        if settings is None:
            return 5
        for wanted in settings["Wants"]:
            if allowed(wanted) and unit(wanted).settings() is not None:
                unit(wanted).start()
        env = {k: v for k, v in os.environ.items() if not k.startswith("AIRSPACE_")}
        env.update(item.split("=", 1) for item in settings["Environment"])
        for key in settings["UnsetEnvironment"]:
            env.pop(key, None)
        if settings.get("RuntimeDirectory"):
            runtime = os.path.join(os.environ["XDG_RUNTIME_DIR"], settings["RuntimeDirectory"])
            os.makedirs(runtime, exist_ok=True)
        notify = settings.get("Type") == "notify"
        fds = [fd for _, fd in self.store] if notify else []
        if notify:
            table = os.path.join(base, "fdstore-" + self.name)
            env.update(NOTIFY_SOCKET=self.notify, FDSTORE="2048", STAND_TABLE=table)
        if fds:
            env.update(LISTEN_FDS=str(len(fds)), LISTEN_FDNAMES=":".join(n for n, _ in self.store))
        self.ready.clear()
        with open(os.path.join(base, self.name + ".log"), "ab") as log:
            self.proc = subprocess.Popen(
                [sys.executable, "-I", __file__, "exec", json.dumps(fds), *settings["ExecStart"]],
                env=env, pass_fds=fds, stdin=subprocess.DEVNULL, stdout=log, stderr=log,
                start_new_session=True,
            )
        self.stopped = False
        if notify:
            for _ in range(300):
                if self.ready.wait(0.1) or self.proc.poll() is not None:
                    break
            if not self.ready.is_set():
                self.proc.kill()
                self.proc.wait()
                return 1
        return 0

    def stop(self):
        settings = self.settings()
        if settings and settings.get("RefuseManualStop") == "yes":
            return 1
        self.end()
        return 0

    def end(self):
        if self.proc and self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(30)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait()
        self.stopped = True

units = {}

def allowed(name):
    return re.fullmatch(r"airspace-r[0-9]+(-jobs)?\.service", name) is not None

def unit(name):
    if name not in units:
        units[name] = Unit(name)
    return units[name]

def answer(argv):
    with open(os.path.join(base, "calls"), "a") as log:
        log.write(" ".join(argv) + "\n")
    words, prop = [], None
    args = iter(argv)
    for arg in args:
        if arg == "-p":
            prop = next(args)
        elif arg not in ("--user", "--value", "--"):
            words.append(arg)
    if "--user" not in argv or not words:
        return 64, ""
    verb, names = words[0], words[1:]
    if verb == "daemon-reload":
        return 0, ""
    if not names or not all(map(allowed, names)):
        return 97, ""
    if verb == "show":
        one = unit(names[0])
        if prop == "LoadState":
            taken = os.path.exists(os.path.join(base, "every-unit-exists"))
            return 0, ("loaded" if taken or one.settings() is not None else "not-found") + "\n"
        if prop == "ActiveState":
            return 0, one.state() + "\n"
        if prop == "MainPID":
            return 0, f"{one.proc.pid if one.state() == 'active' else 0}\n"
        return 0, "\n"
    if verb == "reset-failed":
        for name in names:
            if unit(name).state() == "failed":
                unit(name).stopped = True
        return 0, ""
    code = 0
    for name in names:
        if verb in ("stop", "restart"):
            code = code or unit(name).stop()
        if verb in ("start", "restart"):
            code = code or unit(name).start()
    return (code, "") if verb in ("start", "stop", "restart") else (64, "")

def keep():
    def leave(*_):
        for one in units.values():
            one.end()
        os._exit(0)
    signal.signal(signal.SIGTERM, leave)
    server = socket.socket(socket.AF_UNIX)
    server.bind(control)
    server.listen()
    while True:
        conn, _ = server.accept()
        with conn:
            try:
                code, out = answer(json.loads(conn.makefile().read()))
            except Exception:
                traceback.print_exc()
                code, out = 70, ""
            conn.sendall(json.dumps([code, out]).encode())

if sys.argv[1] == "exec":
    run_unit(sys.argv[2], sys.argv[3:])
elif sys.argv[1] == "ctl":
    client(sys.argv[2:])
else:
    keep()
PY
printf '#!/bin/sh\nexec python3 -I %q ctl "$@"\n' "$stand/stand.py" >"$stand/systemctl"
# The daemon names the unit of its own cgroup, which here is the caller's, so the table is told apart
# by the environment the stand-in gave the daemon.
printf '#!/bin/sh\ncat "$STAND_TABLE"\n' >"$stand/systemd-analyze"
chmod +x "$stand/systemctl" "$stand/systemd-analyze"
export PATH=$stand:$PATH

# The text of one function of the script, to run it without a rehearsal.
body() {
  sed -n "/^$1() {\$/,/^}\$/p" "$here/rehearse-upgrade.sh"
}

# $1 whether a live daemon exists; the rest changes the source, which is the working folder.
compare() (
  live_daemon=$1
  shift
  folder=$(mktemp -d "$t/compare.XXXXXX")
  source_state=$folder/source work=$folder tag=rehearsal-1
  mkdir -p "$source_state/instances" "$source_state/runs"
  cd "$source_state"
  for name in daemon.json estimates.json ledger.jsonl instances/db.json .airspace-7-1.tmp; do
    echo old >"$name"
  done
  eval "$(body snapshot)"
  eval "$(body source_unchanged)"
  snapshot "$work/source.before"
  eval "$*"
  status=0
  source_unchanged || status=$?
  echo "exit $status"
)
# Renaming out of the source takes a file from it.
take() {
  local name
  for name in "$@"; do mv -- "$name" "$(mktemp "$t/taken.XXXXXX")"; done
}

expect_eq "what a live daemon does to its own files is excused" \
  "note: the live daemon removed .airspace-7-1.tmp
note: the live daemon wrote estimates.json
note: the live daemon removed instances/db.json
note: the live daemon wrote ledger.jsonl
note: the live daemon wrote runs/job.log
exit 0" "$(compare 1 'take .airspace-7-1.tmp instances/db.json; echo more >>ledger.jsonl
  echo newer-estimate >estimates.json; echo out >runs/job.log')"
expect_eq "other changes beside a live daemon fail" \
  "note: changed in the source: daemon.json
note: changed in the source: estimates.json
note: changed in the source: ledger.jsonl
note: changed in the source: stray
exit 1" "$(compare 1 'echo newer-daemon >daemon.json; take estimates.json; : >ledger.jsonl; : >stray')"
expect_eq "the rehearsal's own files are not excused" \
  "note: changed in the source: instances/db.json
note: changed in the source: runs/rehearsal-1-old
exit 1" "$(compare 1 'echo rehearsal-1 >instances/db.json; : >runs/rehearsal-1-old')"
expect_eq "without a live daemon nothing closed is excused" \
  "note: changed in the source: instances/db.json
note: changed in the source: ledger.jsonl
exit 1" "$(compare 0 'take instances/db.json; echo more >>ledger.jsonl')"
expect_eq "a file held open for writing is excused" \
  "note: the live daemon wrote held
exit 0" "$(compare 0 'exec 9>held; echo x >&9')"

mkdir "$t/locked"
: >"$t/locked/engine.lock"
locked() (
  eval "$(body daemon_holds)"
  if daemon_holds "$t/locked"; then echo held; else echo free; fi
)
expect_eq "a lock nobody has open shows no daemon" free "$(locked)"
expect_eq "an open lock shows a daemon" held "$(exec 9<>"$t/locked/engine.lock" && locked)"

# $1 the limit in seconds, $2 what the stand-in upgrade does with TERM.
torn_down() (
  d=$(mktemp -d "$t/teardown.XXXXXX")
  shm=$d manager=$d/manager runtime=$d/run installed=1 upgrade_end_limit=$1
  unit=airspace-r$$.service holder=airspace-r$$-jobs.service
  mkdir -p "$manager" "$runtime/airspace-r$$"
  systemctl() {
    [ "$2" = stop ] || return 0
    local seen="not ended"
    [ ! -e "$d/upgrade" ] || seen=ended
    echo "stop, upgrade $seen" >>"$d/calls"
  }
  eval "$(body upgrade_held)"
  eval "$(body end_upgrade)"
  eval "$(body teardown)"
  # Bounded and off the output, so that a teardown that leaves it running fails and does not hang.
  bash -c "trap '$2' TERM; : >\"\$0/ready\"; for _ in {1..200}; do sleep 0.1; done" "$d" >/dev/null &
  upgrade_pid=$!
  child=$upgrade_pid
  until [ -e "$d/ready" ]; do sleep 0.1; done
  teardown
  cat "$d/calls"
  if kill -0 "$child" 2>/dev/null; then echo "upgrade still runs"; fi
  echo "runtime folders left: $(find "$runtime" -mindepth 1 | wc -l)"
)
expect_eq "teardown waits for an upgrade that goes on after TERM" \
  "note: waiting for the upgrade to end
stop, upgrade ended
runtime folders left: 0" "$(torn_down 30 'sleep 1; echo ended >"$0/upgrade"; exit')"
expect_eq "teardown kills an upgrade that outlasts the limit" \
  "note: waiting for the upgrade to end
note: the upgrade did not end in 1s and is killed
stop, upgrade not ended
runtime folders left: 0" "$(torn_down 1 :)"

python3 -I "$stand/stand.py" keep &
keeper=$!
seeded_job=
seeded_fifo=
finish() {
  [ -z "$seeded_job" ] || echo 1<>"$seeded_fifo"
  kill "$keeper" 2>/dev/null || true
  wait "$keeper" 2>/dev/null || true
}
trap finish EXIT
for ((try = 0; try < 100; try++)); do
  [ -S "$stand/control.sock" ] && break
  sleep 0.1
done

cp "$bin/aspc" "$bin/airspaced" "$t/old/"
commit=$(HOME=$t/home AIRSPACE_SOCKET=$t/none.sock "$bin/aspc" version --json |
  python3 -I -c 'import json,sys; print(json.load(sys.stdin)["commit"])')

# Writes the manifest for the files in bundle folder $1.
manifest() {
  python3 -I - "$1" "$commit" <<'PY'
import hashlib, json, os, sys
folder, commit = sys.argv[1:]
names = ["bin/aspc", "bin/airspaced", "units/airspace.service", "units/airspace-jobs.service",
         "install.sh", "uninstall.sh"]
files = {n: hashlib.sha256(open(os.path.join(folder, n), "rb").read()).hexdigest() for n in names}
with open(os.path.join(folder, "MANIFEST.json"), "w") as out:
    json.dump({"format": 1, "commit": commit, "version": "0.1.0", "files": files,
               "restart_safe": True, "state_epoch": 1, "shim_proto": 1, "inputs_format": 1}, out)
PY
}
make_bundle() {
  mkdir -p "$1/bin" "$1/units"
  cp "$bin/aspc" "$bin/airspaced" "$1/bin/"
  cp "$pkg/airspace.service" "$pkg/airspace-jobs.service" "$1/units/"
  cp "$pkg/install.sh" "$pkg/uninstall.sh" "$1/"
  manifest "$1"
}
make_bundle "$t/bundle"

# Sets $status, $lines (one per check) and leaves the whole output in $t/out and $t/err.
rehearse() {
  status=0
  TMPDIR=${rehearse_tmp:-$t/tmp} HOME=${rehearse_home:-$t/home} timeout --kill-after=30 600 \
    bash "$here/rehearse-upgrade.sh" --old-bin "$t/old" --old-unit "$pkg/airspace.service" \
    --bundle "$1" --state "$2" "${@:3}" >"$t/out" 2>"$t/err" || status=$?
  lines=$(grep -E '^(PASS|FAIL|SKIP) ' "$t/out") || lines=
}
show_output() {
  sed 's/^/  | /' "$t/out" "$t/err" >&2
}
no_unit_left() {
  expect_eq "$1: no unit is left in the manager" "" "$(find "$t/run/systemd/user" -mindepth 1)"
  expect_eq "$1: no runtime folder is left" "" \
    "$(find "$t/run" -maxdepth 1 -type d -name 'airspace-r*')"
}

before_switch="PASS copied the state folder
PASS the old version closed the copy's unfinished work and leases
PASS the old version starts on the copy and answers
PASS a job and a gate ran on the old version
PASS the bundle imported and the old install was kept as legacy
PASS upgrade waits while a job runs
SKIP a process left in the old job group holds the switch back and is named (no job group here)
PASS the job on the old version ended with its own code
SKIP a run from a client that connected during close-off finished before the switch (the old version is blocked, not closed off)"
whole="$before_switch
PASS upgrade switched to the new version
PASS version reports the new commit
PASS doctor reports no new failure
PASS report totals are unchanged by the switch
SKIP enforcement is not downgraded (it was already advisory)
SKIP jobs run in the holder's groups (no job group here)
PASS a request waits in the queue
PASS the new version restarts
PASS a run, a shard and a queued request came through the restart
PASS the holder kept its process across the restart
PASS a return to the old version is held back while a job runs
PASS the job that held the return back ended with its own code
PASS returned to the old version
PASS the old version opens the new state and reports the same history
PASS a job ran after the return
PASS went forward again
PASS a job ran on the new version again
PASS the source state folder was not written"

mkdir "$t/empty"
rehearse "$t/bundle" "$t/empty" --agreed
expect_eq "an empty state folder: exits 0" 0 "$status"
expect_eq "an empty state folder: every check" "$whole" "$lines"
expect_eq "an empty state folder stays empty" "" "$(find "$t/empty" -mindepth 1)"
no_unit_left "an empty state folder"
[ "$status" -eq 0 ] || show_output

# A gate from years back stays in the totals, so that none can age out between two readings.
mkdir -p "$t/aged/state" "$t/aged/repo"
printf '%s\n' '[cpu]' 'headroom_threads = 0' '[dashboard]' 'enabled = false' \
  '[enforcement]' 'conflicts = []' >"$t/aged/machine.toml"
aged_env=(HOME="$t/home" AIRSPACE_STATE_DIR="$t/aged/state" AIRSPACE_SOCKET="$t/aged/sock"
  AIRSPACE_CONFIG="$t/aged/machine.toml")
env "${aged_env[@]}" "$bin/airspaced" >"$t/aged/daemon.log" 2>&1 &
aged_daemon=$!
for ((try = 0; try < 100; try++)); do
  [ -S "$t/aged/sock" ] && break
  sleep 0.1
done
env "${aged_env[@]}" "$bin/aspc" gate --no-local --repo "$t/aged/repo" -- true \
  >"$t/aged/client.log" 2>&1
kill -TERM "$aged_daemon"
wait "$aged_daemon" || true
sed -i -E 's/"ts":"[0-9]{4}-/"ts":"2020-/g' "$t/aged/state/ledger.jsonl"
gates() {
  python3 -I -c 'import json,sys; print(json.load(sys.stdin)["gates"]["count"])'
}
aged_totals() (
  aspc() { env "${aged_env[@]}" "$bin/aspc" "$@"; }
  eval "$(sed -n '/^field() /p' "$here/rehearse-upgrade.sh")"
  eval "$(body totals)"
  totals gates | gates
)
expect_eq "the seeded gate is older than the report's default period" 0 \
  "$(env "${aged_env[@]}" "$bin/aspc" report --json | gates)"
expect_eq "the totals count a gate of any age" 1 "$(aged_totals)"

# A state folder left by a daemon that was killed while a job ran: the job is still alive, and
# only the copy may forget it.
mkdir -p "$t/seeded" "$t/seed"
seeded_fifo=$t/seed/fifo
mkfifo "$seeded_fifo"
printf '%s\n' '[cpu]' 'headroom_threads = 0' '[dashboard]' 'enabled = false' \
  '[enforcement]' 'conflicts = []' >"$t/seed/machine.toml"
seed_env=(HOME="$t/home" AIRSPACE_STATE_DIR="$t/seeded" AIRSPACE_SOCKET="$t/seed/sock"
  AIRSPACE_CONFIG="$t/seed/machine.toml")
env "${seed_env[@]}" "$bin/airspaced" >"$t/seed/daemon.log" 2>&1 &
seed_daemon=$!
for ((try = 0; try < 100; try++)); do
  [ -S "$t/seed/sock" ] && break
  sleep 0.1
done
env "${seed_env[@]}" "$bin/aspc" run --no-local --threads 1 --rejoin-for 1s -- \
  bash -c 'exec 9<>"$0"; echo $$ >"$0.pid"; read -rt 600 _ <&9' "$seeded_fifo" \
  >"$t/seed/client.log" 2>&1 &
seed_client=$!
for ((try = 0; try < 300; try++)); do
  [ -s "$seeded_fifo.pid" ] && break
  sleep 0.1
done
seeded_job=$(<"$seeded_fifo.pid")
kill -KILL "$seed_daemon"
wait "$seed_daemon" 2>/dev/null || true
wait "$seed_client" 2>/dev/null || true
listing() { find "$t/seeded" -type f -printf '%P %s %T@\n' | sort; }
seeded_before=$(listing)
rehearse "$t/bundle" "$t/seeded" --agreed
expect_eq "unfinished work: exits 0" 0 "$status"
expect_eq "unfinished work: every check" "$whole" "$lines"
expect_eq "unfinished work: the source is as it was" "$seeded_before" "$(listing)"
kill -0 "$seeded_job" 2>/dev/null || fail "unfinished work: the live job was signalled"
no_unit_left "unfinished work"
[ "$status" -eq 0 ] || show_output

rolled_back="$before_switch
FAIL upgrade switched to the new version
PASS the rollback left the old version running"
make_bundle "$t/broken"
printf '#!/bin/sh\nexit 1\n' >"$t/broken/bin/airspaced"
manifest "$t/broken"
mkdir "$t/empty-again"
rehearse "$t/broken" "$t/empty-again" --agreed
expect_eq "a new daemon that cannot start: exits 1" 1 "$status"
expect_eq "a new daemon that cannot start: the rollback is shown" "$rolled_back
PASS the source state folder was not written" "$lines"
grep -q '^note: upgrade: .*going back to legacy-' "$t/out" ||
  fail "a new daemon that cannot start: the upgrade's rollback message is not shown"
no_unit_left "a new daemon that cannot start"
[ "$status" -eq 1 ] || show_output

# The same broken daemon also writes into the source, which the last check must catch.
mkdir "$t/written"
printf '#!/bin/sh\necho x >%q\nexit 1\n' "$t/written/leak" >"$t/broken/bin/airspaced"
manifest "$t/broken"
rehearse "$t/broken" "$t/written" --agreed
expect_eq "a write to the source: exits 1" 1 "$status"
expect_eq "a write to the source: the last check fails" "$rolled_back
FAIL the source state folder was not written" "$lines"
grep -qxF "note: changed in the source: leak" "$t/out" || fail "the written file is not named"

# Refusals come before anything is made.
refused() {
  local name=$1 code=$2 says=$3
  expect_eq "$name: exits $code" "$code" "$status"
  grep -qF -- "$says" "$t/err" || fail "$name: the message does not say '$says': $(<"$t/err")"
  expect_eq "$name: no check ran" "" "$lines"
  no_unit_left "$name"
}
mkdir -p "$t/kept/tmp" "$t/live-home/.local/lib/airspace" "$t/refused-tmp" "$t/untouched"
: >"$stand/calls"
rehearse_tmp=$t/refused-tmp rehearse "$t/bundle" "$t/untouched"
refused "without --agreed" 64 "pass --agreed"
expect_eq "without --agreed: the manager is not asked" "" "$(<"$stand/calls")"
rehearse_tmp=$t/kept/tmp rehearse "$t/bundle" "$t/kept" --agreed
refused "a temporary folder inside the source" 65 "which is live"
rehearse_tmp=$t/live-home/.local/lib/airspace rehearse_home=$t/live-home \
  rehearse "$t/bundle" "$t/untouched" --agreed
refused "a temporary folder inside the live library" 65 "which is live"
expect_eq "a refusal leaves no folder behind" "" \
  "$(find "$t/kept/tmp" "$t/live-home/.local/lib/airspace" "$t/refused-tmp" -mindepth 1)"
: >"$stand/every-unit-exists"
rehearse_tmp=$t/refused-tmp rehearse "$t/bundle" "$t/untouched" --agreed
refused "a unit of that name" 65 "already exists"
expect_eq "a unit of that name: no folder is made" "" "$(find "$t/refused-tmp" -mindepth 1)"

if grep -E '(airspace|airspace-jobs)\.service' "$stand/calls"; then
  fail "the manager was asked about a live unit"
fi

if [ "$failures" -ne 0 ]; then
  echo "$failures check(s) failed; files are in $t" >&2
  exit 1
fi
echo "rehearse-upgrade-self-test: ok"
