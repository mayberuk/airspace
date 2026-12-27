#!/bin/sh
# Checks that the tests, aspc commands, flags and error codes the documents name exist, and that
# AGENTS.md lists the crates.
# usage: docs-check.sh ASPC_BINARY [ROOT]
set -eu

if [ $# -lt 1 ] || [ ! -x "$1" ]; then
    echo "usage: docs-check.sh ASPC_BINARY [ROOT]" >&2
    exit 2
fi
aspc=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
cd "${2:-$(dirname "$0")/../..}"

work=$(mktemp -d)
trap 'rm -f "$work"/*; rmdir "$work"' EXIT
: >"$work/mismatches"

mismatch() {
    printf '%s\n' "$*" >>"$work/mismatches"
}

for document in docs/checklist.md docs/contract.md README.md \
    plugin/skills/airspace-status/SKILL.md crates/airspace-proto/src/exit.rs; do
    if [ ! -f "$document" ]; then
        echo "docs-check: $document is missing" >&2
        exit 1
    fi
done

if [ ! -f AGENTS.md ]; then
    mismatch "AGENTS.md: the file is missing"
else
    awk -F'|' '
    /^\| *Crate *\|/ { inside = 1; next }
    !/^\|/ { inside = 0 }
    inside && !/^\|[-| :]+$/ { name = $2; gsub(/[ `]/, "", name); print name }
    ' AGENTS.md >"$work/listed"
    for manifest in crates/*/Cargo.toml; do
        [ -f "$manifest" ] || continue
        crate=${manifest%/Cargo.toml}
        printf '%s\n' "${crate#crates/}"
    done >"$work/crates"
    if [ ! -s "$work/listed" ]; then
        mismatch "AGENTS.md: the crate table has no rows"
    else
        while IFS= read -r crate; do
            grep -qxF -e "$crate" "$work/listed" ||
                mismatch "AGENTS.md: crate $crate is not in the crate table"
        done <"$work/crates"
        while IFS= read -r crate; do
            grep -qxF -e "$crate" "$work/crates" ||
                mismatch "AGENTS.md: the crate table lists $crate, which crates/ does not have"
        done <"$work/listed"
    fi
fi

# Prints one "kind|line|name|files" record for each test the checklist names. A table's test column
# is the one headed "Test" or "Named test"; outside tables only names of four words or more count,
# so that field names are not taken for tests.
checklist_names() {
    awk '
    function spans(cell, out,    parts, n, i, count) {
        n = split(cell, parts, "`")
        count = 0
        for (i = 2; i <= n; i += 2) out[++count] = parts[i]
        return count
    }
    function is_name(s) { return s ~ /^[a-z][a-z0-9]*(_[a-z0-9]+)+$/ }
    function is_file(s) { return s ~ /\/.*\.(rs|sh)(:[0-9]+)?$/ }
    !/^\|/ {
        test_column = 0
        file_column = 0
        n = spans($0, found)
        for (i = 1; i <= n; i++)
            if (found[i] ~ /^[a-z][a-z0-9]*(_[a-z0-9]+){3,}$/) print "any|" NR "|" found[i] "|"
        next
    }
    {
        columns = split($0, cell, "|")
        if (!test_column) {
            for (i = 2; i < columns; i++) {
                if (cell[i] ~ /^ *(Named test|Test) *$/) test_column = i
                if (cell[i] ~ /^ *File *$/) file_column = i
            }
            next
        }
        if ($0 ~ /^\|[-| :]+$/) next
        n = spans(cell[test_column], found)
        if (file_column) {
            paths = spans(cell[file_column], path)
            files = ""
            for (j = 1; j <= paths; j++) files = files (j > 1 ? " " : "") path[j]
            for (i = 1; i <= n; i++)
                if (i == 1 || is_name(found[i]))
                    print (paths ? "row" : "any") "|" NR "|" found[i] "|" files
            next
        }
        waiting = 0
        for (i = 1; i <= n; i++) {
            if (is_name(found[i])) pending[++waiting] = found[i]
            else if (is_file(found[i])) {
                for (j = 1; j <= waiting; j++) print "row|" NR "|" pending[j] "|" found[i]
                waiting = 0
            }
        }
        for (j = 1; j <= waiting; j++) print "any|" NR "|" pending[j] "|"
    }
    ' docs/checklist.md
}

has_function() {
    case $2 in
        *.sh) grep -Eq "^[[:space:]]*$1[[:space:]]*\(\)" "$2" ;;
        *) grep -Eq "(^|[^A-Za-z0-9_])fn $1[[:space:]]*[<(]" "$2" ;;
    esac
}

checklist_names >"$work/tests"
if ! grep -q '^row|' "$work/tests"; then
    mismatch "docs/checklist.md: no table row names a test and a file"
fi
while IFS='|' read -r kind line name files; do
    if [ "$kind" = any ]; then
        if ! grep -rEq "(^|[^A-Za-z0-9_])fn ${name}[[:space:]]*[<(]" crates; then
            mismatch "docs/checklist.md:$line: no test $name"
        fi
        continue
    fi
    found=
    searched=
    for file in $files; do
        file=${file%%:*}
        if [ ! -f "$file" ]; then
            mismatch "docs/checklist.md:$line: $name is named in $file, which does not exist"
            found=yes
        elif has_function "$name" "$file"; then
            found=yes
        fi
        searched="$searched${searched:+ or }$file"
    done
    [ -n "$found" ] || mismatch "docs/checklist.md:$line: no function $name in $searched"
done <"$work/tests"

# Prints every code span of a markdown file, and every line of its fenced blocks.
code_spans() {
    awk '
    function flush(    parts, n, i) {
        n = split(text, parts, "`")
        for (i = 2; i <= n; i += 2) print parts[i]
        text = ""
    }
    /^[ \t]*```/ { flush(); fenced = !fenced; next }
    fenced { print; next }
    /^[ \t]*$/ || /^#/ { flush() }
    { text = text " " $0 }
    END { flush() }
    ' "$1"
}

# Writes the help of one aspc command to $help; fails when there is no such command.
help_of() {
    help=$work/help$(printf '%s' "$1" | tr ' ' '_')
    if [ ! -f "$help" ]; then
        # shellcheck disable=SC2086
        if ! "$aspc" $1 --help >"$help.new" 2>/dev/null; then
            return 1
        fi
        mv "$help.new" "$help"
    fi
}

flags_in() {
    sed -n 's/^ *\(-[A-Za-z], \)\{0,1\}\(--[a-z][a-z0-9-]*\).*/\2/p' "$1"
}

subcommands_in() {
    sed -n '/^Commands:/,/^$/s/^  \([a-z][a-z-]*\).*/\1/p' "$1" | grep -vx help || true
}

all_flags() {
    help_of ''
    flags_in "$help"
    for command in $(subcommands_in "$help"); do
        help_of "$command" || continue
        flags_in "$help"
        for sub in $(subcommands_in "$help"); do
            help_of "$command $sub" || continue
            flags_in "$help"
        done
    done
}

all_flags | sort -u >"$work/every_flag"
# Flags of airspaced, systemctl and the packaging scripts, which documents also name on their own.
printf '%s\n' --state-dir --print-config --user --enable --dry-run --bundle --allow-dirty \
    --stop-jobs >"$work/other_flags"

flag_of() {
    printf '%s\n' "$1" | sed -n 's/^\(--[a-z][a-z0-9-]*\).*/\1/p'
}

check_span() {
    document=$1
    span=$2
    set -f
    # shellcheck disable=SC2046
    set -- $(printf '%s' "$span" | tr -d '][(),"'\''')
    set +f
    case ${1:-} in
        --?*)
            for word in "$@"; do
                flag=$(flag_of "$word")
                if [ -n "$flag" ] && ! grep -qx -e "$flag" "$work/every_flag" "$work/other_flags"; then
                    mismatch "$document: no aspc command has $flag (in \`$span\`)"
                fi
            done
            return
            ;;
    esac
    while [ $# -gt 0 ]; do
        case $1 in
            aspc | */aspc) break ;;
        esac
        shift
    done
    [ $# -gt 1 ] || return 0
    shift
    help_of ''
    while [ $# -gt 0 ]; do
        case $1 in
            --?*)
                if ! flags_in "$help" | grep -qx -e "$(flag_of "$1")"; then
                    mismatch "$document: aspc has no flag $1 (in \`$span\`)"
                fi
                if [ "$1" = --socket ] && [ $# -gt 1 ]; then
                    shift
                fi
                shift
                ;;
            *) break ;;
        esac
    done
    command=${1:-}
    printf '%s\n' "$command" | grep -Eqx '[a-z][a-z-]*' || return 0
    shift
    if ! help_of "$command"; then
        mismatch "$document: no command aspc $command (in \`$span\`)"
        return 0
    fi
    subs=$(subcommands_in "$help")
    helps=$help
    if [ -n "$subs" ] && printf '%s\n' "${1:-}" | grep -Eqx '[a-z][a-z-]*'; then
        sub=$1
        shift
        if ! printf '%s\n' "$subs" | grep -qx -e "$sub"; then
            mismatch "$document: no command aspc $command $sub (in \`$span\`)"
            return 0
        fi
        # "list or show or use" names several subcommands, so a flag may belong to any of them.
        if [ "${1:-}" = or ] || [ "${2:-}" = or ]; then
            for each in $subs; do
                help_of "$command $each"
                helps="$helps $help"
            done
        else
            help_of "$command $sub"
            helps="$helps $help"
        fi
        command="$command $sub"
    fi
    for word in "$@"; do
        case $word in
            -- | '|' | '&&' | '||' | ';') break ;;
        esac
        flag=$(flag_of "$word")
        [ -n "$flag" ] || continue
        # shellcheck disable=SC2086
        if ! for one in $helps; do flags_in "$one"; done | grep -qx -e "$flag"; then
            mismatch "$document: aspc $command has no flag $flag (in \`$span\`)"
        fi
    done
}

# shellcheck disable=SC2016
table_codes=$(awk -F'|' '
    /^## / { inside = ($0 == "## Exit codes"); table = 0 }
    inside && /^\| *Code *\| *Slug/ { table = 1; next }
    table && !/^\|/ { table = 0 }
    table { n = split($3, parts, "`"); for (i = 2; i <= n; i += 2) print parts[i] }
    ' docs/contract.md)
enum_codes=$(sed -n 's/.*Self::[A-Za-z]* => Some("\([a-z_]*\)").*/\1/p' crates/airspace-proto/src/exit.rs)
# Some codes are printed by aspc alone and are not in the enum.
printed_codes=$(find crates/aspc/src -name '*.rs' -exec grep -ho 'ERROR_CODE=[a-z_]*' {} + |
    sed 's/^ERROR_CODE=//')
known_codes=$(printf '%s\n%s\n' "$enum_codes" "$printed_codes")

if [ -z "$table_codes" ]; then
    mismatch "docs/contract.md: no exit-code table under \"## Exit codes\""
fi
if [ -z "$enum_codes" ]; then
    mismatch "crates/airspace-proto/src/exit.rs: no error codes found"
fi
for code in $table_codes; do
    if ! printf '%s\n' "$known_codes" | grep -qx -e "$code"; then
        mismatch "docs/contract.md: the exit-code table lists $code, which exit.rs does not know"
    fi
done
for code in $enum_codes; do
    if ! printf '%s\n' "$table_codes" | grep -qx -e "$code"; then
        mismatch "docs/contract.md: the exit-code table lacks $code from exit.rs"
    fi
done

# The install and agent guides also pass arguments to aspc without naming it: after "mcp", in an
# MCP client's "args" list and after the install script's "sh -s --".
implied_aspc() {
    sed -e 's/^mcp /aspc mcp /' \
        -e 's/^.*args"\{0,1\} *[=:] *\[ *"mcp"/aspc mcp/' \
        -e 's/^.*| *sh -s -- /aspc setup /'
}

for document in docs/contract.md README.md plugin/skills/airspace-status/SKILL.md \
    docs/install.md docs/agents.md; do
    # The self-test's small trees have neither guide.
    [ -f "$document" ] || continue
    case $document in
        docs/install.md | docs/agents.md) code_spans "$document" | implied_aspc >"$work/spans" ;;
        *) code_spans "$document" >"$work/spans" ;;
    esac
    while IFS= read -r span; do
        case $span in
            *aspc* | --*) check_span "$document" "$span" ;;
        esac
        for code in $(printf '%s\n' "$span" | grep -o 'ERROR_CODE=[a-z_]*' | sed 's/^ERROR_CODE=//'); do
            if ! printf '%s\n' "$known_codes" | grep -qx -e "$code"; then
                mismatch "$document: no error code $code (in \`$span\`)"
            fi
        done
    done <"$work/spans"
done

if [ -s "$work/mismatches" ]; then
    cat "$work/mismatches"
    exit 1
fi
