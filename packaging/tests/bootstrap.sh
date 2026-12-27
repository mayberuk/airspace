#!/usr/bin/env bash
set -euo pipefail

pkg=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
version=1.2.3-Rc.4-build
intel=airspace-$version-x86_64-unknown-linux-gnu.tar.gz
arm=airspace-$version-aarch64-unknown-linux-gnu.tar.gz
download_base=https://github.com/mayberuk/airspace/releases/download/v$version

fail() {
  printf 'FAIL %s\n' "$*" >&2
  exit 1
}

expect() {
  if [[ $2 != "$3" ]]; then
    fail "$1"$'\n'"expected: $2"$'\n'"found: $3"
  fi
}

tools=$work/tools
mkdir "$tools" "$work/tree" "$work/tree/licenses" "$work/tree/bundle" "$work/tree/bundle/bin"
for tool in sh bash cat dirname find grep mktemp mkdir mv rm sed; do
  ln -s "$(command -v "$tool")" "$tools/$tool"
done
tar_bin=$(command -v tar)

cat >"$work/tree/bundle/bin/aspc" <<'SH'
#!/bin/sh
printf '%s\0' "$@" >"$CASE/setup"
exit "$SETUP_STATUS"
SH
chmod +x "$work/tree/bundle/bin/aspc"
for archive in "$intel" "$arm"; do
  printf '%s\n' "$archive" >"$work/tree/licenses/NOTICE"
  tar -czf "$work/$archive" -C "$work/tree" bundle licenses
done
intel_hash=$(sha256sum <"$work/$intel")
intel_hash=${intel_hash%% *}
arm_hash=$(sha256sum <"$work/$arm")
arm_hash=${arm_hash%% *}
printf '%s  %s\n' "$arm_hash" "$arm" "$intel_hash" "$intel" >"$work/sums"

new_case() {
  folder=$(mktemp -d "$work/case.XXXXXX")
  mkdir "$folder/bin" "$folder/tmp"
  omitted=
  os=Linux arch=x86_64 uid=1000 systemd=254 glibc='glibc 2.39'
  sudo_env=()
  download=$intel source=$intel download_status=0 download_signal='' temp_parent=$folder/tmp
  gh_state=absent setup_status=0
}

isolated() {
  env -i HOME="$folder/home" TMPDIR="$temp_parent" AIRSPACE_STATE_DIR="$folder/state" \
    AIRSPACE_SOCKET="$folder/run/airspace.sock" AIRSPACE_CONFIG="$folder/config/machine.toml" \
    AIRSPACE_LIB_DIR="$folder/lib" PREFIX="$folder/prefix" SYSTEMD_USER_DIR="$folder/units" \
    XDG_RUNTIME_DIR="$folder/run" XDG_CONFIG_HOME="$folder/config" PATH="$folder/bin:$tools" \
    "${sudo_env[@]}" CASE="$folder" OS="$os" ARCH="$arch" TEST_UID="$uid" SYSTEMD="$systemd" \
    GLIBC="$glibc" ARCHIVE="$download" SOURCE="$work/$source" URL="$download_base/$download" \
    TAG="v$version" TAR_BIN="$tar_bin" GH_STATE="$gh_state" SETUP_STATUS="$setup_status" \
    DOWNLOAD_STATUS="$download_status" DOWNLOAD_SIGNAL="$download_signal" "$@"
}

generate() {
  status=0
  isolated bash "$pkg/make-bootstrap.sh" "$@" >"$folder/out" 2>"$folder/err" || status=$?
}

new_case
generated=$work/install.sh
generate "$version" "$work/sums" "$generated"
expect 'generator exits 0 with no error' '0 ' "$status $(<"$folder/err")"
for value in "$version" "$intel_hash" "$arm_hash"; do
  grep -qF -- "'$value'" "$generated" || fail "generated script does not contain $value"
done
if grep -Eq '@[A-Z0-9_]+@' "$generated"; then fail 'generated script has a placeholder'; fi
isolated sh -n "$generated"

new_case
stable=12.0.34
printf '%s *airspace-%s-x86_64-unknown-linux-gnu.tar.gz\n%s *airspace-%s-aarch64-unknown-linux-gnu.tar.gz' \
  "$intel_hash" "$stable" "$arm_hash" "$stable" >"$folder/sums"
generate "$stable" "$folder/sums" "$folder/install.sh"
expect 'generator accepts a stable version and binary-format checksum lines' '0 ' "$status $(<"$folder/err")"
grep -qF "'$stable'" "$folder/install.sh" || fail 'generated script does not contain the stable version'

for case_name in usage bad-version short-version empty-suffix unsafe-suffix missing-line \
  missing-intel extra-line blank-line duplicate-line uppercase-hash short-hash wrong-filename \
  nul-byte missing-file; do
  new_case
  input=$folder/sums
  args=("$version" "$input" "$folder/install.sh")
  cp "$work/sums" "$input"
  case $case_name in
    usage) args=("${args[@]:0:2}") ;;
    bad-version) args[0]=v1.2.3 ;;
    short-version) args[0]=1.2 ;;
    empty-suffix) args[0]=1.2.3- ;;
    unsafe-suffix) args[0]='1.2.3-rc/1' ;;
    missing-line) tail -n 1 "$work/sums" >"$input" ;;
    missing-intel) head -n 1 "$work/sums" >"$input" ;;
    extra-line) printf '%s  notes\n' "$arm_hash" >>"$input" ;;
    blank-line) printf '\n' >>"$input" ;;
    duplicate-line) head -n 1 "$work/sums" >>"$input" ;;
    uppercase-hash) printf 'A%s  %s\n%s  %s\n' "${arm_hash:1}" "$arm" "$intel_hash" "$intel" >"$input" ;;
    short-hash) printf '%s  %s\n%s  %s\n' "${arm_hash:1}" "$arm" "$intel_hash" "$intel" >"$input" ;;
    wrong-filename) sed "s/$arm/other-$arm/" "$work/sums" >"$input" ;;
    nul-byte) printf '%s\0  %s\n%s  %s\n' "$arm_hash" "$arm" "$intel_hash" "$intel" >"$input" ;;
    missing-file) args[1]=$folder/missing ;;
  esac
  wanted=1
  if [[ $case_name == usage ]]; then wanted=64; fi
  generate "${args[@]}"
  expect "generator $case_name status" "$wanted" "$status"
  expect "generator $case_name stdout" '' "$(<"$folder/out")"
  expect "generator $case_name diagnostic count" 1 "$(wc -l <"$folder/err")"
  grep -qx 'make-bootstrap.sh: .\+' "$folder/err" || fail "generator $case_name did not say why"
  expect "generator $case_name leaves no output or staging file" '' \
    "$(find "$folder" -maxdepth 1 -name 'install.sh*' -print)"
done

for case_name in missing-template unknown-placeholder bad-syntax missing-output-dir rename-failure; do
  new_case
  mkdir "$folder/packaging"
  cp "$pkg/make-bootstrap.sh" "$folder/packaging/"
  template=$folder/packaging/bootstrap.sh
  output=$folder/install.sh
  cp "$pkg/bootstrap.sh" "$template"
  case $case_name in
    missing-template) rm "$template"; message='could not fill the bootstrap template' ;;
    unknown-placeholder) printf '\n# @UNKNOWN@\n' >>"$template"; message='a placeholder remains in the generated script' ;;
    bad-syntax) printf '\nif\n' >>"$template"; message='the generated script has invalid shell syntax' ;;
    missing-output-dir) output=$folder/missing/install.sh; message='could not create a temporary output file' ;;
    rename-failure) mkdir "$output"; message='could not rename the generated script' ;;
  esac
  status=0
  isolated bash "$folder/packaging/make-bootstrap.sh" "$version" "$work/sums" "$output" \
    >"$folder/out" 2>"$folder/err" || status=$?
  expect "generator $case_name status" 1 "$status"
  expect "generator $case_name diagnostic" "make-bootstrap.sh: $message" "$(<"$folder/err")"
  expect "generator $case_name leaves no output or staging file" '' \
    "$(find "$folder" -name 'install.sh*' ! -type d -print)"
done

cat >"$work/stub" <<'SH'
#!/bin/sh
tool=${0##*/}
bad() {
  printf '%s %s\n' "$tool" "$*" >>"$CASE/unexpected"
  exit 99
}
match() {
  [ "$#" -eq 1 ] && [ "$1" = "$expected" ] || bad "$@"
}
record() {
  printf '%s\n' "$*" >>"$CASE/calls"
}
case $tool in
  uname)
    [ "$#" -eq 1 ] || bad "$@"
    record "uname $1"
    case $1 in -s) echo "$OS" ;; -m) echo "$ARCH" ;; *) bad "$@" ;; esac ;;
  id)
    expected=-u; match "$@"
    record 'id -u'
    echo "$TEST_UID" ;;
  systemctl)
    expected=--version; match "$@"
    record 'systemctl --version'
    [ "$SYSTEMD" != fail ] || exit 1
    printf 'systemd %s (distribution build)\nfeatures\n' "$SYSTEMD" ;;
  getconf)
    expected=GNU_LIBC_VERSION; match "$@"
    record 'getconf GNU_LIBC_VERSION'
    [ "$GLIBC" != fail ] || exit 1
    echo "$GLIBC" ;;
  curl | wget)
    record "$tool"
    if [ "$tool" = curl ]; then
      [ "$#" -eq 14 ] && [ "$1" = -q ] && [ "$2" = --proto ] && [ "$3" = '=https' ] &&
        [ "$4" = --proto-redir ] && [ "$5" = '=https' ] && [ "$6" = --tlsv1.2 ] &&
        [ "$7" = -fL ] && [ "$8" = --retry ] && [ "$9" = 3 ] &&
        [ "${10}" = --user-agent ] && [ -z "${11}" ] && [ "${12}" = -o ] || bad "$@"
      shift 12
    else
      [ "$#" -eq 6 ] && [ "$1" = --no-config ] && [ "$2" = --https-only ] &&
        [ "$3" = --user-agent= ] && [ "$4" = -O ] || bad "$@"
      shift 4
    fi
    [ "$2" = "$URL" ] && [ "${1##*/}" = "$ARCHIVE" ] &&
      [ "${1%/*/*}" = "$TMPDIR" ] && [ -d "${1%/*}" ] || bad "$@"
    printf '%s\n' "$1" >"$CASE/download"
    if { [ "$DOWNLOAD_STATUS" -eq 0 ] || [ -n "$DOWNLOAD_SIGNAL" ]; } && [ "${SOURCE##*/}" != no-file ]; then
      cat "$SOURCE" >"$1" || bad "$@"
    fi
    if [ -n "$DOWNLOAD_SIGNAL" ]; then kill -s "$DOWNLOAD_SIGNAL" "$PPID"; fi
    exit "$DOWNLOAD_STATUS" ;;
  gh)
    case "$*" in
      'release verify-asset --help')
        [ "$#" -eq 3 ] || bad "$@"
        record 'gh help'
        [ "$GH_STATE" != old ] ;;
      'auth status --hostname github.com')
        [ "$#" -eq 4 ] || bad "$@"
        record 'gh auth'
        [ "$GH_STATE" != signed-out ] ;;
      'release verify-asset '*)
        [ "$#" -eq 6 ] && [ "$1" = release ] && [ "$2" = verify-asset ] &&
          [ "$3" = "$TAG" ] && [ "$4" = "$(cat "$CASE/download")" ] && [ -f "$4" ] &&
          [ "$5" = -R ] && [ "$6" = mayberuk/airspace ] || bad "$@"
        record 'gh verify'
        [ "$GH_STATE" = passes ] ;;
      *) bad "$@" ;;
    esac ;;
  tar)
    [ "$#" -eq 5 ] && [ "$1" = -xzf ] && [ "$2" = "$(cat "$CASE/download")" ] &&
      [ "$3" = -C ] && [ "${4%/*}" = "${2%/*}" ] && [ -d "$4" ] &&
      [ "$5" = --no-same-owner ] || bad "$@"
    record tar
    printf '%s\n' "$4" >"$CASE/unpack"
    exec "$TAR_BIN" "$@" ;;
  *) bad "$@" ;;
esac
SH
chmod +x "$work/stub"

run_install() {
  local input=$1 mode=$2 tool
  shift 2
  for tool in uname id systemctl getconf curl wget gh sha256sum tar gzip; do
    if [[ " $omitted " == *" $tool "* ]]; then continue; fi
    if [[ $tool == gh && $gh_state == absent ]]; then continue; fi
    if [[ $tool == sha256sum || $tool == gzip ]]; then
      ln -s "$(command -v "$tool")" "$folder/bin/$tool"
    else
      ln -s "$work/stub" "$folder/bin/$tool"
    fi
  done
  status=0
  if [[ $mode == pipe ]]; then
    cat "$input" | isolated sh -s -- "$@" >"$folder/out" 2>"$folder/err" || status=$?
  elif [[ $mode == noexec ]]; then
    isolated unshare --user --map-root-user --mount sh -s -- "$input" "$@" \
      >"$folder/out" 2>"$folder/err" <<'SH' || status=$?
mount -n -t tmpfs -o noexec,nodev,nosuid tmpfs "$TMPDIR" || exit 99
sh "$@" </dev/null
status=$?
[ -z "$(find "$TMPDIR" -mindepth 1 -print)" ] || exit 99
exit "$status"
SH
  else
    isolated sh "$input" "$@" >"$folder/out" 2>"$folder/err" || status=$?
  fi
  calls=
  if [[ -e $folder/calls ]]; then calls=$(<"$folder/calls"); fi
  [[ ! -e $folder/unexpected ]] || fail "unexpected call: $(<"$folder/unexpected")"
  expect 'temporary folder removed' '' "$(find "$folder/tmp" -mindepth 1 -print)"
}

no_setup() {
  [[ ! -e $folder/setup ]] || fail "$1 ran setup"
}

refused() {
  expect "$1 exit" 1 "$status"
  expect "$1 message" "install.sh: $2" "$(<"$folder/err")"
  expect "$1 calls" "$3" "$calls"
  no_setup "$1"
}

new_case
run_install "$pkg/bootstrap.sh" file
refused template 'this is the template; use the install.sh of a release' ''

platform=$'uname -s\nuname -m'
account=$platform$'\nid -u'
manager=$account$'\nsystemctl --version'
host=$manager$'\ngetconf GNU_LIBC_VERSION'
curl_calls=$host$'\ncurl'
progress="install.sh: downloading $download_base/$intel
install.sh: checking the download
install.sh: running aspc setup"
no_gh='install.sh: gh was not found; using the checksum to verify the download'
no_systemd='airspace needs systemd 254 or newer, and systemctl was not found'
no_glibc='airspace needs glibc 2.39 or newer, and this system does not use glibc'
for case_name in non-linux processor sudo sudo-empty systemctl-missing systemctl-fails old-systemd \
  getconf-missing getconf-fails foreign-libc malformed-glibc old-glibc single-digit-glibc \
  download-tools sha256sum tar gzip; do
  new_case
  case $case_name in
    non-linux) os=Darwin; message='airspace runs on Linux only'; expected='uname -s' ;;
    processor) arch=riscv64; message='there is no airspace build for riscv64; releases cover x86_64 and aarch64'; expected=$platform ;;
    sudo | sudo-empty)
      uid=0
      sudo_env=(SUDO_USER=caller)
      if [[ $case_name == sudo-empty ]]; then sudo_env=(SUDO_USER=); fi
      message='run this without sudo, as the account that will use airspace'
      expected=$account ;;
    systemctl-missing) omitted=systemctl; message=$no_systemd; expected=$account ;;
    systemctl-fails) systemd=fail; message=$no_systemd; expected=$manager ;;
    old-systemd)
      systemd=253
      message='airspace needs systemd 254 or newer; this machine has 253. Ubuntu 24.04, Debian 13 and Fedora 40 have it.'
      expected=$manager ;;
    getconf-missing) omitted='getconf'; message=$no_glibc; expected=$manager ;;
    getconf-fails) glibc=fail; message=$no_glibc; expected=$host ;;
    foreign-libc) glibc='musl 1.2'; message=$no_glibc; expected=$host ;;
    malformed-glibc) glibc='glibc 2.bad'; message=$no_glibc; expected=$host ;;
    old-glibc | single-digit-glibc)
      old=2.38
      if [[ $case_name == single-digit-glibc ]]; then old=2.9; fi
      glibc="glibc $old"
      message="airspace needs glibc 2.39 or newer; this machine has $old"
      expected=$host ;;
    download-tools) omitted='curl wget'; message='curl or wget is needed; install it and run this again'; expected=$host ;;
    *) omitted=$case_name; message="$case_name is needed; install it and run this again"; expected=$host ;;
  esac
  run_install "$generated" file
  refused "$case_name" "$message" "$expected"
  expect "$case_name prints no progress" '' "$(<"$folder/out")"
done

args=(--yes 'with spaces' '' '*' $'two\nlines')
printf '%s\0' setup "${args[@]}" >"$work/expected-setup"
for case_name in x86_64 amd64 aarch64 arm64 root normal-user-with-sudo piped newer \
  newer-major wget passes signed-out old setup-64 setup-75 setup-126; do
  new_case
  expected_calls=$curl_calls
  expected_message=$no_gh
  expected_progress=$progress
  mode='file'
  case $case_name in
    x86_64 | amd64) arch=$case_name ;;
    aarch64 | arm64)
      arch=$case_name
      download=$arm source=$arm
      expected_progress=${progress/"$intel"/"$arm"} ;;
    root) uid=0 ;;
    normal-user-with-sudo) sudo_env=(SUDO_USER=caller) ;;
    piped) mode=pipe ;;
    newer) systemd=257; glibc='glibc 2.100.1' ;;
    newer-major) glibc='glibc 3.0' ;;
    wget) omitted=curl; expected_calls=$host$'\nwget' ;;
    passes) gh_state=passes; expected_message=; expected_calls+=$'\ngh help\ngh auth\ngh verify' ;;
    signed-out)
      gh_state=signed-out; expected_calls+=$'\ngh help\ngh auth'
      expected_message='install.sh: gh is signed out of github.com; using the checksum to verify the download' ;;
    old)
      gh_state=old; expected_calls+=$'\ngh help'
      expected_message='install.sh: gh does not support release verify-asset; using the checksum to verify the download' ;;
    setup-*) setup_status=${case_name#setup-} ;;
  esac
  run_install "$generated" "$mode" "${args[@]}"
  if [[ $setup_status == 126 ]]; then
    expected_message+=$'\n'"install.sh: programs cannot run from $(<"$folder/unpack"); set TMPDIR to a folder that allows it"
  fi
  expect "$case_name exit" "$setup_status" "$status"
  expect "$case_name calls" "$expected_calls"$'\ntar' "$calls"
  expect "$case_name progress" "$expected_progress" "$(<"$folder/out")"
  expect "$case_name diagnostic" "$expected_message" "$(<"$folder/err")"
  cmp -s "$work/expected-setup" "$folder/setup" || fail "$case_name changed the setup arguments"
done

new_case
if command -v unshare >/dev/null && command -v mount >/dev/null &&
  unshare --user --map-root-user --mount mount -n -t tmpfs -o noexec,nodev,nosuid tmpfs "$temp_parent" 2>/dev/null; then
  for tool in unshare mount; do
    ln -s "$(command -v "$tool")" "$folder/bin/$tool"
  done
  run_install "$generated" noexec "${args[@]}"
  hint="install.sh: programs cannot run from $(<"$folder/unpack"); set TMPDIR to a folder that allows it"
  grep -qxF "$hint" "$folder/err" || fail "noexec TMPDIR did not print its hint: $(<"$folder/err")"
  expect 'noexec TMPDIR exit' 126 "$status"
  no_setup 'noexec TMPDIR'
else
  printf '%s\n' 'bootstrap: SKIP noexec TMPDIR (cannot mount a private tmpfs)' >&2
fi

for case_name in temp-folder curl-failure wget-failure missing-download checksum gh-failure; do
  new_case
  expected_calls=$curl_calls
  message="could not download $download_base/$intel"
  case $case_name in
    temp-folder)
      temp_parent=$folder/missing
      expected_calls=$host
      message='could not create a temporary folder' ;;
    curl-failure) download_status=22 ;;
    wget-failure) omitted=curl; download_status=1; expected_calls=$host$'\nwget' ;;
    missing-download)
      source=no-file
      message='could not calculate the checksum of the download' ;;
    checksum)
      source=$arm
      gh_state=passes
      message="the download does not match its checksum, so nothing was run
  expected: $intel_hash
  found:    $arm_hash" ;;
    gh-failure)
      gh_state=fails
      expected_calls+=$'\ngh help\ngh auth\ngh verify'
      message="GitHub could not confirm that this file belongs to release v$version, so nothing was run" ;;
  esac
  run_install "$generated" file
  refused "$case_name" "$message" "$expected_calls"
done

for case_name in broken-archive extra-root hidden-root missing-licenses missing-aspc non-executable; do
  new_case
  tree=$folder/tree
  cp -r "$work/tree" "$tree"
  members=(bundle licenses)
  message='the archive root must contain exactly the bundle and licenses directories'
  case $case_name in
    broken-archive) message='could not unpack the download' ;;
    extra-root) touch "$tree/notes"; members+=(notes) ;;
    hidden-root) ln -s nowhere "$tree/.hidden"; members+=(.hidden) ;;
    missing-licenses) members=(bundle) ;;
    missing-aspc) rm "$tree/bundle/bin/aspc"; message='the archive has no executable bundle/bin/aspc' ;;
    non-executable) chmod -x "$tree/bundle/bin/aspc"; message='the archive has no executable bundle/bin/aspc' ;;
  esac
  source=${folder##*/}/$intel
  if [[ $case_name == broken-archive ]]; then
    printf 'not an archive\n' >"$work/$source"
  else
    tar -czf "$work/$source" -C "$tree" "${members[@]}"
  fi
  hash=$(sha256sum <"$work/$source")
  printf '%s  %s\n%s  %s\n' "${hash%% *}" "$intel" "$arm_hash" "$arm" >"$folder/sums"
  generate "$version" "$folder/sums" "$folder/install.sh"
  expect "$case_name fixture generation" 0 "$status"
  gh_state=passes
  run_install "$folder/install.sh" file
  refused "$case_name" "$message" "$curl_calls"$'\ngh help\ngh auth\ngh verify\ntar'
done

for signal in HUP INT TERM; do
  new_case
  download_signal=$signal
  run_install "$generated" file
  case $signal in HUP) wanted=129 ;; INT) wanted=130 ;; TERM) wanted=143 ;; esac
  expect "$signal exit" "$wanted" "$status"
  expect "$signal stops after download" "$curl_calls" "$calls"
  no_setup "$signal"
done

bytes=$(wc -c <"$generated")
for point in 0 1 2 3 4 5 6 7 8 9; do
  new_case
  cut_at=$((bytes * point / 10))
  if [[ $point == 9 ]]; then cut_at=$((bytes - 1)); fi
  head -c "$cut_at" "$generated" >"$folder/partial"
  run_install "$folder/partial" pipe
  expect "cut at byte $cut_at makes no calls" '' "$calls"
  expect "cut at byte $cut_at prints no progress" '' "$(<"$folder/out")"
  no_setup "cut at byte $cut_at"
done

echo 'bootstrap: ok'
