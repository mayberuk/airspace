#!/bin/sh
# Runs bench/before-after.sh with a PATH that holds stub programs and the few tools it needs.
# The stubs keep a clock and a load average, so every time and load in the output is known.
set -eu

root=$(cd "$(dirname "$0")/../.." && pwd)
script=$root/bench/before-after.sh
shell=$(command -v sh)
bash=$(command -v bash)
python=$(command -v python3)
work=$(mktemp -d)
trap 'rm -rf -- "${work:?}"' EXIT
failures=0
cases=0
commit=ae1d0ff57b8bd4252da9ade7353523ac0ac73281

fail() {
    printf 'FAIL: %s: %s\n' "$case_name" "$1" >&2
    failures=$((failures + 1))
}

same() {
    [ "$2" = "$3" ] || fail "$1
--- expected
$2
--- got
$3"
}

stubs=$work/stubs
mkdir -p "$stubs"

stub() {
    {
        printf '#!%s\n' "$shell"
        cat
    } >"$stubs/$1"
    chmod +x "$stubs/$1"
}

stub git <<'STUB'
echo "git $*" >>"$DATA/calls"
case "$*" in
'-c advice.detachedHead=false clone --branch 9.2.0 https://github.com/pytest-dev/pytest '*)
    [ ! -e "$DATA/clone-fails" ] || { echo 'stub: cannot reach the server'; exit 128; }
    for to; do :; done
    mkdir -p "$to/testing/python" "$to/testing/freeze/tests" "$to/testing/example_scripts" \
        "$to/testing/plugins_integration" "$to/testing/.hidden"
    for file in test_a.py acceptance_test.py conftest.py python/fixtures.py freeze/tests/test_doctest.txt \
        freeze/tests/notes.txt example_scripts/test_skipped.py plugins_integration/test_skipped.py \
        .hidden/test_skipped.py; do
        : >"$to/testing/$file"
    done ;;
'-c advice.detachedHead=false clone '*)
    for to; do :; done
    mkdir -p "${to%/repo}"
    cp -R "$4" "$to" ;;
'-C '*' rev-parse HEAD')
    case "$2" in
    *"$(cat "$DATA/wrong-head" 2>/dev/null || echo none)"*) echo 0000000000000000000000000000000000000000 ;;
    *) echo ae1d0ff57b8bd4252da9ade7353523ac0ac73281 ;;
    esac ;;
*) echo "unexpected: git $*"; exit 99 ;;
esac
STUB

stub python3 <<'STUB'
case "$1 $2" in
'-m venv')
    mkdir -p "$3/bin"
    cp "$STUBS/venv-python" "$3/bin/python" ;;
'-I '*) exec "$REAL_PYTHON" "$@" ;;
*) echo "unexpected: python3 $*"; exit 99 ;;
esac
STUB

# Each batch is the runs that start together. They all start before any of them ends, and they end
# in clone order, so the clock reads the batch's full length only after the last one.
stub batch.sh <<'STUB'
wait_for() {
    tries=0
    until [ -e "$1" ]; do
        tries=$((tries + 1))
        [ "$tries" -lt 1000 ] || { echo "stub: $1 never appeared"; exit 99; }
        sleep 0.01
    done
}
begin() {
    clone=${PWD%/repo}
    clone=${clone##*/clone-}
    batch=$(cat "$DATA/batch")
    echo "$batch $1 $clone" >>"$DATA/runs"
    size=$CLONES
    [ "$batch" -ge 2 ] || size=1
    crash=$(sed -n "s/^$batch $clone //p" "$DATA/crash")
}
finish() {
    here=$DATA/batch-$batch
    mkdir -p "$here"
    base=$(cat "$DATA/clock")
    : >"$here/ready-$clone"
    other=1
    while [ "$other" -le "$size" ]; do
        wait_for "$here/ready-$other"
        other=$((other + 1))
    done
    [ "$clone" -eq 1 ] || wait_for "$here/done-$((clone - 1))"
    seconds=$(sed -n "$((batch + 1))p" "$DATA/seconds")
    echo $((base + seconds - size + clone)) >"$DATA/clock"
    if [ "$clone" -eq "$size" ]; then
        echo $((batch + 1)) >"$DATA/batch"
        load=$(sed -n "$((batch + 2))p" "$DATA/loads")
        echo "${load:-$((batch + 1)).50} 9.00 9.00 1/100 100" >"$DATA/proc/loadavg"
    fi
    : >"$here/done-$clone"
}
junit() {
    mkdir -p "${1%/*}"
    {
        echo '<?xml version="1.0"?><testsuites><testsuite name="pytest">'
        echo '<testcase classname="testing.test_a" name="test_passes"/>'
        echo '<testcase classname="testing.test_a" name="test_skips"><skipped/></testcase>'
        sed -n "s/^$batch $clone $2 //p" "$DATA/fails" |
            sed "s|@REPO@|$PWD|; s|@REAL@|$(pwd -P)|; s|@HOME@|$HOME|; s|@USER@|zed|; s|@HOST@|buildbox.example|; s|@SHORT@|buildbox|" |
            while IFS='|' read -r element class name; do
                echo "<testcase classname=\"$class\" name=\"$name\"><$element message=\"x\"/></testcase>"
            done
        echo '</testsuite></testsuites>'
    } >"$1"
}
STUB

stub venv-python <<'STUB'
case "$*" in
--version) echo 'Python 3.99.0' ;;
'-m pytest --version') echo 'pytest 9.2.0' ;;
'-m pip install -e '*)
    echo "pip $*" >>"$DATA/calls"
    [ ! -e "$DATA/pip-fails" ] || { echo 'stub: no matching distribution'; exit 1; } ;;
'-m pytest -n auto --junit-xml='*)
    [ "$#" = 9 ] && [ "$6 $7 $8 $9" = 'testing/acceptance_test.py testing/freeze/tests/test_doctest.txt testing/python/fixtures.py testing/test_a.py' ] || exit 99
    . "$STUBS/batch.sh"
    begin pytest
    case "$crash" in
    hang)
        kill -TERM "$PPID"
        exec sleep 30 ;;
    exit3) echo 'stub: internal error'; finish; exit 3 ;;
    exit1) echo 'stub: cannot import pytest'; junit "${5#--junit-xml=}" none; finish; exit 1 ;;
    nojunit) echo 'stub: no file written'; finish; exit 0 ;;
    garbled)
        file=${5#--junit-xml=}
        mkdir -p "${file%/*}"
        echo 'stub: half a file'
        echo '<testsuites><test' >"$file"
        finish
        exit 0 ;;
    esac
    junit "${5#--junit-xml=}" -
    finish
    ! grep -q "^$batch $clone - " "$DATA/fails" || exit 1 ;;
'-m pytest --junit-xml='* | '-m pytest -n 3 --junit-xml='*)
    if [ "$3" = -n ]; then
        [ "$#" = 6 ] && [ "$6" = testing/test_a.py ] || exit 99
        report_arg=$5
    else
        [ "$#" = 4 ] && [ "$4" = testing/test_a.py ] || exit 99
        report_arg=$3
    fi
    . "$STUBS/batch.sh"
    clone=${PWD%/repo}
    clone=${clone##*/clone-}
    batch=$(cat "$DATA/batch")
    echo "$*" >>"$DATA/shard-args"
    file=${report_arg#--junit-xml=}
    shard=${file##*/}
    shard=${shard#shard-}
    shard=${shard%%-*}
    shard=${shard%.xml}
    if [ "$shard" = 2 ] && grep -q "^$batch $clone silentrerun$" "$DATA/crash" &&
        ! mkdir "$DATA/ran-$batch-$clone" 2>/dev/null; then
        junit "$file" none
        echo 'stub: a shard failed with no failed test'
        exit 1
    fi
    junit "$file" "$shard"
    if [ "$shard" = 2 ] && grep -q "^$batch $clone silentshard$" "$DATA/crash"; then
        echo 'stub: a shard failed with no failed test'
        exit 1
    fi
    ! grep -q "^$batch $clone $shard " "$DATA/fails" || exit 1 ;;
*) echo "unexpected: python $*"; exit 99 ;;
esac
STUB

# `gate` runs the command line of the airspace.toml it finds, once for each of two shards, and once
# more for shard 2 where the batch has units that the guard runs alone.
stub aspc <<'STUB'
socket=
if [ "$1" = --socket ]; then
    socket=$2
    shift 2
fi
[ "$socket" = "$EXPECTED_SOCKET" ] || { echo "unexpected socket: $socket"; exit 99; }
case "$1" in
status)
    printf 'aspc|%s|%s\n' "$socket" "$*" >>"$DATA/calls"
    [ "$*" = 'status --no-local' ] || exit 99
    [ ! -e "$DATA/no-daemon" ] || { echo 'aspc: no daemon at the socket'; exit 69; } ;;
version)
    [ "$*" = 'version --no-local' ] || exit 99
    [ ! -e "$DATA/no-version" ] || { echo 'stub: version unavailable'; exit 69; }
    echo 'aspc 0.1.0 (abc12345) · protocol 1'
    if [ -n "$socket" ]; then
        echo 'daemon 0.2.0 (def67890) · pid 4231'
    else
        echo 'daemon 0.1.0 (abc12345) · pid 4242'
    fi
    echo 'repro refuses a missing environment: yes' ;;
report)
    [ "$*" = 'report --json --days 2' ] || exit 99
    batch=$(cat "$DATA/batch")
    if [ -e "$DATA/no-report" ] && [ "$batch" = "$(cat "$DATA/no-report")" ]; then
        echo 'stub: report unavailable' >&2
        exit 69
    fi
    if [ -e "$DATA/bad-history" ]; then
        echo '{"type":"history",'
        exit 0
    fi
    millis=$(sed -n "s/^${batch} //p" "$DATA/idle")
    first=${millis%% *}
    if [ -z "$first" ]; then
        echo '{"type":"history","hourly":[{"hour":"2026-12-27T01:00:00Z"}]}'
    else
        second=${millis#* }
        reasons=
        # Pacing time that grows with each call, so only the difference over a batch is right.
        if [ -e "$DATA/paced" ]; then reasons=",\"missed_starts\":{\"cpu\":$second,\"start_burst\":$((batch * 3000))}"; fi
        printf '{"type":"history","hourly":[{"hour":"2026-12-27T01:00:00Z","idle_waiting_ms":%s},{"hour":"2026-12-27T02:00:00Z","idle_waiting_ms":%s%s}]}\n' "$first" "$second" "$reasons"
    fi ;;
gate)
    [ "$#:$2:$3:$5" = '5:--no-local:--report:tests' ] || { echo "unexpected: aspc $*"; exit 99; }
    report=$4
    . "$STUBS/batch.sh"
    begin gate
    cp airspace.toml "$DATA/toml-$clone"
    mkdir -p .junit
    case "$crash" in
    exit71) echo 'stub: stopped for memory'; finish; exit 71 ;;
    noreport) echo 'stub: no report'; finish; exit 0 ;;
    esac
    command=$(sed -n 's/^run = "\(.*\)"$/\1/p' airspace.toml)
    alone=$(sed -n "s/^$batch $clone //p" "$DATA/guard")
    shards='1 2'
    [ -z "$alone" ] || shards='1 2 2'
    entries=
    status=0
    for shard in $shards; do
        line=$(echo "$command" | sed "s|{shard}|$shard|g; s|{threads}|3|g; s|{units}|testing/test_a.py|")
        code=0
        sh -c "$line" || code=$?
        [ "$code" -eq 0 ] || status=1
        entries="$entries${entries:+,}{\"shard\":$shard,\"of\":2,\"exit_code\":$code}"
    done
    outcome=passed
    [ "$status" -eq 0 ] || outcome=failed
    guard=
    unit=0
    while [ "$unit" -lt "${alone:-0}" ]; do
        unit=$((unit + 1))
        guard="$guard${guard:+,}{\"unit\":\"testing/test_$unit.py\",\"passed_alone\":true}"
    done
    case "$crash" in
    shard2) echo 'stub: a shard was interrupted'; status=1; junit .junit/shard-2-again.xml 2; entries="$entries,{\"shard\":2,\"of\":2,\"exit_code\":2}" ;;
    noshardjunit) echo 'stub: a shard wrote nothing'; rm -f .junit/1.xml .junit/shard-1-*.xml ;;
    cleanfail) echo 'stub: failed with no failed test'; status=1; outcome=failed ;;
    interrupted) echo 'stub: resources ran out'; status=1; outcome=resource_interrupted ;;
    esac
    printf '{"type":"gate_result","outcome":"%s","steps":[{"step":"tests","shards":[%s],"guard":[%s]}]}\n' \
        "$outcome" "$entries" "$guard" >"$report"
    finish
    exit "$status" ;;
*) echo "unexpected: aspc $*"; exit 99 ;;
esac
STUB

stub date <<'STUB'
[ "$*" = '+%s%N' ] || exit 99
echo "$(cat "$DATA/clock")000000000"
STUB
stub nproc <<'STUB'
echo 16
STUB
stub id <<'STUB'
[ "$*" = '-un' ] || exit 99
echo zed
STUB
stub uname <<'STUB'
[ "$*" = '-n' ] || exit 99
echo buildbox.example
STUB

for tool in bash sh mktemp rm mkdir cp mv find sort sed cat sleep grep flock chmod; do
    ln -s "$(command -v "$tool")" "$stubs/$tool"
done

# A machine where every run passes and takes 50 seconds.
fresh() {
    case_name=$1
    cases=$((cases + 1))
    data=$work/$cases
    bin=$data/bin
    mkdir -p "$data/proc" "$data/real-tmp" "$data/home" "$bin"
    ln -s real-tmp "$data/tmp"
    cp -P "$stubs"/* "$bin"
    : >"$data/calls"
    : >"$data/runs"
    : >"$data/fails"
    : >"$data/crash"
    : >"$data/guard"
    : >"$data/idle"
    : >"$data/loads"
    expected_socket=
    echo 0 >"$data/batch"
    echo 1000 >"$data/clock"
    seconds 50 50 50 50 50 50 50 50
    echo '0.10 9.00 9.00 1/100 100' >"$data/proc/loadavg"
    echo 'MemTotal:       49283072 kB' >"$data/proc/meminfo"
    printf 'NAME=Example\nPRETTY_NAME="Example Linux 42"\n' >"$data/os-release"
}

# The length of each batch in turn: the two runs alone, then both sides of every round.
seconds() {
    printf '%s\n' "$@" >"$data/seconds"
}

# run CLONES ARGUMENTS..., where CLONES tells the stubs how many runs start together.
run() {
    clones=$1
    shift
    status=0
    env -i PATH="$bin" HOME="$data/home" TMPDIR="$data/tmp" DATA="$data" STUBS="$bin" \
        CLONES="$clones" REAL_PYTHON="$python" BENCH_PROC="$data/proc" BENCH_OS_RELEASE="$data/os-release" \
        EXPECTED_SOCKET="$expected_socket" \
        AIRSPACE_STATE_DIR="$data/state" AIRSPACE_SOCKET="$data/socket" AIRSPACE_CONFIG="$data/machine.toml" \
        "$bash" "$script" "$@" >"$data/out" 2>"$data/err" || status=$?
    output=$(cat "$data/out")
    errors=$(cat "$data/err")
}

left_behind() {
    find "$data/tmp/" -mindepth 1 -maxdepth 1 -name 'tmp.*'
}

fresh 'a full run with the default 4 clones and 3 rounds'
seconds 200 200 100 80 70 130 90 95
cat >"$data/fails" <<'FAILS'
0 1 - failure|testing.test_a|test_alone_first
1 1 - failure|testing.test_a|test_alone_second
2 1 - failure|testing.test_b|test_load_x
2 1 - failure|testing.test_a|test_alone_first
2 2 - failure|testing.test_b|test_load_x
3 1 1 failure|testing.test_a|test_alone_second
4 3 1 failure|testing.test_a|test_alone_first
4 3 2 failure|testing.test_d|test_load_z
5 2 - failure|testing.test_a|test_alone_first
6 4 - error|testing.test_c|test_load_y
7 1 1 failure|testing.test_d|test_load_z
7 2 1 failure|testing.test_b|test_path[@REPO@/x real=@REAL@ home=@HOME@/y by @USER@ on @HOST@ alias @SHORT@]
FAILS
printf '4 3 1\n7 1 2\n' >"$data/guard"
printf '3 1000 2000\n4 1500 3125\n5 4700 3125\n7 4800 3500\n8 4800 4250\n' >"$data/idle"
run 4
same 'exit status' 0 "$status"
expected=$(cat <<'DOCUMENT'
# `pytest -n auto` against `aspc gate`

4 agents test one project at once on one machine. The project is pytest 9.2.0 (commit ae1d0ff57b8bd4252da9ade7353523ac0ac73281), cloned 4 times, each clone with its own virtual environment.

- Before: every clone runs `python -m pytest -n auto` at the same time.
- After: every clone runs `aspc gate tests` at the same time, on the same test files with the `xdist` declaration (1 to 8 workers per shard).

**airspace was faster.** The median round took 80.0 s with `aspc gate` and 100.0 s with `pytest -n auto`, 20% less time.

## Rounds

| Round | First | Before | Load | Load-only failures | After | Load | Load-only failures | Idle while waiting |
|---|---|---|---|---|---|---|---|---|
| 1 | before | 100.0 s | 2.50 | 2 | 80.0 s | 3.50 | 0 | cpu 1.625 s |
| 2 | after | 130.0 s | 5.50 (high) | 0 | 70.0 s | 4.50 (high) | 1 | cpu 3.200 s |
| 3 | before | 90.0 s | 6.50 (high) | 1 | 95.0 s | 7.50 (high) | 2 | cpu 0.750 s |
| Median | | 100.0 s | | | 80.0 s | | | |

A time runs from the first start to the last end. Load is the 1-minute load average just before the run. High means it exceeded a quarter of the machine's threads. Idle time comes from the daemon's recorded waits, by reason, in each after batch and depends on when the daemon writes its history.

## Load-only failures

A test counts here when it failed in a round and in neither run alone. Tests that failed alone and are left out: 2. Load before the two runs alone: 0.10, 1.50.

Before, `pytest -n auto`:

- `testing.test_b::test_load_x`: 2 of 12 clone runs
- `testing.test_c::test_load_y`: 1 of 12 clone runs

After, `aspc gate tests`:

- `testing.test_b::test_path[<work>/clone-2/repo/x real=<work>/clone-2/repo home=<home>/y by <user> on <host> alias <host>]`: 1 of 12 clone runs
- `testing.test_d::test_load_z`: 2 of 12 clone runs

Test files that airspace ran again on their own, over all clones and rounds: 3.

## Machine and versions

- Processor threads: 16
- Memory: 47.0 GiB
- Distribution: Example Linux 42
- airspace: aspc 0.1.0 (abc12345) · protocol 1; daemon 0.1.0 (abc12345)
- Python: 3.99.0
- pytest: 9.2.0, with pytest-xdist 3.9.0

## Repeat it

    bash bench/before-after.sh --clones 4 --rounds 3

## Limits

- One machine and one project. Another machine or project can give another result.
- The clones are new to airspace, so it has no timing history for them when the first round starts.
- Other work on the machine slows both sides. The load columns show how busy it was.
- airspace ran with this machine's own settings.
DOCUMENT
)
same 'document' "$expected" "$output"
for secret in "$work" zed buildbox; do
    ! grep -qF -- "$secret" "$data/out" || fail "the document holds $secret"
done
same 'order of the runs' \
    '0:pytest 1:pytest 2:pytest 3:gate 4:gate 5:pytest 6:pytest 7:gate ' \
    "$(sed 's/^\([0-9]*\) \([a-z]*\) .*/\1:\2/' "$data/runs" | sort -u | tr '\n' ' ')"
same 'runs' 26 "$(grep -c . "$data/runs")"
toml=$(cat <<'TOML'
version = 1

[steps.tests]
run = "flock .junit/{shard}.lock ../pytest-report .junit/{shard}.xml ../venv/bin/python -m pytest -n {threads} --junit-xml=.junit/{shard}.xml {units}"
report = ".junit/{shard}.xml"
units = [
  "testing/acceptance_test.py",
  "testing/freeze/tests/test_doctest.txt",
  "testing/python/fixtures.py",
  "testing/test_a.py",
]
threads = "1..8"
shards = "auto"

[gates]
tests = ["tests"]
TOML
)
for clone in 1 2 3 4; do
    same "airspace.toml of clone $clone" "$toml" "$(cat "$data/toml-$clone")"
done
installs=$(grep '^pip ' "$data/calls" | sed 's|-e .*/clone-|-e clone-|')
same 'installs' 'pip -m pip install -e clone-1/repo[dev] pytest-xdist==3.9.0
pip -m pip install -e clone-2/repo[dev] pytest-xdist==3.9.0
pip -m pip install -e clone-3/repo[dev] pytest-xdist==3.9.0
pip -m pip install -e clone-4/repo[dev] pytest-xdist==3.9.0' "$installs"
same 'commits checked' 5 "$(grep -c 'rev-parse HEAD' "$data/calls")"
grep -q 'before-after: round 3 of 3: before' "$data/err" || fail "no progress on stderr: $errors"
same 'temporary folders left' '' "$(left_behind)"

# name ; rounds ; seconds of each batch ; verdict ; median row
while IFS=';' read -r name rounds batches verdict medians; do
    fresh "$name"
    # shellcheck disable=SC2086
    seconds $batches
    run 1 --clones 1 --rounds "$rounds"
    same 'exit status' 0 "$status"
    same 'verdict' "$verdict" "$(grep '^\*\*' "$data/out")"
    same 'medians' "$medians" "$(grep '^| Median' "$data/out")"
    same 'command' "    bash bench/before-after.sh --clones 1 --rounds $rounds" \
        "$(grep 'bench/before-after.sh' "$data/out")"
    same 'lists with no failure' 2 "$(grep -c '^- None\.$' "$data/out")"
done <<'ROWS'
airspace slower, an even number of rounds;2;5 5 10 30 40 20;**`pytest -n auto` was faster.** The median round took 35.0 s with `aspc gate` and 15.0 s with `pytest -n auto`, 133% more time.;| Median | | 15.0 s | | | 35.0 s | | | |
both sides equal;1;5 5 40 40;**Neither side was faster.** The median round took 40.0 s with `aspc gate` and 40.0 s with `pytest -n auto`.;| Median | | 40.0 s | | | 40.0 s | | | |
ROWS

fresh '--keep'
run 1 --clones 1 --rounds 1 --keep
same 'exit status' 0 "$status"
kept=$(left_behind)
[ -f "$kept/clone-1/repo/airspace.toml" ] || fail 'the clones are gone'
grep -qF "before-after: kept $kept" "$data/err" || fail "did not say where: $errors"

for arguments in --frobnicate extra --clones '--clones 0' '--clones two' '--rounds -1' '--rounds 1.5' \
    --declaration '--declaration other' --socket '--socket --keep'; do
    fresh "arguments $arguments"
    # shellcheck disable=SC2086
    run 1 $arguments
    same 'exit status' 64 "$status"
    same 'message' 'usage: before-after.sh [--clones N] [--rounds N] [--declaration xdist|plain] [--socket PATH] [--keep]' "$errors"
    same 'output' '' "$output"
    same 'calls' '' "$(cat "$data/calls")"
done

for tool in git python3 aspc flock; do
    fresh "no $tool"
    rm "$bin/$tool"
    run 1
    same 'exit status' 2 "$status"
    same 'message' "before-after: $tool is missing" "$errors"
    same 'output' '' "$output"
    same 'calls' '' "$(cat "$data/calls")"
done

fresh 'no daemon'
: >"$data/no-daemon"
run 1
same 'exit status' 2 "$status"
same 'message' 'before-after: no airspace daemon: aspc status failed
aspc: no daemon at the socket' "$errors"
same 'output' '' "$output"
same 'calls' 'aspc||status --no-local' "$(cat "$data/calls")"

fresh 'a missing named daemon does not fall back or clone'
expected_socket=$data/private.sock
: >"$data/no-daemon"
run 1 --socket "$expected_socket"
same 'exit status' 2 "$status"
same 'message' 'before-after: no airspace daemon: aspc status failed
aspc: no daemon at the socket' "$errors"
same 'output' '' "$output"
same 'calls' "aspc|$expected_socket|status --no-local" "$(cat "$data/calls")"
same 'temporary folders left' '' "$(left_behind)"

fresh 'plain declaration and a relative socket with spaces'
expected_socket=$PWD/private\ daemon.sock
run 1 --clones 1 --rounds 1 --declaration plain --socket './private daemon.sock'
same 'exit status' 0 "$status"
same 'daemon build' '- airspace: aspc 0.1.0 (abc12345) · protocol 1; daemon 0.2.0 (def67890)' \
    "$(grep '^- airspace: aspc' "$data/out")"
same 'declaration identified' "- After: every clone runs \`aspc gate tests\` at the same time, on the same test files with the \`plain\` declaration (one worker per shard)." \
    "$(grep '^- After:' "$data/out")"
same 'repeat command' "    bash bench/before-after.sh --clones 1 --rounds 1 --declaration plain --socket \"\$AIRSPACE_SOCKET\"" \
    "$(grep 'bench/before-after.sh' "$data/out")"
plain=$(printf '%s\n' "$toml" | sed \
    -e '/^run = /c\run = "../venv/bin/python -m pytest --junit-xml=.junit/shard-{shard}-$$.xml {units}"' \
    -e '/^report = /d' \
    -e 's/^threads = "1\.\.8"$/threads = 1/')
same 'plain airspace.toml' "$plain" "$(cat "$data/toml-1")"
same 'history without idle telemetry' '| 1 | before | 50.0 s | 2.50 | 0 | 50.0 s | 3.50 | 0 | unavailable |' \
    "$(grep '^| 1 ' "$data/out")"

fresh 'load at exactly one quarter is ordinary'
printf '0.10\n1.50\n4.00\n4.01\n' >"$data/loads"
printf '3 1000 2000\n4 1000 2000\n' >"$data/idle"
run 1 --clones 1 --rounds 1
same 'exit status' 0 "$status"
same 'load boundary and recorded zero' '| 1 | before | 50.0 s | 4.00 | 0 | 50.0 s | 4.01 (high) | 0 | 0.000 s |' \
    "$(grep '^| 1 ' "$data/out")"

fresh 'waits for other reasons are shown'
printf '3 1000 2000\n4 1500 2000\n' >"$data/idle"
: >"$data/paced"
run 1 --clones 1 --rounds 1
same 'exit status' 0 "$status"
same 'start pacing is not dropped' 'cpu 0.500 s, start_burst 3.000 s' \
    "$(awk -F' *[|] *' '/^\| 1 /{print $(NF-1)}' "$data/out")"

# stopped NAME REASON LOG-LINE
stopped() {
    same 'exit status' 1 "$status"
    same 'output' '' "$output"
    line=$(grep '; log: ' "$data/err") || line=
    same 'reason' "before-after: $1" "${line%; log: *}"
    log=${line##*; log: }
    { [ -f "$log" ] && grep -qF -- "$2" "$log"; } || fail "the named log does not hold '$2': $errors"
    same 'temporary folders left' '' "$(left_behind)"
}

fresh 'the daemon version cannot be read'
: >"$data/no-version"
run 1 --clones 1 --rounds 1
same 'exit status' 2 "$status"
same 'message' 'before-after: aspc version failed
stub: version unavailable' "$errors"
same 'output' '' "$output"
same 'calls' 'aspc||status --no-local' "$(cat "$data/calls")"

for batch in 3 4; do
    fresh "the daemon history cannot be read at batch $batch"
    echo "$batch" >"$data/no-report"
    run 1 --clones 1 --rounds 1
    stopped 'round 1, after: could not read daemon history' 'stub: report unavailable'
done

fresh 'the daemon history is malformed'
: >"$data/bad-history"
run 1 --clones 1 --rounds 1
stopped 'the document could not be written' 'JSONDecodeError'

# name | crash line | reason | a line of the named log
while IFS='|' read -r name crash reason logged; do
    fresh "$name"
    echo "$crash" >"$data/crash"
    run 2 --clones 2 --rounds 2
    stopped "$reason" "$logged"
done <<'ROWS'
a run alone crashes|1 1 exit3|alone run 2, clone 1: pytest exited 3|stub: internal error
pytest exits 3|2 2 exit3|round 1, before, clone 2: pytest exited 3|stub: internal error
pytest exits 1 with no failed test|2 1 exit1|round 1, before, clone 1: exited 1 with no failed test|stub: cannot import pytest
pytest writes no JUnit file|5 2 nojunit|round 2, before, clone 2: a JUnit file is missing|stub: no file written
pytest writes half a JUnit file|2 1 garbled|round 1, before, clone 1: a result file cannot be read|stub: half a file
the gate is stopped for memory|3 1 exit71|round 1, after, clone 1: aspc gate exited 71|stub: stopped for memory
the gate writes no report|3 2 noreport|round 1, after, clone 2: a result file cannot be read|stub: no report
a shard ends for another reason|4 1 shard2|round 2, after, clone 1: a shard exited 2|stub: a shard was interrupted
a shard writes no JUnit file|3 1 noshardjunit|round 1, after, clone 1: a JUnit file is missing|stub: a shard wrote nothing
the gate fails with no failed test|3 1 cleanfail|round 1, after, clone 1: exited 1 with no failed test|stub: failed with no failed test
the gate ends as interrupted|4 2 interrupted|round 2, after, clone 2: the gate ended as resource_interrupted|stub: resources ran out
ROWS

fresh 'a shard exits 1 with no failed test beside one that has one'
echo '3 1 silentshard' >"$data/crash"
echo '3 1 1 failure|testing.test_a|test_breaks' >"$data/fails"
run 2 --clones 2 --rounds 2
stopped 'round 1, after, clone 1: shard 2 exited 1 with no failed test' \
    'stub: a shard failed with no failed test'

fresh 'a shard is run again and exits 1 with no failed test'
echo '3 1 silentrerun' >"$data/crash"
echo '3 1 testing/test_a.py' >"$data/guard"
echo '3 1 2 failure|testing.test_a|test_breaks' >"$data/fails"
run 2 --clones 2 --rounds 2
stopped 'round 1, after, clone 1: shard 2 exited 1 with no failed test' \
    'stub: a shard failed with no failed test'

fresh 'the download fails'
: >"$data/clone-fails"
run 1
stopped 'setup failed at git' 'stub: cannot reach the server'

fresh 'an install fails'
: >"$data/pip-fails"
run 1 --clones 1
stopped 'setup failed at python' 'stub: no matching distribution'

for wrong in /source /clone-2/; do
    fresh "another commit in $wrong"
    echo "$wrong" >"$data/wrong-head"
    run 2 --clones 2
    stopped "a clone of pytest 9.2.0 is not at commit $commit" \
        'HEAD is 0000000000000000000000000000000000000000'
    same 'runs' '' "$(cat "$data/runs")"
done

fresh 'interrupted while a run is going'
echo '0 1 hang' >"$data/crash"
run 1
same 'exit status' 143 "$status"
same 'output' '' "$output"
same 'temporary folders left' '' "$(left_behind)"

if [ "$failures" -ne 0 ]; then
    echo "before-after-test: $failures failures" >&2
    exit 1
fi
echo "before-after-test: $cases cases passed"
