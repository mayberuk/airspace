#!/usr/bin/env bash
set -euo pipefail

usage() {
  echo "usage: install.sh [--enable] [--dry-run]" >&2
}

enable=0
dry_run=0
for arg in "$@"; do
  case "$arg" in
    --enable) enable=1 ;;
    --dry-run) dry_run=1 ;;
    -h | --help)
      usage
      exit 0
      ;;
    *)
      echo "install.sh: unknown argument '$arg'" >&2
      usage
      exit 64
      ;;
  esac
done

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
# The unit's ExecStart is %h/.local/bin/airspaced, so PREFIX is for tests and staging, not relocation.
bindir=${PREFIX:-$HOME/.local}/bin
unitdir=${SYSTEMD_USER_DIR:-$HOME/.config/systemd/user}
release=${CARGO_TARGET_DIR:-$root/target}/release

run() {
  printf '+'
  printf ' %q' "$@"
  printf '\n'
  if [ "$dry_run" -eq 0 ]; then
    "$@"
  fi
}

run cargo build --release --locked --manifest-path "$root/Cargo.toml" -p aspc -p airspaced
run install -D -m 0755 "$release/aspc" "$bindir/aspc"
run install -D -m 0755 "$release/airspaced" "$bindir/airspaced"
run install -D -m 0644 "$root/packaging/airspace.service" "$unitdir/airspace.service"
# Running jobs live in this unit, so a changed file could only take effect at the next boot.
if [ ! -e "$unitdir/airspace-jobs.service" ]; then
  run install -D -m 0644 "$root/packaging/airspace-jobs.service" "$unitdir/airspace-jobs.service"
fi
run systemctl --user daemon-reload
if [ "$enable" -eq 1 ]; then
  run systemctl --user enable --now airspace.service
fi
