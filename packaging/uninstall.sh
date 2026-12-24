#!/usr/bin/env bash
set -euo pipefail

usage() {
  echo "usage: uninstall.sh [--dry-run]" >&2
}

dry_run=0
for arg in "$@"; do
  case "$arg" in
    --dry-run) dry_run=1 ;;
    -h | --help)
      usage
      exit 0
      ;;
    *)
      echo "uninstall.sh: unknown argument '$arg'" >&2
      usage
      exit 64
      ;;
  esac
done

bindir=${PREFIX:-$HOME/.local}/bin
unitdir=${SYSTEMD_USER_DIR:-$HOME/.config/systemd/user}

# The daemon's state folder rule, so that the owner file is looked for where it was written.
pointer=${XDG_CONFIG_HOME:-$HOME/.config}/airspace/state-dir
if [ -n "${AIRSPACE_STATE_DIR:-}" ]; then
  state_dir=$AIRSPACE_STATE_DIR
elif [ -e "$pointer" ]; then
  if ! mapfile -t lines <"$pointer" || [ "${#lines[@]}" -ne 1 ] ||
    [[ ${lines[0]} != /* || ${lines[0]} == *$'\r'* ]]; then
    echo "uninstall.sh: $pointer must hold one absolute path" >&2
    exit 65
  fi
  state_dir=${lines[0]}
else
  state_dir=${XDG_STATE_HOME:-$HOME/.local/state}/airspace
fi

run() {
  printf '+'
  printf ' %q' "$@"
  printf '\n'
  if [ "$dry_run" -eq 0 ]; then
    "$@"
  fi
}

# A partial install has no loaded unit or no user session; the files must still go.
soft() {
  run "$@" || true
}

soft systemctl --user stop airspace.service
soft systemctl --user disable airspace.service
# The owner file keeps local commands out of the folder, and no daemon is left to serve it.
run rm -f -- "$state_dir/daemon.json"
run rm -f -- "$bindir/aspc" "$bindir/airspaced" "$unitdir/airspace.service"
soft systemctl --user daemon-reload
