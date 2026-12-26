#!/bin/sh
# Judges every CI job's result, including whether a skipped job was allowed to skip.
set -eu

jobs_table='changes always
tooling always
secrets always
lint rust
test rust
msrv rust
arm64 rust
packaging packaging
docs docs
plugin plugin
site site
contribution contribution'

if [ "${1-}" = --jobs ]; then
  printf '%s\n' "$jobs_table"
  exit 0
fi

# Slurping rejects empty input and trailing documents, which plain jq accepts.
if ! printf '%s' "${NEEDS-}" | jq -es 'length == 1 and (.[0] | type == "object")' >/dev/null 2>&1; then
  echo 'ci-ok: NEEDS is not valid JSON' >&2
  exit 1
fi

printf '%s' "$NEEDS" | jq -r --arg table "$jobs_table" '
  . as $needs
  | [$table | split("\n")[] | split(" ") | {job: .[0], group: .[1]}] as $jobs
  | (reduce ($jobs[] | select(.group != "always") | .group) as $g ({};
      .[$g] = ([$needs.changes | .outputs? | .[$g]?] | first))) as $verdict
  | [
      ($verdict | to_entries[] | select(.value != "true" and .value != "false")
        | "changes gave no verdict for \(.key) (output neither true nor false)"),
      ($jobs[] | .job as $job | .group as $g
        | if ($needs | has($job) | not) then "job \($job) is missing"
          elif ($needs[$job] | .result?) == "skipped" and ($g == "always" or $verdict[$g] == "true")
          then "\($job) was skipped but this change needs it"
          else empty end),
      ($needs | keys_unsorted[] | . as $job
        | select(any($jobs[]; .job == $job) | not) | "unknown job \($job)"),
      ($needs | to_entries[] | .key as $job | ([.value | .result?] | first) as $result
        | select($result != "success" and $result != "skipped")
        | "\($job) ended \($result)")
    ] as $problems
  | if ($problems | length) > 0 then
      $problems | map("ci-ok: \(.)\n") | add | halt_error(1)
    else
      ([$needs[] | select(.result == "success")] | length) as $passed
      | "ci-ok: \($passed) jobs passed, \(($needs | length) - $passed) not needed"
    end
'
