#!/bin/sh
set -eu

fail() {
    printf 'catalog-drift: %s\n' "$1" >&2
    exit 2
}

command -v jq >/dev/null 2>&1 || fail "jq is required"
[ "$#" -eq 1 ] || fail "usage: catalog-drift.sh <catalog.json>"
[ -f "$1" ] && [ -r "$1" ] || fail "not a readable regular file: $1"

case $0 in
    /*) script_dir=${0%/*} ;;
    */*) script_dir=./${0%/*} ;;
    *) script_dir=. ;;
esac

pairs=$(jq -rs '
    if length != 1 or (.[0] | type) != "object" then error("expected one JSON object")
    else .[0] end
    | if .version != 1 then error("catalog version must be 1")
      elif (.rules | type) != "array" then error("catalog rules must be an array")
      else .rules[] end
    | select(.airspace != null) | [.airspace, .id] | @tsv
' < "$1") || fail "could not read catalog: $1"

status=0
verdict=$(printf '%s\n' "$pairs" | awk -F '\t' '
    FILENAME != "-" {
        gsub(/^[[:space:]]+|[[:space:]]+$/, "")
        if ($0 != "" && $0 !~ /^#/) listed[$0] = 1
        next
    }
    $0 != "" {
        id = $1
        if (!(id in listed)) {
            printf "unknown: %s (dp id: %s)\n", id, $2
            drift = 1
        } else {
            count[id]++
            dp_ids[id] = count[id] == 1 ? $2 : dp_ids[id] ", " $2
        }
    }
    END {
        for (id in listed) {
            total++
            if (count[id] == 0) {
                printf "missing: %s\n", id
                drift = 1
            } else if (count[id] > 1) {
                printf "duplicate: %s (dp ids: %s)\n", id, dp_ids[id]
                drift = 1
            }
        }
        if (drift) exit 3
        printf "%d rule ids match the catalog\n", total
    }
' "$script_dir/rule-ids.txt" -) || status=$?

case $status in
    0) printf '%s\n' "$verdict" ;;
    3)
        sorted=$(printf '%s\n' "$verdict" | LC_ALL=C sort) || fail "could not sort catalog drift"
        printf '%s\n' "$sorted"
        exit 1
        ;;
    *) fail "could not read rule-ids.txt or compare rule ids" ;;
esac
