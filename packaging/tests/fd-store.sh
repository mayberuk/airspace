#!/usr/bin/env bash
# Stores files of secret memory in systemd's file store from a real service with this process's id
# in its name, and reads them back after a restart and after a stop and start. It never reloads the
# manager: that would act on every service of the account.
set -euo pipefail

require=0
case "${1:-}" in
  "") ;;
  --require) require=1 ;;
  *)
    echo "usage: fd-store.sh [--require]" >&2
    exit 64
    ;;
esac

if ! systemctl --user show -p Version >/dev/null 2>&1 || [ ! -d "${XDG_RUNTIME_DIR:-}" ]; then
  echo "skipped: no user manager"
  exit "$require"
fi

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
built=$(cargo test --manifest-path "$root/Cargo.toml" -p airspace-host --test fd_store --locked \
  --no-run --message-format=json)
bin=$(grep -o '"executable":"[^"]*/fd_store-[0-9a-f]*"' <<<"$built" | cut -d'"' -f4)
if [ ! -x "$bin" ]; then
  echo "fd-store: cargo built no fd_store test binary" >&2
  exit 1
fi

probe=$(AIRSPACE_FD_STORE_PROBE=1 "$bin" fd_store_service --exact --nocapture)
if ! grep -q 'secret memory: ok' <<<"$probe"; then
  echo "skipped: $(grep -o 'secret memory: .*' <<<"$probe")"
  exit "$require"
fi

name=airspace-fdt$$
service=$name.service
unitdir=$XDG_RUNTIME_DIR/systemd/user

show() { systemctl --user show -p "$1" --value -- "$service"; }

if [ -e "$unitdir/$service" ] || [ "$(show LoadState)" != not-found ]; then
  echo "fd-store: $service already exists" >&2
  exit 1
fi

work=$(mktemp -d)
checks=0

cleanup() {
  local status=$?
  set +e
  if [ "$status" -ne 0 ]; then
    echo "fd-store: failed; the report is in $work" >&2
    journalctl --user -u "$service" -n 40 --no-pager >&2
  fi
  systemctl --user stop "$service" 2>/dev/null
  # A preserved store outlives the stop, and holds locked memory until it is cleared.
  systemctl --user clean --what=fdstore "$service" 2>/dev/null
  rm -f -- "$unitdir/$service"
  systemctl --user reset-failed "$service" 2>/dev/null
  exit "$status"
}
trap cleanup EXIT

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

expect_eq() {
  [ "$2" = "$3" ] || fail "$1: expected '$2', found '$3'"
  checks=$((checks + 1))
}

mkdir -p "$unitdir"
printf '%s\n' '[Service]' 'Type=notify' 'NotifyAccess=main' 'TimeoutStartSec=20' \
  'FileDescriptorStoreMax=2' 'FileDescriptorStorePreserve=yes' \
  "Environment=AIRSPACE_FD_STORE_DIR=$work AIRSPACE_STATE_DIR=$work/state AIRSPACE_SOCKET=$work/aspc.sock AIRSPACE_CONFIG=$work/machine.toml" \
  "ExecStart=$bin fd_store_service --exact --nocapture" >"$unitdir/$service"

# The service writes its report before it says it is ready, so it is there when the step returns.
step() {
  rm -f -- "$work/report"
  "$@"
  [ -s "$work/report" ] || fail "no report after: $*"
}
table() { systemd-analyze --user fdstore "$service"; }
# The inode column of the real table, read apart from the parser under test.
listed() { table | awk 'NR > 1 { print $1, $4 }' | sort; }
inode_of() { awk -v wanted="$1" '$1 == "stored" && $2 == wanted { print $3 }' "$work/first"; }

step systemctl --user start "$service"
cp "$work/report" "$work/first"
inputs=$(inode_of first)
second=$(inode_of second)
third=$(inode_of third)
expect_eq "answers of a store of two" \
  "stored first $inputs Ok(())
stored duplicate $inputs Err(Refused)
stored wrong-inode $inputs Err(Refused)
stored second $second Ok(())
stored third $third Err(Full)" "$(<"$work/first")"
echo "the table systemd prints:"
table
both="inputs $inputs
second $second"
expect_eq "the store" "$both" "$(listed)"

kept="kept inputs $inputs 'airspace round trip' 'slot bytes'
kept second $second 'second file' 'slot bytes'"
stop_start() {
  systemctl --user stop "$service"
  expect_eq "the service after a stop" inactive "$(show ActiveState)"
  expect_eq "the store of the stopped service" "$both" "$(listed)"
  systemctl --user start "$service"
}
for how in restart stop_start; do
  if [ "$how" = restart ]; then
    step systemctl --user restart "$service"
  else
    step stop_start
  fi
  expect_eq "files after $how" "$kept" "$(sort "$work/report")"
  expect_eq "the store after $how" "$both" "$(listed)"
  echo "$how: both files came back with their inodes and contents"
done

touch "$work/remove"
step systemctl --user restart "$service"
expect_eq "files handed to the run that removes them" "$kept" "$(sort "$work/report")"
expect_eq "the store after a removal" "" "$(listed)"
rm -- "$work/remove"
step systemctl --user restart "$service"
expect_eq "files after a removal" "" "$(grep '^kept' "$work/report" || true)"
expect_eq "stores into the emptied store" 5 "$(grep -c '^stored' "$work/report")"
echo "a removed file is not passed to the next start"

echo "fd-store: ok ($checks checks)"
