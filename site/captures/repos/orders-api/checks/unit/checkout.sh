#!/bin/sh
set -eu
# Each shard's temporary folder has the same parent, so every shard of a gate sees this lock.
exec 9>"${AIRSPACE_TMPDIR:?}/../orders-api-sequence.lock"
flock 9
printf 'checkout: reserving invoice numbers\n'
sleep 6
printf 'checkout: totals match\n'
