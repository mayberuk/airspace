#!/usr/bin/env bash
# Installs, upgrades, rolls back and uninstalls airspace in one disposable podman container. For a
# person or a driver, not CI. OLD_ASSETS and NEW_ASSETS are the output of `release.sh assets` for
# two commits. With --expect-refusal the image is one that the installer must refuse.
# The scripts for the container are quoted so that they expand there.
# shellcheck disable=SC2016
set -euo pipefail

usage() {
  echo "usage: clean-machine.sh [--expect-refusal] IMAGE OLD_ASSETS NEW_ASSETS" >&2
}

refusal=0
args=()
for arg in "$@"; do
  case $arg in
    --expect-refusal) refusal=1 ;;
    -*)
      echo "clean-machine.sh: unknown argument '$arg'" >&2
      usage
      exit 64
      ;;
    *) args+=("$arg") ;;
  esac
done
if [ "${#args[@]}" -ne 3 ] || [ -z "${args[0]}" ]; then
  usage
  exit 64
fi
image=${args[0]}
folders=()
for folder in "${args[1]}" "${args[2]}"; do
  if [ ! -f "$folder/install.sh" ]; then
    echo "clean-machine.sh: $folder holds no install.sh" >&2
    exit 64
  fi
  folder=$(cd "$folder" && pwd)
  # A colon would be read as part of the volume option.
  if [[ $folder == *:* ]]; then
    echo "clean-machine.sh: $folder has a colon in its path" >&2
    exit 64
  fi
  folders+=("$folder")
done
if ! command -v podman >/dev/null 2>&1; then
  echo "clean-machine.sh: podman is needed" >&2
  exit 2
fi

name=airspace-clean-$$-$RANDOM
if podman container exists "$name"; then
  echo "clean-machine.sh: a container named $name exists already" >&2
  exit 1
fi
# The traps below call this.
# shellcheck disable=SC2329
remove() {
  podman rm --force --time 0 "$name" >/dev/null 2>&1 || true
}
trap remove EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

boot='set -e
if command -v dnf >/dev/null; then
  dnf install -y -q systemd tar gzip findutils util-linux shadow-utils
elif command -v apt-get >/dev/null; then
  export DEBIAN_FRONTEND=noninteractive
  apt-get update -qq
  apt-get install -y -qq systemd systemd-sysv dbus dbus-user-session libpam-systemd \
    tar gzip findutils util-linux passwd
else
  echo "the image has neither dnf nor apt-get" >&2
  exit 1
fi
exec /sbin/init'

failed=0
ok() {
  printf 'ok   %s: %s\n' "$1" "$2"
}
not_ok() {
  printf 'FAIL %s: %s\n' "$1" "$2"
  failed=1
  if [ -n "${output:-}" ]; then
    tail -n 20 <<<"$output" >&2
  fi
}
# Nothing later can be judged.
stop_here() {
  not_ok "$1" "$2"
  exit 1
}

# Runs the script $2, labelled $1, in the container; sets $status and $output.
exec_as=()
in_box() {
  status=0
  output=$(timeout 900 podman exec "${exec_as[@]}" "$name" sh -c "$2" "$1" 2>&1) || status=$?
}
last_line() {
  printf '%s' "${output##*$'\n'}"
}
has_line() {
  grep -qxF -- "$1" <<<"$output"
}

# No host folder but the two, and no host socket. SELinux labelling is off for this container, so
# that the two folders are not relabelled.
podman run --rm --systemd=always --detach --security-opt label=disable --name "$name" \
  --volume "${folders[0]}:/assets/old:ro" --volume "${folders[1]}:/assets/new:ro" \
  "$image" sh -c "$boot" >/dev/null

booted=0
for ((try = 0; try < 300; try++)); do
  in_box booted 'systemctl is-system-running'
  case $(last_line) in
    running | degraded)
      booted=1
      break
      ;;
  esac
  podman container exists "$name" || stop_here container "it ended while starting"
  sleep 2
done
[ "$booted" -eq 1 ] || stop_here container "systemd did not finish starting in it"
ok container "$image runs systemd"

# The assets are copied, as only the container's root can read the host's folders. The curl in
# /opt/wrap serves them in place of the network.
in_box user 'set -e
useradd --create-home tester
cp -r /assets /opt/assets
mkdir /opt/wrap
cat >/opt/wrap/curl <<"WRAP"
#!/bin/sh
out= url=
while [ "$#" -gt 0 ]; do
  case $1 in
    -o) out=$2; shift ;;
    https://github.com/mayberuk/airspace/releases/*) url=$1 ;;
  esac
  shift
done
if [ -z "$url" ]; then
  echo "curl wrapper: not a release URL" >&2
  exit 22
fi
if [ -n "$out" ]; then
  cp "$ASSETS/${url##*/}" "$out"
else
  cat "$ASSETS/${url##*/}"
fi
WRAP
chmod -R a+rX /opt/assets /opt/wrap
chmod a+x /opt/wrap/curl
loginctl enable-linger tester
uid=$(id -u tester)
n=0
until [ -S "/run/user/$uid/systemd/private" ]; do
  n=$((n + 1))
  [ "$n" -lt 60 ] || exit 1
  sleep 1
done
echo "$uid"'
[ "$status" -eq 0 ] || stop_here user "the user could not be made with lingering on"
uid=$(last_line)
ok user "tester is user $uid and lingers"

exec_as=(--user tester --workdir /home/tester --env HOME=/home/tester
  --env "XDG_RUNTIME_DIR=/run/user/$uid"
  --env "DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$uid/bus"
  --env PATH=/opt/wrap:/home/tester/.local/bin:/usr/bin:/bin)

one_line='curl -fsSL https://github.com/mayberuk/airspace/releases/latest/download/install.sh | sh -s -- --yes'

if [ "$refusal" -eq 1 ]; then
  written='find /home/tester /tmp /var/tmp -mindepth 1 -user tester | LC_ALL=C sort'
  in_box before "$written"
  before=$output
  in_box refusal "export ASSETS=/opt/assets/old
$one_line"
  if [ "$status" -eq 1 ] && grep -qF 'airspace needs systemd 254 or newer' <<<"$output"; then
    ok refusal "$(last_line)"
  else
    not_ok refusal "exit $status: $(last_line)"
  fi
  in_box after "$written"
  if [ "$status" -eq 0 ] && [ "$output" = "$before" ]; then
    ok nothing-written "the files of tester are as before"
  else
    not_ok nothing-written "the files of tester changed"
  fi
  exit "$failed"
fi

left='{ find /home/tester -mindepth 1 ! -type d ! -path "/home/tester/work/*"
  find "$XDG_RUNTIME_DIR" -mindepth 1 ! -type d -path "*/airspace*"; } 2>/dev/null | LC_ALL=C sort'
in_box before "$left"
before=$output

current='readlink /home/tester/.local/lib/airspace/current'
in_box install "export ASSETS=/opt/assets/old
$one_line"
if [ "$status" -eq 0 ] && has_line 'airspace ran this job'; then
  ok install "exit 0, and the first job ran"
else
  stop_here install "exit $status: $(last_line)"
fi
in_box old-version "$current"
old=$(last_line)
[[ $old =~ ^[0-9a-f]{40}$ ]] || stop_here install "no version is current: $old"

in_box run "aspc run --label clean -- printf 'ran in the container\n'"
if [ "$status" -eq 0 ] && has_line 'ran in the container'; then
  ok run "aspc run printed the job's line"
else
  not_ok run "exit $status: $(last_line)"
fi

# It runs until it is released, so it is running through both switches.
timeout 60 podman exec --detach "${exec_as[@]}" "$name" sh -c 'mkdir -p work && cd work
aspc run --label survivor -- sh -c "touch started
n=0
while [ ! -e release ] && [ \$n -lt 1800 ]; do sleep 1; n=\$((n + 1)); done
echo survived" >log 2>&1
echo $? >status' job >/dev/null
still_runs='[ -e work/started ] && [ ! -e work/status ]'
in_box job-runs "n=0
until [ -e work/started ]; do
  n=\$((n + 1))
  [ \"\$n\" -lt 60 ] || exit 1
  sleep 1
done
$still_runs"
if [ "$status" -eq 0 ]; then
  ok job "a long job runs"
else
  not_ok job "the long job did not start"
fi

# Reports the switch named $1 that should leave version $2 current.
switched() {
  local step=$1 wanted=$2 code=$status
  if [ "$code" -ne 0 ]; then
    not_ok "$step" "exit $code: $(last_line)"
    return
  fi
  in_box "$step-after" "$current && $still_runs"
  if [ "$status" -eq 0 ] && [[ $(last_line) == "$wanted" ]]; then
    ok "$step" "current is $(last_line), and the long job still runs"
  else
    not_ok "$step" "current is $(last_line), or the long job ended"
  fi
}

# A switch without --no-ci-fence waits.
in_box held "export ASSETS=/opt/assets/new
$one_line"
held_status=$status
in_box held-after "[ \"\$(readlink .local/bin/aspc)\" = /home/tester/.local/lib/airspace/current/bin/aspc ] &&
systemctl --user is-active --quiet airspace.service && $still_runs && $current"
if [ "$held_status" -eq 75 ] && [ "$status" -eq 0 ] && [[ $(last_line) == "$old" ]]; then
  ok held "exit 75, and the first version stays linked and running"
else
  not_ok held "exit $held_status, then $status: $(last_line)"
fi

in_box upgrade "export ASSETS=/opt/assets/new
$one_line --no-ci-fence"
new_status=$status
in_box new-version "$current"
new=$(last_line)
status=$new_status
if [ "$new" = "$old" ]; then
  not_ok upgrade "exit $status, and the old version $old is still current"
else
  switched upgrade "$new"
fi

in_box rollback "aspc upgrade --when-safe --no-ci-fence --to $old"
switched rollback "$old"

in_box job-ends 'touch work/release
n=0
until [ -e work/status ]; do
  n=$((n + 1))
  [ "$n" -lt 60 ] || exit 1
  sleep 1
done
cat work/log
[ "$(cat work/status)" = 0 ]'
if [ "$status" -eq 0 ] && has_line survived; then
  ok job-ends "the long job ended with exit 0 and its output"
else
  not_ok job-ends "exit $status: $(last_line)"
fi

in_box uninstall 'bash .local/lib/airspace/current/uninstall.sh'
if [ "$status" -eq 0 ]; then
  ok uninstall "$(last_line)"
else
  not_ok uninstall "exit $status: $(last_line)"
fi

in_box left "$left"
remaining=$(LC_ALL=C comm -13 <(printf '%s\n' "$before") <(printf '%s\n' "$output"))
unwanted=$(grep -vE '^(/home/tester/\.local/state/airspace/|/home/tester/\.config/airspace/machine\.toml$|$)' \
  <<<"$remaining" || true)
if [ -z "$unwanted" ]; then
  ok left "only the state folder and machine.toml have files"
else
  not_ok left "files are left outside the state folder: ${unwanted//$'\n'/ }"
fi
if [ -n "$remaining" ]; then
  while IFS= read -r path; do
    printf '     %s\n' "$path"
  done <<<"$remaining"
fi

exit "$failed"
