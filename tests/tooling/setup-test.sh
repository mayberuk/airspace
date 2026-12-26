#!/bin/sh
# Runs setup.sh with a PATH that holds only stub programs.
set -eu
unset AIRSPACE_TEST_CHROME

setup=$(cd "$(dirname "$0")" && pwd)/setup.sh
shell=$(command -v sh)
work=$(mktemp -d)
trap 'rm -r -- "${work:?}"' EXIT
failures=0
cases=0
newline='
'

fail() {
    printf 'FAIL: %s: %s\n' "$case_name" "$*" >&2
    failures=$((failures + 1))
}

stub() {
    printf '#!%s\n%s\n' "$shell" "$2" >"$bin/$1"
    chmod +x "$bin/$1"
}

# A machine with everything present, apart from Chrome and cargo-binstall.
fresh() {
    case_name=$1
    cases=$((cases + 1))
    bin=$work/$cases/bin
    state=$work/$cases/state
    log=$work/$cases/log
    mkdir -p "$bin" "$state"
    : >"$log"
    for present in git jq python3 shellcheck sha256sum just cargo-nextest cargo-deny cargo-machete; do
        stub "$present" 'exit 0'
    done
    for root_tool in sudo dnf; do
        stub "$root_tool" "echo \"$root_tool \$*\" >>'$log'"
    done
    stub bwrap "[ \"\$*\" = '--ro-bind / / true' ] && exit 0
echo \"unexpected: bwrap \$*\" >>'$log'
exit 99"
    stub cargo "case \"\$*\" in
'fmt --version' | 'clippy --version')
    [ \"\${RUSTUP_AUTO_INSTALL:-}\" = 0 ] || echo 'a probe may install components' >>'$log'
    [ ! -e \"$state/no-\$1\" ] ;;
'install --locked '* | 'binstall --no-confirm '*)
    echo \"cargo \$*\" >>'$log'
    [ ! -e '$state/install-fails' ] || exit 1
    for last; do :; done
    printf '#!$shell\nexit 0\n' >\"$bin/\${last%@*}\"
    '$(command -v chmod)' +x \"$bin/\${last%@*}\" ;;
*) echo \"unexpected: cargo \$*\" >>'$log'; exit 99 ;;
esac"
    stub rustup "case \"\$*\" in
'component add rustfmt') echo \"rustup \$*\" >>'$log'; '$(command -v rm)' -f '$state/no-fmt' ;;
'component add clippy') echo \"rustup \$*\" >>'$log'; '$(command -v rm)' -f '$state/no-clippy' ;;
*) echo \"unexpected: rustup \$*\" >>'$log'; exit 99 ;;
esac"
}

without() {
    rm "$bin/$1"
}

run() {
    status=0
    output=$(PATH=$bin "$shell" "$setup" "$@" 2>&1) || status=$?
}

# expect STATUS OUTPUT LOG
expect() {
    [ "$status" -eq "$1" ] || fail "exit $status, expected $1: $output"
    [ "$output" = "$2" ] || fail "printed:$newline$output${newline}expected:$newline$2"
    logged=$(cat "$log")
    [ "$logged" = "$3" ] || fail "ran:$newline$logged${newline}expected:$newline$3"
}

no_chrome='setup: optional: Chrome not found'
ready="$no_chrome${newline}setup: ready"
one_missing="$no_chrome${newline}setup: 1 tools missing"

fresh 'all present'
run
expect 0 "$ready" ''

fresh 'all present, --check'
run --check
expect 0 "$ready" ''

fresh '--versions'
run --versions
expect 0 "just 1.58.0
cargo-nextest 0.9.145
cargo-deny 0.20.2
cargo-machete 0.9.2" ''

for pin in just@1.58.0 cargo-nextest@0.9.145 cargo-deny@0.20.2 cargo-machete@0.9.2; do
    fresh "install $pin"
    without "${pin%@*}"
    run
    expect 0 "$ready" "cargo install --locked $pin"

    fresh "binstall $pin"
    stub cargo-binstall 'exit 0'
    without "${pin%@*}"
    run
    expect 0 "$ready" "cargo binstall --no-confirm $pin"
done

for component in rustfmt:fmt clippy:clippy; do
    fresh "add ${component%:*}"
    : >"$state/no-${component#*:}"
    run
    expect 0 "$ready" "rustup component add ${component%:*}"
done

fresh 'installs that fail'
without cargo-deny
without cargo-machete
: >"$state/install-fails"
run
expect 1 "setup: missing cargo-deny: cargo install --locked cargo-deny@0.20.2
setup: missing cargo-machete: cargo install --locked cargo-machete@0.9.2
$no_chrome
setup: 2 tools missing" "cargo install --locked cargo-deny@0.20.2
cargo install --locked cargo-machete@0.9.2"

fresh '--check with tools missing'
without cargo-deny
without jq
: >"$state/no-fmt"
: >"$state/no-clippy"
before=$(ls "$bin" "$state")
run --check
expect 1 "setup: missing cargo-deny: cargo install --locked cargo-deny@0.20.2
setup: missing rustfmt: rustup component add rustfmt
setup: missing clippy: rustup component add clippy
setup: missing jq: sudo dnf install jq
$no_chrome
setup: 4 tools missing" ''
[ "$(ls "$bin" "$state")" = "$before" ] || fail 'changed the machine'

fresh '--check with cargo-binstall'
stub cargo-binstall 'exit 0'
without just
run --check
expect 1 "setup: missing just: cargo binstall --no-confirm just@1.58.0
$one_missing" ''

fresh 'no cargo'
without cargo
without rustup
without just
run --check
expect 1 "setup: missing just: install rustup from https://rustup.rs, then cargo install --locked just@1.58.0
setup: missing rustfmt: install rustup from https://rustup.rs, then rustup component add rustfmt
setup: missing clippy: install rustup from https://rustup.rs, then rustup component add clippy
$no_chrome
setup: 3 tools missing" ''

for row in git:git:git jq:jq:jq python3:python3:python3 bwrap:bubblewrap:bubblewrap \
    shellcheck:ShellCheck:shellcheck sha256sum:coreutils:coreutils; do
    tool=${row%%:*}
    packages=${row#*:}

    fresh "no $tool, dnf"
    without "$tool"
    run
    expect 1 "setup: missing $tool: sudo dnf install ${packages%:*}
$one_missing" ''

    fresh "no $tool, apt-get"
    without "$tool"
    without dnf
    stub apt-get "echo \"apt-get \$*\" >>'$log'"
    run
    expect 1 "setup: missing $tool: sudo apt-get install ${packages#*:}
$one_missing" ''
done

fresh 'no package manager'
without jq
without dnf
run
expect 1 "setup: missing jq: install jq with this system's package manager
$one_missing" ''

fresh 'bwrap cannot make a sandbox'
stub bwrap 'exit 1'
run
expect 1 "setup: missing bwrap: this system restricts user namespaces; the AppArmor profile from Ubuntu's apparmor package is needed
$one_missing" ''

fresh 'Chrome present'
stub google-chrome 'exit 0'
run
expect 0 "setup: optional: Chrome found
setup: ready" ''

fresh 'Chrome named by AIRSPACE_TEST_CHROME'
stub my-browser 'exit 0'
export AIRSPACE_TEST_CHROME=my-browser
run
unset AIRSPACE_TEST_CHROME
expect 0 "setup: optional: Chrome found
setup: ready" ''

for arguments in --frobnicate '--check --versions'; do
    fresh "arguments $arguments"
    without just
    # shellcheck disable=SC2086
    run $arguments
    expect 64 'setup: usage: setup.sh [--check|--versions]' ''
done

if [ "$failures" -ne 0 ]; then
    echo "setup-test: $failures failures" >&2
    exit 1
fi
echo "setup-test: $cases cases passed"
