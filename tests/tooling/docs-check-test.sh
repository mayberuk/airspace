#!/bin/sh
# Gives docs-check.sh small wrong documents and expects it to name what is wrong.
# usage: docs-check-test.sh ASPC_BINARY
# The fixtures hold markdown backticks, which must not expand.
# shellcheck disable=SC2016
set -eu

if [ $# -ne 1 ] || [ ! -x "$1" ]; then
    echo "usage: docs-check-test.sh ASPC_BINARY" >&2
    exit 2
fi
aspc=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
check=$(cd "$(dirname "$0")" && pwd)/docs-check.sh
work=$(mktemp -d)
failures=0
cases=0

fail() {
    printf 'FAIL: %s\n' "$*" >&2
    failures=$((failures + 1))
}

# A new tree that passes, in $root.
fresh() {
    cases=$((cases + 1))
    root=$work/$cases
    mkdir -p "$root/docs" "$root/plugin/skills/airspace-status" \
        "$root/crates/airspace-proto/src" "$root/crates/aspc/src" "$root/crates/aspc/tests" \
        "$root/crates/not-a-crate"
    : >"$root/crates/airspace-proto/Cargo.toml"
    : >"$root/crates/aspc/Cargo.toml"
    cat >"$root/AGENTS.md" <<'EOF'
# Agents

| Command | Purpose |
|---|---|
| `just build` | Build |

## Crates

| Crate | Responsibility |
| --- | --- |
| `airspace-proto` | Wire types |
| `aspc` | CLI, unlike `asp` |

`asp` is named here outside the table.

| Command | Purpose |
|---|---|
| `just test` | Test |
EOF
    cat >"$root/crates/airspace-proto/src/exit.rs" <<'EOF'
Self::Usage => Some("usage"),
Self::Queued => Some("queued"),
EOF
    cat >"$root/crates/aspc/src/main.rs" <<'EOF'
eprintln!("ERROR_CODE=not_submitted");
EOF
    cat >"$root/crates/aspc/tests/cli.rs" <<'EOF'
fn a_queued_run_is_told_its_id() {}
fn a_second_call_keeps_the_first() {}
EOF
    cat >"$root/docs/checklist.md" <<'EOF'
# Checklist

Checked by `a_second_call_keeps_the_first`.

| Test | File |
|---|---|
| `a_queued_run_is_told_its_id` (asserts `Queued`) | `crates/aspc/tests/cli.rs` |

| Feature | Module | Named test | Status |
|---|---|---|---|
| Queue | `record_wait` | `a_queued_run_is_told_its_id` (`crates/aspc/tests/cli.rs`); `a_second_call_keeps_the_first` | met |
EOF
    cat >"$root/docs/contract.md" <<'EOF'
# Contract

`aspc --json status --section queued`, then `aspc hold threads N --purpose NAME --for DUR`.
`aspc profile [list or show [NAME] or use NAME [--for DUR]]` and `--rejoin-for`
also `aspc run --mem 1GiB -- cargo test --release`.

## Exit codes
| Code | Slug | Meaning |
|---|---|---|
| 64 | `usage` | Bad arguments. |
| 75 | `queued`, `not_submitted` | Waits. |
EOF
    cat >"$root/README.md" <<'EOF'
# Readme

```sh
"$bundle/bin/aspc" upgrade --when-safe
```

`airspaced --state-dir DIR` and `--enable`.
EOF
    cat >"$root/plugin/skills/airspace-status/SKILL.md" <<'EOF'
Read `aspc why ID`, then `ERROR_CODE=queued`.
EOF
}

append() {
    printf '%s\n' "$2" >>"$root/$1"
}

passes() {
    if ! output=$(sh "$check" "$aspc" "$root" 2>&1); then
        fail "$1: expected to pass, got: $output"
    fi
}

# rejects NAME TEXT: the check exits 1 and prints TEXT.
rejects() {
    status=0
    output=$(sh "$check" "$aspc" "$root" 2>&1) || status=$?
    if [ "$status" -ne 1 ]; then
        fail "$1: exit $status, expected 1: $output"
    fi
    case $output in
        *"$2"*) ;;
        *) fail "$1: did not print '$2': $output" ;;
    esac
}

# rejects_only NAME OUTPUT: the check exits 1 and prints OUTPUT and nothing else.
rejects_only() {
    status=0
    output=$(sh "$check" "$aspc" "$root" 2>&1) || status=$?
    if [ "$status" -ne 1 ] || [ "$output" != "$2" ]; then
        fail "$1: exit $status, expected 1 and '$2', got: $output"
    fi
}

fresh
passes "the right documents"

fresh
mkdir "$root/crates/asp"
: >"$root/crates/asp/Cargo.toml"
rejects_only "a crate the table lacks" 'AGENTS.md: crate asp is not in the crate table'

fresh
sed 's/^| `aspc` .*/&\n| `airspace-pro` | Gone |/' "$root/AGENTS.md" >"$root/AGENTS.new"
mv "$root/AGENTS.new" "$root/AGENTS.md"
rejects_only "a row with no crate" \
    'AGENTS.md: the crate table lists airspace-pro, which crates/ does not have'

fresh
rm "$root/AGENTS.md"
rejects_only "a missing AGENTS.md" 'AGENTS.md: the file is missing'

fresh
sed '/^| `airspace-proto`/d; /^| `aspc`/d' "$root/AGENTS.md" >"$root/AGENTS.new"
mv "$root/AGENTS.new" "$root/AGENTS.md"
rejects_only "a crate table without rows" 'AGENTS.md: the crate table has no rows'

fresh
append docs/checklist.md ''
append docs/checklist.md '| Test | File |'
append docs/checklist.md '|---|---|'
append docs/checklist.md '| `a_test_nobody_wrote` | `crates/aspc/tests/cli.rs` |'
rejects "a row with a missing function" 'no function a_test_nobody_wrote in crates/aspc/tests/cli.rs'

fresh
append docs/checklist.md ''
append docs/checklist.md '| Test | File |'
append docs/checklist.md '|---|---|'
append docs/checklist.md '| `a_queued_run_is_told_its_id` | `crates/aspc/tests/gone.rs` |'
rejects "a row with a missing file" 'crates/aspc/tests/gone.rs, which does not exist'

fresh
append docs/checklist.md '| More | `x` | `a_name_with_no_file` | met |'
rejects "a named test with no file" 'no test a_name_with_no_file'

fresh
append docs/checklist.md '| More | `x` | `not_in_that_file` (`crates/aspc/tests/cli.rs`) | met |'
rejects "a feature row with a wrong file" 'no function not_in_that_file in crates/aspc/tests/cli.rs'

fresh
append docs/checklist.md ''
append docs/checklist.md 'Also checked by `a_prose_test_nobody_wrote`.'
rejects "a test named in prose" 'no test a_prose_test_nobody_wrote'

fresh
printf '# Checklist\n' >"$root/docs/checklist.md"
rejects "a checklist with no rows" 'no table row names a test and a file'

fresh
append docs/contract.md ''
append docs/contract.md 'Run `aspc frobnicate`.'
rejects "an unknown command" 'no command aspc frobnicate'

fresh
append docs/contract.md ''
append docs/contract.md 'Run `aspc hold nothing`.'
rejects "an unknown subcommand" 'no command aspc hold nothing'

fresh
append docs/contract.md ''
append docs/contract.md 'Run `aspc queue --line`.'
rejects "another command's flag" 'aspc queue has no flag --line'

fresh
append docs/contract.md ''
append docs/contract.md 'A span over two lines: `aspc gate NAME'
append docs/contract.md '[--no-such-flag]`.'
rejects "a wrapped span" 'aspc gate has no flag --no-such-flag'

fresh
append README.md '```sh'
append README.md 'aspc upgrade --now'
append README.md '```'
rejects "a flag in a fenced block" 'aspc upgrade has no flag --now'

fresh
append README.md ''
append README.md 'Pass `--no-such-flag`.'
rejects "a flag on its own" 'no aspc command has --no-such-flag'

fresh
append plugin/skills/airspace-status/SKILL.md ''
append plugin/skills/airspace-status/SKILL.md 'Run `aspc --verbose status`.'
rejects "an unknown global flag" 'aspc has no flag --verbose'

fresh
append docs/contract.md '| 1 | `made_up` | Nothing. |'
rejects "a code exit.rs does not know" 'lists made_up, which exit.rs does not know'

fresh
append crates/airspace-proto/src/exit.rs 'Self::Deadline => Some("deadline"),'
rejects "a code the table lacks" 'lacks deadline from exit.rs'

fresh
append plugin/skills/airspace-status/SKILL.md ''
append plugin/skills/airspace-status/SKILL.md 'Then `ERROR_CODE=made_up`.'
rejects "an unknown code in a span" 'no error code made_up'

shell_row() {
    mkdir -p "$root/tests"
    printf 'refuses_a_bad_unit() {\n    true\n}\n' >"$root/tests/install.sh"
    append docs/checklist.md ''
    append docs/checklist.md '| Test | File |'
    append docs/checklist.md '|---|---|'
    append docs/checklist.md "| \`$1\` | \`tests/install.sh\` |"
}

fresh
shell_row refuses_a_bad_unit
passes "a shell test that exists"

fresh
shell_row refuses_a_good_unit
rejects "a shell test that does not exist" 'no function refuses_a_good_unit in tests/install.sh'

file_row() {
    append docs/checklist.md ''
    append docs/checklist.md '| Test | File |'
    append docs/checklist.md '|---|---|'
    append docs/checklist.md "$1"
}

fresh
file_row '| `a_queued_run_is_told_its_id`, `a_second_test_nobody_wrote` | `crates/aspc/tests/cli.rs` |'
rejects "a second test in one row" 'no function a_second_test_nobody_wrote in crates/aspc/tests/cli.rs'

fresh
file_row '| `a_row_with_no_file_nobody_wrote` | the CLI tests |'
rejects "a row with no file span" 'no test a_row_with_no_file_nobody_wrote'

fresh
printf 'fn a_test_in_the_other_file() {}\n' >"$root/crates/aspc/tests/other.rs"
file_row '| `a_queued_run_is_told_its_id`, `a_test_in_the_other_file` | `crates/aspc/tests/cli.rs`, `crates/aspc/tests/other.rs` |'
passes "two tests in two files"

fresh
rm "$root/README.md"
rejects "a missing document" 'README.md is missing'

fresh
printf '# Contract\n' >"$root/docs/contract.md"
rejects "a contract with no exit-code table" 'no exit-code table'

fresh
: >"$root/crates/airspace-proto/src/exit.rs"
rejects "an exit.rs with no codes" 'no error codes found'

fresh
status=0
sh "$check" "$work/no-such-binary" "$root" >/dev/null 2>&1 || status=$?
[ "$status" -eq 2 ] || fail "a missing binary: exit $status, expected 2"

if [ "$failures" -ne 0 ]; then
    echo "docs-check-test: $failures failures" >&2
    exit 1
fi
echo "docs-check-test: $cases cases passed"
