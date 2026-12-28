#!/usr/bin/env bash
# Measures several agents testing one project at once: `pytest -n auto` against `aspc gate`.
set -euo pipefail

pytest_url=https://github.com/pytest-dev/pytest
pytest_tag=9.2.0
pytest_commit=ae1d0ff57b8bd4252da9ade7353523ac0ac73281
xdist_version=3.9.0

# The test of this script points these at fixtures.
proc=${BENCH_PROC:-/proc}
os_release=${BENCH_OS_RELEASE:-/etc/os-release}

usage() {
    echo 'usage: before-after.sh [--clones N] [--rounds N] [--declaration xdist|plain] [--socket PATH] [--keep]' >&2
    exit 64
}

clones=4
rounds=3
declaration=xdist
aspc_cmd=(aspc)
socket=
keep=
while [ $# -gt 0 ]; do
    case $1 in
    --clones | --rounds)
        [[ ${2-} =~ ^[1-9][0-9]*$ ]] || usage
        if [ "$1" = --clones ]; then clones=$2; else rounds=$2; fi
        shift 2
        ;;
    --declaration)
        case ${2-} in xdist | plain) declaration=$2 ;; *) usage ;; esac
        shift 2
        ;;
    --socket)
        case ${2-} in
            '' | --*) usage ;;
            /*) socket=$2 ;;
            *) socket=$PWD/${2#./} ;;
        esac
        aspc_cmd=(aspc --socket "$socket")
        shift 2
        ;;
    --keep)
        keep=1
        shift
        ;;
    *) usage ;;
    esac
done

required=(git python3 aspc)
[ "$declaration" = plain ] || required+=(flock)
for tool in "${required[@]}"; do
    command -v "$tool" >/dev/null 2>&1 || {
        echo "before-after: $tool is missing" >&2
        exit 2
    }
done
# Without --no-local, `aspc` answers from an in-process engine when there is no daemon.
answer=$("${aspc_cmd[@]}" status --no-local 2>&1) || {
    printf 'before-after: no airspace daemon: aspc status failed\n%s\n' "$answer" >&2
    exit 2
}

build=$("${aspc_cmd[@]}" version --no-local 2>&1) || {
    printf 'before-after: aspc version failed\n%s\n' "$build" >&2
    exit 2
}

work=$(mktemp -d)
pids=()
cleanup() {
    [ ${#pids[@]} -eq 0 ] || kill "${pids[@]}" 2>/dev/null || true
    if [ -n "$keep" ]; then
        echo "before-after: kept $work" >&2
    else
        rm -rf -- "${work:?}"
    fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

say() {
    echo "before-after: $*" >&2
}

# die REASON LOG. The work folder goes on exit, so the log it names is copied out first.
die() {
    local saved
    saved=$(mktemp "${TMPDIR:-/tmp}/before-after-XXXXXX.log")
    cp -- "$2" "$saved"
    say "$1; log: $saved"
    exit 1
}

mkdir -p "$work/tool" "$work/runs"
cat >"$work/tool/report.py" <<'PYTHON'
import json
import os
import re
import statistics
import sys
import xml.etree.ElementTree as ET
from collections import Counter
from decimal import Decimal
from pathlib import Path


def stop(reason):
    print(reason)
    sys.exit(1)


def check(kind, status, run):
    run = Path(run)
    if status not in (0, 1):
        stop(f"{'pytest' if kind == 'pytest' else 'aspc gate'} exited {status}")
    shards = 1
    alone = 0
    if kind == "gate":
        report = json.loads((run / "report.json").read_text())
        if report["outcome"] not in ("passed", "failed"):
            stop(f"the gate ended as {report['outcome']}")
        entries = [shard for step in report["steps"] for shard in step["shards"]]
        for shard in entries:
            if shard.get("exit_code") not in (0, 1):
                stop(f"a shard exited {shard.get('exit_code')}")
        shards = len(entries)
        alone = sum(len(step.get("guard", [])) for step in report["steps"])
    files = list((run / "junit").glob("*.xml"))
    if not shards or len(files) < shards:
        stop("a JUnit file is missing")
    failed = set()
    failed_files = []
    for file in files:
        for case in ET.parse(file).getroot().iter("testcase"):
            if case.find("failure") is not None or case.find("error") is not None:
                owner = case.get("classname")
                failed.add(f"{owner}::{case.get('name')}" if owner else case.get("name"))
                failed_files.append(file)
    if kind == "gate":
        # A rerun keeps its shard's number, so each exit 1 needs a file of its own.
        for number in sorted({shard["shard"] for shard in entries}):
            exited = sum(shard["shard"] == number and shard["exit_code"] == 1 for shard in entries)
            if exited > sum(file.name == f"{number}.xml" or file.name.startswith(f"shard-{number}-")
                            for file in set(failed_files)):
                stop(f"shard {number} exited 1 with no failed test")
    if status == 1 and not failed:
        stop("exited 1 with no failed test")
    (run / "result.json").write_text(json.dumps({"failed": sorted(failed), "alone": alone}))


def idle_waiting(path):
    def hourly(label):
        report = json.loads((path / f"history-{label}.json").read_text())
        rows = {}
        for row in report["hourly"]:
            # A daemon that records no reasons still records the waits for a thread.
            reasons = row.get("missed_starts")
            if reasons is None and "idle_waiting_ms" in row:
                reasons = {"cpu": row["idle_waiting_ms"]}
            if reasons is not None:
                rows[row["hour"]] = reasons
        return rows

    first, last = hourly("start"), hourly("end")
    if not last:
        return "unavailable"
    elapsed = Counter()
    for hour, reasons in last.items():
        for reason, ms in reasons.items():
            elapsed[reason] += max(0, ms - first.get(hour, {}).get(reason, 0))
    # Kept apart by reason: one stretch can count under several, so a sum would overstate it.
    return ", ".join(f"{reason} {ms / 1000:.3f} s" for reason, ms in sorted(elapsed.items()) if ms) or "0.000 s"


def render(work, clones, rounds, threads, memory_kib, distribution, user, host,
           airspace, python, pytest, tag, commit, xdist, declaration, private_socket):
    runs = Path(work) / "runs"

    def result(*parts):
        return json.loads(runs.joinpath(*parts, "result.json").read_text())

    alone = set()
    for n in ("1", "2"):
        alone.update(result(f"alone-{n}", "1")["failed"])

    def redact(name):
        home = os.environ.get("HOME", "")
        for path, label in ((os.path.realpath(work), "<work>"), (work, "<work>"), (home, "<home>")):
            if len(path) > 1:
                name = name.replace(path, label)
        for word, label in ((host, "<host>"), (host.split(".")[0], "<host>"), (user, "<user>")):
            if word:
                name = re.sub(rf"\b{re.escape(word)}\b", label, name)
        return name

    times = {"before": [], "after": []}
    failures = {"before": Counter(), "after": Counter()}
    rows = {}
    rerun = 0
    loads_alone = []
    for line in (runs / "times").read_text().splitlines():
        number, side, load, nanoseconds = line.split()
        if side == "alone":
            loads_alone.append(load)
            continue
        count = 0
        for clone in range(1, int(clones) + 1):
            outcome = result(f"round-{number}-{side}", str(clone))
            lost = set(outcome["failed"]) - alone
            failures[side].update(redact(name) for name in lost)
            count += len(lost)
            rerun += outcome["alone"]
        times[side].append(int(nanoseconds))
        row = rows.setdefault(number, {"first": side})
        marked_load = f"{load} (high)" if Decimal(load) * 4 > int(threads) else load
        row[side] = f"{seconds(int(nanoseconds))} | {marked_load} | {count}"
        if side == "after":
            row[side] += f" | {idle_waiting(runs / f'round-{number}-after')}"

    before = statistics.median(times["before"])
    after = statistics.median(times["after"])
    took = (f"The median round took {seconds(after)} with `aspc gate` "
            f"and {seconds(before)} with `pytest -n auto`")
    b, a = round(before / 1e9, 1), round(after / 1e9, 1)
    if a < b:
        verdict = f"**airspace was faster.** {took}, {round((b - a) / b * 100)}% less time."
    elif a > b:
        verdict = f"**`pytest -n auto` was faster.** {took}, {round((a - b) / b * 100)}% more time."
    else:
        verdict = f"**Neither side was faster.** {took}."

    total = int(clones) * int(rounds)

    def listed(side):
        found = [f"- `{name}`: {count} of {total} clone runs" for name, count in sorted(failures[side].items())]
        return found or ["- None."]

    daemon = "; ".join(re.sub(r" · pid \d+", "", line) for line in airspace.splitlines()[:2])
    workers = "one worker per shard" if declaration == "plain" else "1 to 8 workers per shard"
    repeat = f"bash bench/before-after.sh --clones {clones} --rounds {rounds}"
    if declaration == "plain":
        repeat += " --declaration plain"
    if private_socket:
        repeat += ' --socket "$AIRSPACE_SOCKET"'
    out = [
        "# `pytest -n auto` against `aspc gate`",
        "",
        f"{clones} agents test one project at once on one machine. The project is pytest {tag} "
        f"(commit {commit}), cloned {clones} times, each clone with its own virtual environment.",
        "",
        "- Before: every clone runs `python -m pytest -n auto` at the same time.",
        "- After: every clone runs `aspc gate tests` at the same time, on the same test files with "
        f"the `{declaration}` declaration ({workers}).",
        "",
        verdict,
        "",
        "## Rounds",
        "",
        "| Round | First | Before | Load | Load-only failures | After | Load | Load-only failures | Idle while waiting |",
        "|---|---|---|---|---|---|---|---|---|",
        *[f"| {number} | {row['first']} | {row['before']} | {row['after']} |" for number, row in rows.items()],
        f"| Median | | {seconds(before)} | | | {seconds(after)} | | | |",
        "",
        "A time runs from the first start to the last end. Load is the 1-minute load average just "
        "before the run. High means it exceeded a quarter of the machine's threads. Idle time "
        "comes from the daemon's recorded waits, by reason, in each after batch and depends on when the "
        "daemon writes its history.",
        "",
        "## Load-only failures",
        "",
        "A test counts here when it failed in a round and in neither run alone. Tests that failed "
        f"alone and are left out: {len(alone)}. Load before the two runs alone: {', '.join(loads_alone)}.",
        "",
        "Before, `pytest -n auto`:",
        "",
        *listed("before"),
        "",
        "After, `aspc gate tests`:",
        "",
        *listed("after"),
        "",
        f"Test files that airspace ran again on their own, over all clones and rounds: {rerun}.",
        "",
        "## Machine and versions",
        "",
        f"- Processor threads: {threads}",
        f"- Memory: {int(memory_kib) / 1048576:.1f} GiB",
        f"- Distribution: {distribution}",
        f"- airspace: {daemon}",
        f"- Python: {python.removeprefix('Python ')}",
        f"- pytest: {pytest.removeprefix('pytest ')}, with pytest-xdist {xdist}",
        "",
        "## Repeat it",
        "",
        f"    {repeat}",
        "",
        "## Limits",
        "",
        "- One machine and one project. Another machine or project can give another result.",
        "- The clones are new to airspace, so it has no timing history for them when the first "
        "round starts.",
        "- Other work on the machine slows both sides. The load columns show how busy it was.",
        "- airspace ran with this machine's own settings.",
    ]
    print("\n".join(out))


def seconds(nanoseconds):
    return f"{nanoseconds / 1e9:.1f} s"


if sys.argv[1] == "check":
    try:
        check(sys.argv[2], int(sys.argv[3]), sys.argv[4])
    except (OSError, ValueError, KeyError, ET.ParseError):
        stop("a result file cannot be read")
else:
    render(*sys.argv[2:])
PYTHON

setup_log=$work/setup.log
: >"$setup_log"
# quiet COMMAND... runs one setup command into the setup log.
quiet() {
    "$@" >>"$setup_log" 2>&1 || die "setup failed at ${1##*/}" "$setup_log"
}

at_pinned_commit() {
    local head
    head=$(git -C "$1" rev-parse HEAD 2>>"$setup_log") || die 'setup failed at git' "$setup_log"
    [ "$head" = "$pytest_commit" ] || {
        echo "HEAD is $head" >>"$setup_log"
        die "a clone of pytest $pytest_tag is not at commit $pytest_commit" "$setup_log"
    }
}

say "cloning pytest $pytest_tag"
quiet git -c advice.detachedHead=false clone --branch "$pytest_tag" "$pytest_url" "$work/source"
at_pinned_commit "$work/source"

all_clones=()
for ((i = 1; i <= clones; i++)); do
    all_clones+=("$i")
    say "preparing clone $i of $clones"
    quiet git -c advice.detachedHead=false clone "$work/source" "$work/clone-$i/repo"
    at_pinned_commit "$work/clone-$i/repo"
    quiet python3 -m venv "$work/clone-$i/venv"
    quiet "$work/clone-$i/venv/bin/python" -m pip install -e "$work/clone-$i/repo[dev]" \
        "pytest-xdist==$xdist_version"
done

# What `pytest -n auto` collects at the pinned tag: its python_files and doctest files, outside its
# norecursedirs. `testing/**/test_*.py` would drop some of these and add the example scripts.
units=$(cd "$work/clone-1/repo" && find testing \
    \( -path testing/example_scripts -o -path testing/plugins_integration -o -name '.*' \
    -o -name build -o -name dist \) -prune -o \
    -type f \( -name 'test_*.py' -o -name '*_test.py' -o -name 'test*.txt' -o -path 'testing/python/*.py' \) \
    -print | LC_ALL=C sort)
mapfile -t files <<<"$units"
for i in "${all_clones[@]}"; do
    if [ "$declaration" = xdist ]; then
        # Guard attempts reuse a shard number, so keep the preceding XML under a unique name.
        cat >"$work/clone-$i/pytest-report" <<'SH'
#!/bin/sh
set -eu
report=$1
shift
if [ -f "$report" ]; then
    shard=${report##*/}
    mv "$report" ".junit/shard-${shard%.xml}-$$.xml"
fi
exec "$@"
SH
        chmod +x "$work/clone-$i/pytest-report"
    fi
    {
        printf 'version = 1\n\n[steps.tests]\n'
        if [ "$declaration" = plain ]; then
            printf '%s\n' 'run = "../venv/bin/python -m pytest --junit-xml=.junit/shard-{shard}-$$.xml {units}"'
        else
            printf '%s\n' \
                'run = "flock .junit/{shard}.lock ../pytest-report .junit/{shard}.xml ../venv/bin/python -m pytest -n {threads} --junit-xml=.junit/{shard}.xml {units}"' \
                'report = ".junit/{shard}.xml"'
        fi
        printf 'units = [\n'
        printf '%s\n' "$units" | sed 's/.*/  "&",/'
        printf ']\n'
        if [ "$declaration" = plain ]; then
            printf 'threads = 1\n'
        else
            printf 'threads = "1..8"\n'
        fi
        printf 'shards = "auto"\n\n[gates]\ntests = ["tests"]\n'
    } >"$work/clone-$i/repo/airspace.toml"
done

pytest_run() {
    cd "$work/clone-$1/repo" &&
        exec ../venv/bin/python -m pytest -n auto --junit-xml="$2/junit/all.xml" "${files[@]}" >"$2/log" 2>&1
}

gate_run() {
    cd "$work/clone-$1/repo" &&
        exec "${aspc_cmd[@]}" gate --no-local --report "$2/report.json" tests >"$2/log" 2>&1
}

history() {
    "${aspc_cmd[@]}" report --json --days 2 >"$1" 2>"$1.log" ||
        die "$2: could not read daemon history" "$1.log"
}

# together KIND NAME LABEL CLONE... starts one run in each clone and waits for the last. It sets
# load and elapsed, and stops the script unless every run ended with tests passed or failed.
together() {
    local kind=$1 dir=$work/runs/$2 label=$3 i n pid started status reason
    shift 3
    local statuses=()
    for i in "$@"; do
        mkdir -p "$dir/$i"
        if [ "$kind" = gate ] && [ "$declaration" = xdist ]; then
            mkdir -p "$work/clone-$i/repo/.junit"
        fi
    done
    [ "$kind" != gate ] || history "$dir/history-start.json" "$label"
    read -r load _ <"$proc/loadavg"
    started=$(date +%s%N)
    for i in "$@"; do
        "${kind}_run" "$i" "$dir/$i" &
        pids+=($!)
    done
    for pid in "${pids[@]}"; do
        status=0
        wait "$pid" || status=$?
        statuses+=("$status")
    done
    elapsed=$(($(date +%s%N) - started))
    pids=()
    [ "$kind" != gate ] || history "$dir/history-end.json" "$label"
    n=0
    for i in "$@"; do
        [ "$kind" != gate ] || [ ! -d "$work/clone-$i/repo/.junit" ] ||
            mv "$work/clone-$i/repo/.junit" "$dir/$i/junit"
        reason=$(python3 -I "$work/tool/report.py" check "$kind" "${statuses[n]}" "$dir/$i") ||
            die "$label, clone $i: $reason" "$dir/$i/log"
        n=$((n + 1))
    done
}

for n in 1 2; do
    say "running alone, $n of 2"
    together pytest "alone-$n" "alone run $n" 1
    echo "$n alone $load $elapsed" >>"$work/runs/times"
done

for ((round = 1; round <= rounds; round++)); do
    order=(before after)
    ((round % 2)) || order=(after before)
    for side in "${order[@]}"; do
        kind=pytest
        [ "$side" = before ] || kind=gate
        say "round $round of $rounds: $side"
        together "$kind" "round-$round-$side" "round $round, $side" "${all_clones[@]}"
        echo "$round $side $load $elapsed" >>"$work/runs/times"
    done
done

venv_python=$work/clone-1/venv/bin/python
python3 -I "$work/tool/report.py" render "$work" "$clones" "$rounds" "$(nproc)" \
    "$(sed -n 's/^MemTotal: *\([0-9]*\) kB$/\1/p' "$proc/meminfo")" \
    "$(sed -n 's/^PRETTY_NAME="\{0,1\}\([^"]*\)"\{0,1\}$/\1/p' "$os_release")" \
    "$(id -un)" "$(uname -n)" "$build" "$("$venv_python" --version)" \
    "$(cd "$work/clone-1/repo" && "$venv_python" -m pytest --version 2>&1)" \
    "$pytest_tag" "$pytest_commit" "$xdist_version" "$declaration" "$socket" >"$work/document.md" 2>"$work/render.log" ||
    die 'the document could not be written' "$work/render.log"
cat "$work/document.md"
