#!/usr/bin/env bash
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
pkg=$(dirname "$here")
work=$(mktemp -d)
failures=0

fail() {
  echo "FAIL: $*" >&2
  failures=$((failures + 1))
}

expect_eq() {
  local name=$1 expected=$2 actual=$3
  if [ "$expected" != "$actual" ]; then
    fail "$name"
    diff <(printf '%s\n' "$expected") <(printf '%s\n' "$actual") >&2 || true
  fi
}

# A scratch repository holding the packaging files, so the tree's state is the test's to set.
repo=$work/repo
mkdir -p "$repo" "$work/stubs"
cp -r "$pkg" "$repo/packaging"
echo '[workspace]' >"$repo/Cargo.toml"
in_repo() {
  git -C "$repo" -c user.name=t -c user.email=t@example.invalid "$@"
}
in_repo init --quiet
in_repo add -A
in_repo commit --quiet -m fixture
commit=$(in_repo rev-parse HEAD)

cat >"$work/stubs/cargo" <<'STUB'
#!/bin/sh
echo "$AIRSPACE_BUILD_COMMIT cargo $*" >>"$STUB_CALLS"
if [ "$1" = metadata ]; then
  printf '%s\n' "$STUB_METADATA"
  exit "${STUB_METADATA_STATUS:-0}"
fi
[ -z "${STUB_BUILD_FAILS:-}" ] || exit 101
CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$STUB_CONFIGURED_TARGET}
mkdir -p "$CARGO_TARGET_DIR/release"
printf '#!/bin/sh\necho aspc 9.8.7\n' >"$CARGO_TARGET_DIR/release/aspc"
printf '#!/bin/sh\n' >"$CARGO_TARGET_DIR/release/airspaced"
chmod 700 "$CARGO_TARGET_DIR/release/aspc" "$CARGO_TARGET_DIR/release/airspaced"
STUB
chmod +x "$work/stubs/cargo"

target_env=(CARGO_TARGET_DIR="$work/target")
bundle() {
  : >"$work/calls"
  status=0
  env "${target_env[@]}" PATH="$work/stubs:$PATH" STUB_CALLS="$work/calls" \
    bash "$repo/packaging/bundle.sh" "$@" >"$work/out" 2>"$work/err" || status=$?
}
build_call() {
  echo "$1 cargo build --release --locked --manifest-path $repo/Cargo.toml -p aspc -p airspaced"
}

files=(bin/airspaced bin/aspc install.sh uninstall.sh units/airspace-jobs.service units/airspace.service)
check_bundle() {
  local out=$1 named=$2 name listed=
  expect_eq "$named: holds exactly the bundle's files" \
    "$(printf '%s\n' MANIFEST.json "${files[@]}" | LC_ALL=C sort)" \
    "$(find "$out" -type f -printf '%P\n' | LC_ALL=C sort)"
  for name in bin/aspc bin/airspaced units/airspace.service units/airspace-jobs.service \
    install.sh uninstall.sh; do
    listed+=${listed:+,}"\"$name\":\"$(sha256sum "$out/$name" | cut -c1-64)\""
  done
  expect_eq "$named: the manifest" \
    "{\"format\":1,\"commit\":\"$named\",\"version\":\"9.8.7\",\"files\":{$listed},\"restart_safe\":true,\"state_epoch\":1,\"shim_proto\":1,\"inputs_format\":1}" \
    "$(<"$out/MANIFEST.json")"
  for name in units/airspace.service units/airspace-jobs.service install.sh uninstall.sh; do
    cmp -s "$out/$name" "$pkg/${name#units/}" || fail "$named: $name differs from its source"
  done
  expect_eq "$named: modes" "755 755 755 755 644 644" \
    "$(cd "$out" && stat -c %a bin/aspc bin/airspaced install.sh uninstall.sh \
      units/airspace.service units/airspace-jobs.service | paste -sd ' ')"
}

bundle "$work/clean"
expect_eq "a clean tree builds" 0 "$status"
expect_eq "one locked release build, told the commit" "$(build_call "$commit")" "$(<"$work/calls")"
check_bundle "$work/clean" "$commit"

bundle "$work/clean"
expect_eq "a folder with content is refused" 1 "$status"
expect_eq "nothing is built for it" "" "$(<"$work/calls")"

for usage in "" "--bogus" "one two"; do
  # shellcheck disable=SC2086
  bundle $usage
  expect_eq "'$usage' is a usage error" 64 "$status"
  expect_eq "'$usage' builds nothing" "" "$(<"$work/calls")"
done

STUB_BUILD_FAILS=1 bundle "$work/failed"
expect_eq "a failed build keeps its status" 101 "$status"
[ ! -e "$work/failed/MANIFEST.json" ] || fail "a failed build left a manifest"

for dirt in untracked modified; do
  case $dirt in
    untracked) touch "$repo/new.rs" ;;
    modified) echo '# edited' >>"$repo/Cargo.toml" ;;
  esac
  bundle "$work/$dirt"
  expect_eq "a $dirt tree is refused" 1 "$status"
  expect_eq "a $dirt tree builds nothing" "" "$(<"$work/calls")"
  [ ! -e "$work/$dirt" ] || fail "a $dirt tree left a folder"
  bundle --allow-dirty "$work/$dirt"
  expect_eq "--allow-dirty builds a $dirt tree" 0 "$status"
  expect_eq "a $dirt build is told it is dirty" "$(build_call "$commit-dirty")" "$(<"$work/calls")"
  check_bundle "$work/$dirt" "$commit-dirty"
  rm -f -- "$repo/new.rs"
  in_repo checkout --quiet Cargo.toml
done

# cargo's own settings can move the target folder, and only cargo knows where to.
target_env=(-u CARGO_TARGET_DIR STUB_CONFIGURED_TARGET="$work/configured target"
  STUB_METADATA="{\"packages\":[{\"name\":\"aspc\",\"targets\":[]}],\"target_directory\":\"$work/configured target\",\"build_directory\":\"$work/elsewhere\",\"version\":1,\"metadata\":null}")
metadata_call=" cargo metadata --format-version 1 --no-deps --manifest-path $repo/Cargo.toml"

bundle "$work/configured"
expect_eq "a configured target folder builds" 0 "$status"
expect_eq "cargo is asked for the folder once, before the build" "$metadata_call
$(build_call "$commit")" "$(<"$work/calls")"
check_bundle "$work/configured" "$commit"

plain_env=("${target_env[@]}")
nested='"metadata":{"text":"a \"} ]","target_directory":"/wrong"}'
target_env+=(STUB_METADATA="{\"packages\":[{$nested}],\"target_directory\":\"$work/configured target\",\"version\":1,$nested}")
bundle "$work/nested"
expect_eq "a target_directory inside metadata is not cargo's" 0 "$status"
[ "$status" -ne 0 ] || check_bundle "$work/nested" "$commit"

target_env=(-u CARGO_TARGET_DIR STUB_CONFIGURED_TARGET="$work/"$'a"b\\nc\\/d\te\ef\\'
  STUB_METADATA='{"packages":[],"target_directory":"'"$work"'\/a\"b\\nc\\/d\te\u001bf\\","version":1}')
bundle "$work/escaped"
expect_eq "a target folder that JSON escapes builds" 0 "$status"
[ "$status" -ne 0 ] || check_bundle "$work/escaped" "$commit"
target_env=("${plain_env[@]}")

bundle "$work/configured"
expect_eq "a folder with content is refused without CARGO_TARGET_DIR" 1 "$status"
expect_eq "cargo is not asked for a folder with content" "" "$(<"$work/calls")"

bundle
expect_eq "a missing folder is a usage error without CARGO_TARGET_DIR" 64 "$status"
expect_eq "cargo is not asked after a usage error" "" "$(<"$work/calls")"

echo '# edited' >>"$repo/Cargo.toml"
bundle "$work/unasked"
expect_eq "a dirty tree is refused without CARGO_TARGET_DIR" 1 "$status"
expect_eq "cargo is not asked for a dirty tree" "" "$(<"$work/calls")"
in_repo checkout --quiet Cargo.toml

for metadata in "0 {\"packages\":[],\"version\":1}" "0 {\"target_directory\":\"\"}" "101 "; do
  target_env=(-u CARGO_TARGET_DIR STUB_METADATA_STATUS="${metadata%% *}" STUB_METADATA="${metadata#* }")
  bundle "$work/unnamed"
  expect_eq "metadata '$metadata' is refused" 1 "$status"
  expect_eq "metadata '$metadata' is explained" \
    "bundle.sh: cargo did not name its target folder" "$(<"$work/err")"
  expect_eq "metadata '$metadata' builds nothing" "$metadata_call" "$(<"$work/calls")"
  [ ! -e "$work/unnamed" ] || fail "metadata '$metadata' left a folder"
done

if [ "$failures" -ne 0 ]; then
  echo "$failures check(s) failed" >&2
  exit 1
fi
echo "bundle: ok"
