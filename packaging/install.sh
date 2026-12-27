#!/usr/bin/env bash
set -euo pipefail

usage() {
  echo "usage: install.sh [--enable | --no-start] [--dry-run] [--bundle DIR]" >&2
}

enable=0
no_start=0
dry_run=0
help=0
bundle=
while [ "$#" -gt 0 ]; do
  case "$1" in
    --enable) enable=1 ;;
    --no-start) no_start=1 ;;
    --dry-run) dry_run=1 ;;
    --bundle)
      if [ -z "${2:-}" ]; then
        usage
        exit 64
      fi
      bundle=$2
      shift
      ;;
    -h | --help) help=1 ;;
    *)
      echo "install.sh: unknown argument '$1'" >&2
      usage
      exit 64
      ;;
  esac
  shift
done
if [ "$enable" -eq 1 ] && [ "$no_start" -eq 1 ]; then
  echo "install.sh: --enable and --no-start exclude each other" >&2
  usage
  exit 64
fi
if [ "$help" -eq 1 ]; then
  usage
  exit 0
fi

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
# The unit's ExecStart is %h/.local/bin/airspaced, so PREFIX is for tests and staging, not relocation.
bindir=${PREFIX:-$HOME/.local}/bin
unitdir=${SYSTEMD_USER_DIR:-$HOME/.config/systemd/user}
libdir=${AIRSPACE_LIB_DIR:-$HOME/.local/lib/airspace}
unit=${AIRSPACE_UNIT:-airspace.service}
if [[ ! $unit =~ ^[A-Za-z0-9._@-]+\.service$ ]]; then
  echo "install.sh: AIRSPACE_UNIT must be a service unit name" >&2
  exit 64
fi
holder=${unit%.service}-jobs.service

run() {
  printf '+'
  printf ' %q' "$@"
  printf '\n'
  if [ "$dry_run" -eq 0 ]; then
    "$@"
  fi
}

built=
pending_links=0
finish() {
  local status=$?
  if [ "$pending_links" -eq 1 ]; then
    local reason="airspaced did not start"
    if [ "$no_start" -eq 0 ]; then
      run systemctl --user stop "$unit" || true
    else
      reason="the links could not all be made"
    fi
    run rm -f -- "$bindir/aspc" "$bindir/airspaced" "$libdir/current"
    echo "install.sh: $reason, so the links were removed" >&2
    status=1
  fi
  if [ -n "$built" ]; then
    rm -f -- "$built/bin/aspc" "$built/bin/airspaced" "$built/units/airspace.service" \
      "$built/units/airspace-jobs.service" "$built/install.sh" "$built/uninstall.sh" \
      "$built/MANIFEST.json"
  fi
  exit "$status"
}
trap finish EXIT

if [ -n "$bundle" ]; then
  if ! bundle=$(cd "$bundle" && pwd); then
    exit 64
  fi
else
  if [ ! -f "$root/packaging/bundle.sh" ]; then
    echo "install.sh: there is no checkout here to build from; pass --bundle DIR" >&2
    exit 64
  fi
  if [ "$dry_run" -eq 1 ]; then
    bundle=BUNDLE
  else
    bundle=$(mktemp -d)
    built=$bundle
  fi
  run bash "$root/packaging/bundle.sh" "$bundle"
fi

# A binary that is a file, or a link that leads elsewhere, is an install this script did not
# finish making and must not replace.
installed=0
if [ -e "$libdir/current" ] || [ -L "$libdir/current" ]; then
  installed=1
fi
for file in "$bindir/aspc" "$bindir/airspaced"; do
  if [ -L "$file" ]; then
    if [[ $(readlink "$file") != "$libdir/current/"* ]]; then
      installed=1
    fi
  elif [ -e "$file" ]; then
    installed=1
  fi
done

printf '+ %q import %q\n' "$bundle/bin/aspc" "$bundle"
if [ "$dry_run" -eq 1 ]; then
  version=COMMIT
else
  version=$("$bundle/bin/aspc" import "$bundle")
fi

if [ "$installed" -eq 1 ]; then
  if [ "$enable" -eq 1 ]; then
    echo "install.sh: --enable is ignored, as an install already exists" >&2
  fi
  # A plain install's aspc is too old to know the upgrade command.
  client=aspc
  if [ ! -L "$libdir/current" ]; then
    client=$libdir/$version/bin/aspc
  fi
  echo "no CI on this machine? add --no-ci-fence"
  echo "imported $version; to switch to it, run: $client upgrade --when-safe"
  exit 0
fi

if [ "$no_start" -eq 0 ] && [ "$dry_run" -eq 0 ] && ! command -v systemctl >/dev/null; then
  echo "install.sh: systemctl is missing, so airspaced cannot be started; nothing was linked" >&2
  exit 1
fi

install_unit() {
  run install -D -m 0644 "$libdir/$version/units/$1" "$unitdir/$2"
  if [ "$unit" != airspace.service ]; then
    run sed -i "s/airspace-jobs\.service/$holder/g" "$unitdir/$2"
  fi
}

# Replaces by rename, so an interrupted change leaves the old link or the new one.
link() {
  local new
  new=$(dirname "$2")/.$(basename "$2").new
  run ln -sfn "$1" "$new"
  run mv -T "$new" "$2"
}

daemon_answers() {
  local try
  if [ "$dry_run" -eq 1 ]; then
    return 0
  fi
  # A simple service counts as started before the daemon has opened its socket.
  for ((try = 0; try < 150; try++)); do
    if "$bindir/aspc" --no-local queue >/dev/null 2>&1; then
      return 0
    fi
    sleep 0.2
  done
  return 1
}

# Identical means an interrupted first install of this release left it, so a rerun may replace it.
if [ "$dry_run" -eq 0 ] && { [ -e "$unitdir/$unit" ] || [ -L "$unitdir/$unit" ]; }; then
  if [ ! -f "$unitdir/$unit" ] || [ "$(sha256sum <"$unitdir/$unit")" != \
    "$(sed "s/airspace-jobs\.service/$holder/g" "$libdir/$version/units/airspace.service" | sha256sum)" ]; then
    echo "install.sh: $unitdir/$unit is not from this release. Version $version was imported, but the file was not changed and nothing was linked or started. If it belongs to another program, leave it alone." >&2
    exit 1
  fi
fi

install_unit airspace.service "$unit"
# Running jobs live in this unit, so a changed file could only take effect at the next boot.
if [ ! -e "$unitdir/$holder" ]; then
  install_unit airspace-jobs.service "$holder"
fi
run mkdir -p "$bindir" "$libdir"
pending_links=1
# These dangle until `current` exists, which makes that one rename the activation.
link "$libdir/current/bin/aspc" "$bindir/aspc"
link "$libdir/current/bin/airspaced" "$bindir/airspaced"
link "$version" "$libdir/current"
if [ "$no_start" -eq 1 ]; then
  pending_links=0
  if [ "$dry_run" -eq 0 ]; then
    echo "airspace is installed and not started; to start it, run: systemctl --user daemon-reload && systemctl --user enable --now $unit"
  fi
  exit 0
fi
run systemctl --user daemon-reload
run systemctl --user restart "$unit"
if ! daemon_answers; then
  exit 1
fi
pending_links=0
if [ "$enable" -eq 1 ]; then
  run systemctl --user enable "$unit"
fi
