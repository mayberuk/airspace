#!/usr/bin/env bash
set -euo pipefail

usage() {
  echo "usage: uninstall.sh [--dry-run] [--stop-jobs]" >&2
}

dry_run=0
stop_jobs=0
for arg in "$@"; do
  case "$arg" in
    --dry-run) dry_run=1 ;;
    --stop-jobs) stop_jobs=1 ;;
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
holder=${unit%.service}-jobs.service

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

# Prints a unit's cgroup folder, or nothing. An empty or root group must never reach cgroup.kill.
group_of() {
  local group
  group=$(systemctl --user show -p ControlGroup --value "$1" 2>/dev/null) || return 0
  if [[ $group == /?* ]]; then
    printf '/sys/fs/cgroup%s\n' "$group"
  fi
}

populated() {
  [ -n "$1" ] && [ -r "$1/cgroup.events" ] && [[ $(<"$1/cgroup.events") == *"populated 1"* ]]
}

wait_empty() {
  local try
  for ((try = 0; try < 300; try++)); do
    populated "$1" || return 0
    sleep 0.1
  done
  return 1
}

# The groups are looked up while their units still run.
service_group=
jobs_group=
holder_group=
was_active=0
if [ "$dry_run" -eq 0 ]; then
  # Without an answer nobody can tell whether jobs run in the holder.
  if [ -e "$unitdir/$holder" ] &&
    ! systemctl --user show -p ControlGroup --value "$holder" >/dev/null 2>&1; then
    echo "uninstall.sh: the user manager does not answer; nothing was removed" >&2
    exit 69
  fi
  service_group=$(group_of "$unit")
  holder_group=$(group_of "$holder")
  jobs_group=${holder_group:+$holder_group/jobs}
  if systemctl --user is-active --quiet "$unit"; then
    was_active=1
  fi
fi

# Removing the unit drops what systemd stores for queued work. The daemon's queue says how much;
# with no daemon to answer, the stored files are counted.
waiting=
if [ "$dry_run" -eq 0 ]; then
  if [ "$was_active" -eq 1 ] && listing=$("$bindir/aspc" --no-local queue --json); then
    entries=$(grep -o '"position":' <<<"$listing" || true)
    if [ -n "$entries" ]; then
      waiting="$(wc -l <<<"$entries") queued jobs"
    fi
  else
    stored=$(systemctl --user show -p NFileDescriptorStore --value "$unit" 2>/dev/null || true)
    if [[ $stored =~ ^[1-9][0-9]*$ ]]; then
      waiting="$stored stored launch inputs of unfinished work"
    fi
  fi
fi
if [ -n "$waiting" ] && [ "$stop_jobs" -eq 0 ]; then
  echo "uninstall.sh: this would drop $waiting; wait for them or pass --stop-jobs" >&2
  exit 75
fi

soft systemctl --user stop "$unit"
if [ "$dry_run" -eq 0 ] && systemctl --user is-active --quiet "$unit"; then
  echo "uninstall.sh: $unit did not stop; nothing was removed" >&2
  exit 1
fi

# A daemon that predates the holder leaves its jobs in the service's own group.
for group in "$jobs_group" "$service_group"; do
  populated "$group" || continue
  if [ "$stop_jobs" -eq 0 ]; then
    if [ "$was_active" -eq 1 ]; then
      soft systemctl --user start "$unit"
    fi
    echo "uninstall.sh: jobs are still running; wait for them or pass --stop-jobs" >&2
    exit 75
  fi
  printf '+ write 1 to %q\n' "$group/cgroup.kill"
  echo 1 >"$group/cgroup.kill"
done
for group in "$jobs_group" "$service_group"; do
  if ! wait_empty "$group"; then
    echo "uninstall.sh: processes are left in $group; no unit or file was removed" >&2
    exit 1
  fi
done

# Without --no-reload, disable would reload the manager on its own.
soft systemctl --user disable --no-reload "$unit"

holder_file=()
if [ -e "$unitdir/$holder" ]; then
  holder_file=("$unitdir/$holder")
  dropin_dir=${XDG_RUNTIME_DIR:-/run/user/$(id -u)}/systemd/user/$holder.d
  dropin=$dropin_dir/50-uninstall.conf
  echo "uninstall.sh: reloading the user manager once, which acts on every service of this account, so that $holder can be stopped"
  run mkdir -p "$dropin_dir"
  printf '+ write RefuseManualStop=no to %q\n' "$dropin"
  if [ "$dry_run" -eq 0 ]; then
    printf '[Unit]\nRefuseManualStop=no\n' >"$dropin"
  fi
  soft systemctl --user daemon-reload
  soft systemctl --user stop "$holder"
  stopped=1
  if [ "$dry_run" -eq 0 ]; then
    if systemctl --user is-active --quiet "$holder"; then
      stopped=0
    fi
  fi
  run rm -f -- "$dropin"
  if [ "$stopped" -eq 0 ]; then
    echo "uninstall.sh: $holder did not stop; no unit or file was removed" >&2
    exit 1
  fi
  if [ "$dry_run" -eq 0 ] && ! wait_empty "$holder_group"; then
    echo "uninstall.sh: processes are left in $holder; no unit or file was removed" >&2
    exit 1
  fi
fi

if [ -n "$waiting" ]; then
  echo "uninstall.sh: dropping $waiting" >&2
fi
# The store, with the secrets in it, outlives the stop and the removal of the unit file. systemd
# cleans only an inactive unit, so a failed one is reset first.
soft systemctl --user reset-failed "$unit"
run systemctl --user clean --what=fdstore "$unit" ||
  echo "uninstall.sh: systemd may keep stored launch inputs until logout" >&2

# Prints why the socket $1 must stay, or nothing when a connection to it would be refused, which is
# when the kernel lists no listener for it. A failed request by aspc would not show that.
why_kept() {
  local table flags path
  if ! table=$(cat /proc/net/unix 2>/dev/null); then
    echo "whether a process listens on it cannot be told"
    return
  fi
  while read -r _ _ _ flags _ _ _ path; do
    # The kernel's flag of a listening socket.
    [ "$flags" = 00010000 ] && [[ $path != @* ]] || continue
    if [[ $path == /* ]]; then
      if [ "$path" = "$1" ] || [ "$path" -ef "$1" ]; then
        echo "a process listens on it"
        return
      fi
    elif [ "${path##*/}" = "${1##*/}" ]; then
      echo "whether a process listens on it cannot be told"
      return
    fi
  done <<<"$table"
}

# The daemon leaves its socket and its lock on the job groups behind when it stops. A socket with a
# listener belongs to a daemon that this unit does not run.
runtime=${XDG_RUNTIME_DIR:-/run/user/$(id -u)}
socket=${AIRSPACE_SOCKET:-$runtime/airspace/aspc.sock}
if [ -S "$socket" ]; then
  reason=$(why_kept "$socket")
  if [ -z "$reason" ]; then
    run rm -f -- "$socket"
  else
    echo "uninstall.sh: keeping $socket, as $reason" >&2
  fi
fi
lock=$runtime/${unit%.service}-jobs.lock
if [ -e "$lock" ]; then
  run rm -f -- "$lock"
fi

# The owner file keeps local commands out of the folder, and no daemon is left to serve it.
run rm -f -- "$state_dir/daemon.json"
run rm -f -- "$bindir/aspc" "$bindir/airspaced" "$unitdir/$unit" "${holder_file[@]}"
if [ "${#holder_file[@]}" -eq 0 ]; then
  soft systemctl --user daemon-reload
fi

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
is_version_folder() {
  [ ! -L "$1" ] && [ -d "$1" ] && [[ ${1##*/} =~ ^([0-9a-f]{40}(-dirty)?|legacy-[0-9a-f]{8})$ ]]
}

for dir in "$libdir"/*; do
  is_version_folder "$dir" || continue
  if [ "$dry_run" -eq 0 ] && runs_from "$dir"; then
    echo "uninstall.sh: keeping $dir, as a process still runs from it" >&2
    continue
  fi
  remove_version "$dir"
done
if [ ! -L "$libdir/licenses" ]; then
  for dir in "$libdir/licenses"/*; do
    is_version_folder "$dir" || continue
    files=()
    for name in LICENSE NOTICE OFL-Inter.txt OFL-JetBrainsMono.txt RUST-STD.html THIRD-PARTY.txt; do
      if [ -f "$dir/$name" ] && [ ! -L "$dir/$name" ]; then
        files+=("$dir/$name")
      fi
    done
    if [ "${#files[@]}" -gt 0 ]; then
      run rm -f -- "${files[@]}"
    fi
  done
fi

if [ -e "$pointer" ]; then
  run rm -f -- "$pointer"
fi

if [ -d "$state_dir" ]; then
  echo "uninstall.sh: the state is kept in $state_dir"
fi
config=${AIRSPACE_CONFIG:-${XDG_CONFIG_HOME:-$HOME/.config}/airspace/machine.toml}
if [ -e "$config" ]; then
  echo "uninstall.sh: the machine config is kept in $config"
fi
if [ "$dry_run" -eq 0 ] &&
  linger=$(loginctl show-user "$(id -u)" --property=Linger 2>/dev/null) &&
  [ "$linger" = Linger=yes ]; then
  echo "Lingering stays on; if nothing else needs it: loginctl disable-linger"
fi
echo "If you connected agents: claude plugin uninstall airspace@airspace; codex mcp remove airspace; remove airspace from ~/.cursor/mcp.json"
