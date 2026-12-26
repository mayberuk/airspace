#!/bin/sh
# Runs with-tool.sh against a stub curl that serves a tarball made here.
set -eu

with_tool=$(cd "$(dirname "$0")" && pwd)/with-tool.sh
shell=$(command -v sh)
real_sha256sum=$(command -v sha256sum)
real_path=$PATH
work=$(mktemp -d)
trap 'rm -r -- "${work:?}"' EXIT
failures=0
cases=0

fail() {
    printf 'FAIL: %s: %s\n' "$case_name" "$*" >&2
    failures=$((failures + 1))
}

stub() {
    printf '#!%s\n%s\n' "$shell" "$2" >"$bin/$1"
    chmod +x "$bin/$1"
}

# fresh NAME MACHINE: a stub uname and curl, an empty cache and an empty temporary folder.
fresh() {
    case_name=$1
    cases=$((cases + 1))
    here=$work/$cases
    bin=$here/bin
    cache=$here/cache
    log=$here/log
    mkdir -p "$bin" "$cache" "$here/tmp" "$here/release"
    : >"$log"
    stub uname "[ \"\$*\" = -m ] || exit 99
echo '$2'"
    for tool in actionlint gitleaks; do
        printf '#!%s\nprintf "ran %s %%s\\n" "$*"\nexit 7\n' "$shell" "$tool" >"$here/release/$tool"
        chmod +x "$here/release/$tool"
    done
    : >"$here/release/README.md"
    tar -czf "$here/release.tar.gz" -C "$here/release" actionlint gitleaks README.md
    stub curl "echo \"curl \$*\" >>'$log'
[ \"\$1 \$2 \$3 \$4 \$5\" = '--proto =https --tlsv1.2 -fsSL -o' ] && [ \$# -eq 7 ] || exit 99
cat '$here/release.tar.gz' >\"\$6\""
}

# Makes sha256sum report SUM for the downloaded FILE, so that the test tarball passes a real pin.
pretend_sum() {
    stub sha256sum "case \$1 in
*/$2) cmp -s \"\$1\" '$here/release.tar.gz' && echo \"$1  \$1\" ;;
*) echo \"unexpected: sha256sum \$*\" >>'$log'; exit 99 ;;
esac"
}

run() {
    status=0
    output=$(PATH=$bin:$real_path XDG_CACHE_HOME=$cache TMPDIR=$here/tmp \
        "$shell" "$with_tool" "$@" 2>&1) || status=$?
}

# expect STATUS OUTPUT
expect() {
    [ "$status" -eq "$1" ] || fail "exit $status, expected $1: $output"
    [ "$output" = "$2" ] || fail "printed '$output', expected '$2'"
}

left_nothing() {
    [ -z "$(find "$cache" "$here/tmp" -mindepth 1)" ] ||
        fail "left behind: $(find "$cache" "$here/tmp" -mindepth 1)"
}

fresh 'unknown tool' x86_64
run shfmt --version
expect 64 'with-tool: unknown tool shfmt'
left_nothing
[ ! -s "$log" ] || fail "downloaded something: $(cat "$log")"

fresh 'no arguments' x86_64
run
expect 64 'with-tool: usage: with-tool.sh actionlint|gitleaks [ARGS...]'
left_nothing

for name in actionlint gitleaks; do
    fresh "$name on another machine" riscv64
    run "$name"
    expect 1 "with-tool: no $name build for riscv64"
    left_nothing
    [ ! -s "$log" ] || fail "downloaded something: $(cat "$log")"
done

releases=https://github.com
while read -r name version machine file sum; do
    case $name in
        actionlint) url=$releases/rhysd/actionlint/releases/download/v$version/$file ;;
        gitleaks) url=$releases/gitleaks/gitleaks/releases/download/v$version/$file ;;
    esac

    fresh "$name $machine checksum mismatch" "$machine"
    stub sha256sum "exec '$real_sha256sum' \"\$@\""
    run "$name"
    expect 1 "with-tool: checksum mismatch for $file"
    left_nothing

    fresh "$name $machine cannot download" "$machine"
    # shellcheck disable=SC2016
    stub curl 'echo partial >"$6"; exit 22'
    run "$name"
    expect 1 "with-tool: cannot download $url"
    left_nothing

    fresh "$name $machine fetch, run and reuse" "$machine"
    pretend_sum "$sum" "$file"
    run "$name" one 'two words'
    expect 7 "ran $name one two words"
    grep -Fq " $url" "$log" || fail "did not fetch $url: $(cat "$log")"
    cached=$(cd "$cache" && find . -type f)
    [ "$cached" = "./airspace-tools/$name-$version/$name" ] || fail "cached: $cached"
    [ -z "$(find "$here/tmp" -mindepth 1)" ] || fail 'left its temporary folder'
    : >"$log"
    stub curl "echo 'fetched again' >>'$log'; exit 99"
    run "$name" again
    expect 7 "ran $name again"
    [ ! -s "$log" ] || fail "did not use the cache: $(cat "$log")"
done <<'EOF'
actionlint 1.7.12 x86_64 actionlint_1.7.12_linux_amd64.tar.gz 8aca8db96f1b94770f1b0d72b6dddcb1ebb8123cb3712530b08cc387b349a3d8
actionlint 1.7.12 aarch64 actionlint_1.7.12_linux_arm64.tar.gz 325e971b6ba9bfa504672e29be93c24981eeb1c07576d730e9f7c8805afff0c6
gitleaks 8.30.1 x86_64 gitleaks_8.30.1_linux_x64.tar.gz 551f6fc83ea457d62a0d98237cbad105af8d557003051f41f3e7ca7b3f2470eb
gitleaks 8.30.1 aarch64 gitleaks_8.30.1_linux_arm64.tar.gz e4a487ee7ccd7d3a7f7ec08657610aa3606637dab924210b3aee62570fb4b080
EOF

if [ "$failures" -ne 0 ]; then
    echo "with-tool-test: $failures failures" >&2
    exit 1
fi
echo "with-tool-test: $cases cases passed"
