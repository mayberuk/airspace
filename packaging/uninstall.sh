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
libdir=${AIRSPACE_LIB_DIR:-$HOME/.local/lib/airspace}
unit=${AIRSPACE_UNIT:-airspace.service}
if [[ ! $unit =~ ^[A-Za-z0-9._@-]+\.service$ ]]; then
  echo "uninstall.sh: AIRSPACE_UNIT must be a service unit name" >&2
  exit 64
fi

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

soft systemctl --user stop "$unit"
soft systemctl --user disable "$unit"
# The owner file keeps local commands out of the folder, and no daemon is left to serve it.
run rm -f -- "$state_dir/daemon.json"
run rm -f -- "$bindir/aspc" "$bindir/airspaced" "$unitdir/$unit"
soft systemctl --user daemon-reload

# Jobs outlive the daemon, and their shims keep running from the version that started them.
runs_from() {
  local real
  real=$(realpath -- "$1")
  [ -n "$(find /proc/[0-9]*/exe -maxdepth 0 -lname "$real/*" 2>/dev/null)" ]
}

# Removes a version's files by name; its folders, empty, stay.
remove_version() {
  local dir=$1 name files=()
  for name in MANIFEST.json bin/aspc bin/airspaced units/airspace.service \
    units/airspace-jobs.service install.sh uninstall.sh saved/machine.toml "saved/$unit"; do
    if [ -e "$dir/$name" ]; then
      files+=("$dir/$name")
    fi
  done
  for name in "$dir/saved/$unit.d"/*.conf; do
    if [ -e "$name" ]; then
      files+=("$name")
    fi
  done
  if [ "${#files[@]}" -gt 0 ]; then
    run rm -f -- "${files[@]}"
  fi
}

for link in "$libdir/current" "$libdir/previous"; do
  if [ -L "$link" ]; then
    run rm -f -- "$link"
  fi
done
for dir in "$libdir"/*; do
  if [ -L "$dir" ] || [ ! -d "$dir" ] ||
    [[ ! ${dir##*/} =~ ^([0-9a-f]{40}(-dirty)?|legacy-[0-9a-f]{8})$ ]]; then
    continue
  fi
  if [ "$dry_run" -eq 0 ] && runs_from "$dir"; then
    echo "uninstall.sh: keeping $dir, as a process still runs from it" >&2
    continue
  fi
  remove_version "$dir"
done
