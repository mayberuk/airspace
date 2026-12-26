#!/bin/sh
# Fails only while another shard holds the sequence lock, and passes when run alone.
set -eu
exec 9>"${AIRSPACE_TMPDIR:?}/../orders-api-sequence.lock"
printf 'invoice numbers: expecting an unused sequence\n'
attempt=0
while [ "$attempt" -lt 40 ]; do
    if ! flock --nonblock 9; then
        printf 'invoice numbers: another shard is using the sequence\n' >&2
        exit 1
    fi
    flock --unlock 9
    sleep 0.1
    attempt=$((attempt + 1))
done
printf 'invoice numbers: numbered in order\n'
