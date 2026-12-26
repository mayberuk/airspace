#!/bin/sh
# The stubs and stand-in programs expand their own variables.
# shellcheck disable=SC2016
set -eu

source_root=$(git rev-parse --show-toplevel)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
failures=0
cases=0

arm=aarch64-unknown-linux-gnu
intel=x86_64-unknown-linux-gnu
licenses='LICENSE NOTICE OFL-Inter.txt OFL-JetBrainsMono.txt RUST-STD.html THIRD-PARTY.txt'

export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@example.invalid
export GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@example.invalid
export GIT_AUTHOR_DATE='2025-05-05T05:05:05Z' GIT_COMMITTER_DATE='2026-01-02T03:04:05Z'

fail() {
  printf 'FAIL %s\n' "$1"
  failures=$((failures + 1))
}

expect() {
  if [ "$2" != "$3" ]; then
    fail "$1"
    printf 'expected:\n%s\ngot:\n%s\n' "$2" "$3"
  fi
}

mkdir -p "$work/stubs" "$work/tmp" "$work/sysroot/share/doc/rust"
echo 'the standard library notices' >"$work/sysroot/share/doc/rust/COPYRIGHT-library.html"

cat >"$work/stubs/cargo" <<'STUB'
#!/bin/sh
echo "cargo $*" >>"$STUB_CALLS"
case "$1 $2" in
  'fetch --locked') ;;
  'build --release')
    mkdir -p "$CARGO_TARGET_DIR/release"
    cp "$STUB_PROGRAMS/aspc" "$STUB_PROGRAMS/airspaced" "$CARGO_TARGET_DIR/release/" ;;
  'about generate')
    [ -f .config/about.toml ] && [ -f .config/about.hbs ] || exit 98
    printf '%s' "${STUB_THIRD_PARTY-the crates}"
    exit "${STUB_ABOUT_STATUS:-0}" ;;
  *) echo "stub cargo: unexpected $*" >&2; exit 99 ;;
esac
STUB

cat >"$work/stubs/rustc" <<'STUB'
#!/bin/sh
case $* in
  -vV) printf 'rustc 1.99.0\nbinary: rustc\nhost: %s\nrelease: 1.99.0\n' "$STUB_HOST" ;;
  '--print sysroot') echo "$STUB_SYSROOT" ;;
  *) echo "stub rustc: unexpected $*" >&2; exit 99 ;;
esac
STUB

cat >"$work/stubs/objdump" <<'STUB'
#!/bin/sh
[ "$#" -eq 2 ] && [ "$1" = -T ] && [ -f "$2" ] || exit 99
cat "$STUB_SYMBOLS/${2##*/}"
STUB

# Holds one release in $STUB_GH: draft (true or false), immutable, assets/ and the repository remote.
cat >"$work/stubs/gh" <<'STUB'
#!/bin/sh
cd "$STUB_GH" || exit 99
if [ "$1" = api ]; then
  echo "$*" >>calls
  [ "$#" -eq 4 ] && [ "$3 $4" = '--jq .sha' ] || exit 99
  case $2 in
    'repos/{owner}/{repo}/commits/refs/tags/'*) ;;
    *) exit 99 ;;
  esac
  git -C remote rev-parse --verify --quiet "refs/${2#*/commits/refs/}^{commit}" && exit
  echo 'gh: No commit found (HTTP 422)' >&2
  exit 1
fi
[ "$1" = release ] || exit 99
verb=$2
tag=$3
shift 3

called="$verb $tag"
for arg; do
  case $arg in
    */notes) arg=NOTES ;;
    /*) arg=${arg##*/} ;;
  esac
  called="$called $arg"
done
[ "$verb" != view ] || called="view $tag $2"
echo "$called" >>calls

if [ -e "fails.$verb" ] || { [ "$verb" = view ] && [ -e "fails.view.$2" ]; } ||
  { [ "$verb" = edit ] && [ -e "fails.edit$1" ]; } ||
  { [ "$verb" = view ] && [ -s published-lookups ] && [ "$(cat draft)" = false ] &&
    sed -i 1d published-lookups; }; then
  echo "HTTP 502: Bad Gateway" >&2
  exit 1
fi

case $verb in
  view)
    [ "$#" -eq 4 ] && [ "$1" = --json ] && [ "$3" = --jq ] || exit 99
    if [ ! -e draft ]; then
      echo 'release not found' >&2
      exit 1
    fi
    for file in assets/*; do
      [ ! -e "$file" ] ||
        echo "$(stat -c %s "$file") sha256:$(sha256sum <"$file" | cut -c1-64) ${file#assets/}"
    done | jq -Rnr --argjson draft "$(cat draft)" --argjson immutable "$(cat immutable)" "
      {isDraft: \$draft, isImmutable: \$immutable,
       assets: [inputs | split(\" \") | {size: (.[0] | tonumber), digest: .[1], name: .[2]}]}
      | $4" ;;
  create)
    [ ! -e draft ] || { echo 'a release with the same tag name already exists' >&2; exit 1; }
    git -C remote rev-parse --verify --quiet "refs/tags/$tag" >/dev/null || { echo 'the tag does not exist' >&2; exit 1; }
    echo true >draft
    echo false >immutable
    mkdir -p assets
    while [ "$#" -gt 0 ]; do
      case $1 in
        --title) shift ;;
        --notes-file) shift; cp "$1" notes ;;
        /*)
          name=${1##*/}
          if [ -e "loses.$name" ]; then :
          elif [ -e "cuts.$name" ]; then head -c 3 "$1" >"assets/$name"
          elif [ -e "alters.$name" ]; then tr a-z b-za <"$1" >"assets/$name"
          else cp "$1" "assets/$name"
          fi ;;
      esac
      shift
    done
    [ ! -e deletes-tag ] || git -C remote tag -d "$tag" >/dev/null ;;
  edit)
    case $* in
      --draft=false)
        echo false >draft
        [ -e mutable ] || echo true >immutable ;;
      --draft=true) echo true >draft ;;
      *) exit 99 ;;
    esac
    if [ -e "signal.edit$1" ]; then
      kill -s "$(cat "signal.edit$1")" "$PPID"
      exit 130
    fi
    if [ -e "unanswered.edit$1" ]; then
      echo "HTTP 502: Bad Gateway" >&2
      exit 1
    fi ;;
  delete)
    [ "$*" = --yes ] || exit 99
    mv draft deleted-draft
    mv assets deleted-assets ;;
  *) exit 99 ;;
esac
STUB

cat >"$work/stubs/sleep" <<'STUB'
#!/bin/sh
echo "sleep $*" >>"$STUB_GH/calls"
[ ! -e "$STUB_GH/signal.sleep" ] || kill -s "$(cat "$STUB_GH/signal.sleep")" "$PPID"
STUB
chmod +x "$work"/stubs/*

# Makes a repository that every command accepts, committed on main, in $repo.
fresh() {
  cases=$((cases + 1))
  here=$work/$cases
  repo=$here/repo
  from=$repo
  mkdir -p "$repo/.github/scripts" "$repo/.config" "$repo/crates/airspace-web/assets/fonts" \
    "$here/programs" "$here/symbols" "$here/gh"
  cp "$source_root/.github/scripts/release.sh" "$repo/.github/scripts/"
  cp "$source_root/.config/about.toml" "$source_root/.config/about.hbs" "$repo/.config/"
  mkdir "$repo/packaging"
  for file in bundle.sh install.sh uninstall.sh airspace.service airspace-jobs.service; do
    cp "$source_root/packaging/$file" "$repo/packaging/"
  done
  cat >"$repo/Cargo.toml" <<'EOF'
[workspace.metadata.before]
version = "9.9.9"

[workspace.package]
edition = "2024"
version = "1.2.3"

[workspace.metadata.after]
version = "8.8.8"
EOF
  cat >"$repo/CHANGELOG.md" <<'EOF'
# Changelog

## [Unreleased]

- Not out yet.

## [1.2.30]

- A longer number.

## [1.2.3] - 2026-01-02

### Added

- First.

- Second [link](https://example.invalid).

## [1.2.2]

## [1.2.1]
EOF
  printf '   \n' >>"$repo/CHANGELOG.md"
  echo 'the license' >"$repo/LICENSE"
  echo 'Every contribution is covered.' >"$repo/NOTICE"
  echo 'the Inter license' >"$repo/crates/airspace-web/assets/fonts/OFL-Inter.txt"
  echo 'the JetBrains Mono license' >"$repo/crates/airspace-web/assets/fonts/OFL-JetBrainsMono.txt"
  git -C "$repo" init --quiet -b main
  commit_all
  git -C "$repo" update-ref refs/remotes/origin/main HEAD
  host=$intel
  : >"$here/calls"
}

commit_all() {
  git -C "$repo" add -A
  git -C "$repo" commit --quiet --allow-empty -m fixture
  commit=$(git -C "$repo" rev-parse HEAD)
}

set_version() {
  sed "s/1\\.2\\.3/$1/" "$repo/Cargo.toml" >"$here/Cargo.toml"
  cp "$here/Cargo.toml" "$repo/Cargo.toml"
}

run() {
  status=0
  (
    cd "$from"
    env LC_ALL=C TMPDIR="$work/tmp" PATH="$work/stubs:$PATH" STUB_CALLS="$here/calls" \
      STUB_PROGRAMS="$here/programs" STUB_SYSROOT="${sysroot:-$work/sysroot}" STUB_HOST="$host" \
      STUB_SYMBOLS="$here/symbols" STUB_GH="$here/gh" CARGO_TARGET_DIR="$here/target" \
      sh "$repo/.github/scripts/release.sh" "$@"
  ) >"$here/stdout" 2>"$here/stderr" || status=$?
  out=$(cat "$here/stdout")
  said=$(sed -n 's/^release: //p' "$here/stderr")
}

accepted() {
  expect "$1: exits 0" "0 " "$status $(cat "$here/stderr")"
}

# Every problem of a refusal is given, in order, without the "release: " prefix.
refused() {
  expect "$1: exits 1" 1 "$status"
  expect "$1: says why" "$2" "$said"
}

calls() {
  if [ -e "$here/$1" ]; then cat "$here/$1"; fi
}

for usage in '' 'bogus' 'check' 'check v1 v2' 'notes' 'archive x' 'smoke a b' 'assets a b' 'publish v1' 'publish v1 x' 'die x'; do
  fresh
  # shellcheck disable=SC2086
  run $usage
  expect "'$usage' is a usage error" 64 "$status"
done

fresh
run check v1.2.3
accepted 'a matching tag'
expect 'a matching tag: outputs' 'version=1.2.3
prerelease=false' "$out"

git -C "$repo" commit --quiet --allow-empty -m later
git -C "$repo" update-ref refs/remotes/origin/main HEAD
git -C "$repo" checkout --quiet --detach HEAD~1
run check v1.2.3
accepted 'an older commit of main'

fresh
set_version 1.3.0-rc.1
run check v1.3.0-rc.1
accepted 'a prerelease'
expect 'a prerelease: outputs' 'version=1.3.0-rc.1
prerelease=true' "$out"

for tag in v1.2.4 1.2.3 v1.2.3-rc.1 vv1.2.3 v1x2x3; do
  fresh
  run check "$tag"
  refused "tag $tag" "tag $tag does not match the workspace version 1.2.3"
  expect "tag $tag: no outputs" '' "$out"
done

fresh
git -C "$repo" commit --quiet --allow-empty -m 'not merged'
run check v1.2.3
refused 'a commit off main' 'this commit is not on main'

fresh
set_version 1.4.0
run check v1.4.0
refused 'a version without notes' 'CHANGELOG.md has no notes for 1.4.0'

fresh
echo 'Not yet covered: commit abc' >>"$repo/NOTICE"
run check v1.2.3
refused 'an uncovered contribution' 'NOTICE still lists a contribution without a license agreement'

fresh
echo 'A line about "Not yet covered:" elsewhere' >>"$repo/NOTICE"
run check v1.2.3
accepted 'the marker inside a line'

fresh
mv "$repo/NOTICE" "$here/NOTICE"
run check v1.2.3
refused 'no NOTICE' 'NOTICE is missing'

fresh
echo '[workspace]' >"$repo/Cargo.toml"
run check v1.2.3
refused 'no workspace version' 'Cargo.toml names no workspace version'

fresh
set_version 1.4.0
echo 'Not yet covered: commit abc' >>"$repo/NOTICE"
commit_all
run check v1.2.3
refused 'every problem is listed' 'tag v1.2.3 does not match the workspace version 1.4.0
this commit is not on main
CHANGELOG.md has no notes for 1.4.0
NOTICE still lists a contribution without a license agreement'

fresh
run notes 1.2.3
accepted 'notes'
expect 'notes: the whole section and no other' '### Added

- First.

- Second [link](https://example.invalid).' "$out"

run notes 1.3.0-rc.1
accepted 'notes of a prerelease'
expect 'notes of a prerelease: the unreleased section' '- Not out yet.' "$out"

for version in 1.2.2 1.2.1 1.2 1x2x3 1.4.0; do
  run notes "$version"
  refused "notes $version" "CHANGELOG.md has no notes for $version"
  expect "notes $version: prints nothing" '' "$out"
done

printf '## [Unreleased]\n\n- Next.\n\n## [1.3.0-rc.1]\n\n- Candidate.\n' >"$repo/CHANGELOG.md"
run notes 1.3.0-rc.1
expect 'a prerelease with its own section uses it' '- Candidate.' "$out"

printf '## [Unreleased]\n\n## [1.2.3]\n\n- Old.\n' >"$repo/CHANGELOG.md"
run notes 1.3.0-rc.1
refused 'a prerelease with nothing unreleased' 'CHANGELOG.md has no notes for 1.3.0-rc.1'

mv "$repo/CHANGELOG.md" "$here/CHANGELOG.md"
run notes 1.2.3
refused 'no changelog' 'CHANGELOG.md has no notes for 1.2.3'

# Writes stand-in programs into $1. The lines in $2 run first in both.
aspc_version='aspc 1.2.3'
import_status=0
run_line='shift 2; exec "$@"'
config_status=0
write_programs() {
  cat >"$1/aspc" <<EOF
#!/bin/sh
$2
case \$* in
  --version) echo '$aspc_version' ;;
  'import bundle') [ -f bundle/MANIFEST.json ] || exit 1; exit $import_status ;;
  'run -- /bin/echo smoke') $run_line ;;
  *) exit 99 ;;
esac
EOF
  cat >"$1/airspaced" <<EOF
#!/bin/sh
$2
[ "\$*" = --print-config ] || exit 99
echo 'version = 1'
exit $config_status
EOF
  chmod +x "$1/aspc" "$1/airspaced"
}

symbols() {
  printf '\n%s:     file format elf64-x86-64\n\nDYNAMIC SYMBOL TABLE:\n' "$1"
  printf '0000000000000000      DF *UND*\t0000000000000000 (GLIBC_%s) symbol\n' 2.2.5 "$2"
}

fresh_with_programs() {
  fresh
  write_programs "$here/programs" ':'
}

fresh_with_programs
mkdir "$here/elsewhere"
from=$here/elsewhere
run archive "$intel" dist
expect 'archive: exits 0' 0 "$status"
name=airspace-1.2.3-$intel.tar.gz
packed=$from/dist/$name
expect 'archive: writes one file, named after the version and target' "$name" "$(ls -A "$from/dist")"
expect 'archive: holds only bundle and licenses, sorted' 'bundle/
bundle/MANIFEST.json
bundle/bin/
bundle/bin/airspaced
bundle/bin/aspc
bundle/install.sh
bundle/uninstall.sh
bundle/units/
bundle/units/airspace-jobs.service
bundle/units/airspace.service
licenses/
licenses/LICENSE
licenses/NOTICE
licenses/OFL-Inter.txt
licenses/OFL-JetBrainsMono.txt
licenses/RUST-STD.html
licenses/THIRD-PARTY.txt' "$(tar -tzf "$packed")"
expect "archive: owner 0 and the commit's time on every entry" '0/0 2026-01-02 03:04:05' \
  "$(tar --numeric-owner --utc --full-time -tvzf "$packed" | awk '{ print $2, $4, $5 }' | sort -u)"
expect 'archive: every user can read it, and only programs and folders are executable' \
  '-rw-r--r-- -rwxr-xr-x drwxr-xr-x' \
  "$(tar -tvzf "$packed" | cut -d ' ' -f 1 | LC_ALL=C sort -u | paste -sd ' ' -)"
expect 'archive: the executable files' 'bundle/bin/airspaced
bundle/bin/aspc
bundle/install.sh
bundle/uninstall.sh' "$(tar -tvzf "$packed" | awk '/^-rwx/ { print $NF }')"
expect 'archive: gzip stores neither name nor time' '00 00 00 00 00' \
  "$(od -An -tx1 -j3 -N5 "$packed" | sed 's/^ *//')"
expect 'archive: fetches, builds, then lists the crates offline' "cargo fetch --locked
cargo build --release --locked --manifest-path $repo/Cargo.toml -p aspc -p airspaced
cargo about generate --workspace --offline --locked --fail -c .config/about.toml .config/about.hbs" \
  "$(calls calls)"
mkdir "$here/unpacked"
tar -xzf "$packed" -C "$here/unpacked"
expect 'archive: each license file has its own text' 'the license
Every contribution is covered.
the Inter license
the JetBrains Mono license
the standard library notices
the crates' "$(cd "$here/unpacked/licenses" && cat LICENSE NOTICE OFL-Inter.txt \
  OFL-JetBrainsMono.txt RUST-STD.html THIRD-PARTY.txt)"
expect 'archive: leaves the repository clean' '' "$(git -C "$repo" status --porcelain)"

symbols aspc 2.39 >"$here/symbols/aspc"
symbols airspaced 2.39 >"$here/symbols/airspaced"
run smoke "dist/$name" 1.2.3 "$commit"
expect 'archive: what it writes passes the smoke check' '0 ' "$status $said"

cp "$packed" "$here/first.tar.gz"
(
  umask 077
  run archive "$intel" dist
)
cmp -s "$here/first.tar.gz" "$packed" || fail 'archive: a second run gives other bytes'

fresh_with_programs
host=$arm
run archive "$arm" "$here/dist"
expect 'archive on ARM64: exits 0' 0 "$status"
expect 'archive on ARM64: the name' "airspace-1.2.3-$arm.tar.gz" "$(ls -A "$here/dist")"

fresh_with_programs
run archive "$arm" "$here/dist"
refused 'archive for another machine' "this machine builds $intel, not $arm"
expect 'archive for another machine: calls no cargo' '' "$(calls calls)"
[ ! -e "$here/dist" ] || fail 'archive for another machine: writes a folder'

for missing in LICENSE NOTICE crates/airspace-web/assets/fonts/OFL-Inter.txt \
  crates/airspace-web/assets/fonts/OFL-JetBrainsMono.txt; do
  fresh_with_programs
  mv "$repo/$missing" "$here/moved"
  commit_all
  run archive "$intel" "$here/dist"
  refused "archive without $missing" "$missing is missing"
  [ ! -e "$here/dist" ] || fail "archive without $missing: writes a folder"
done

fresh_with_programs
sysroot=$here
run archive "$intel" "$here/dist"
refused 'archive without the standard library notices' \
  "$here/share/doc/rust/COPYRIGHT-library.html is missing"
sysroot=

fresh_with_programs
STUB_THIRD_PARTY='' run archive "$intel" "$here/dist"
refused 'archive with an empty crate list' 'THIRD-PARTY.txt is missing'

fresh_with_programs
STUB_ABOUT_STATUS=1 run archive "$intel" "$here/dist"
refused 'archive when cargo about fails' 'cargo about could not list the third-party licenses'
[ ! -e "$here/dist" ] || fail 'archive when cargo about fails: writes a folder'

fresh_with_programs
echo '[workspace]' >"$repo/Cargo.toml"
run archive "$intel" "$here/dist"
refused 'archive without a version' 'Cargo.toml names no workspace version'

fresh_with_programs
touch "$repo/new"
run archive "$intel" "$here/dist"
expect 'archive of a dirty tree: exits 1' 1 "$status"
[ ! -e "$here/dist" ] || fail 'archive of a dirty tree: writes a folder'

# The programs refuse to run unless their environment is exactly the isolated one.
isolation="names=\$(env | sed 's/=.*//' | grep -vxE '_|PWD|OLDPWD|SHLVL' | LC_ALL=C sort | paste -sd ' ' -)
[ \"\$names\" = 'AIRSPACE_CONFIG AIRSPACE_LIB_DIR AIRSPACE_SOCKET AIRSPACE_STATE_DIR HOME PATH PREFIX SYSTEMD_USER_DIR XDG_CONFIG_HOME XDG_RUNTIME_DIR' ] || exit 90
[ \"\$PATH\" = /usr/bin:/bin ] || exit 91
for path in \"\$AIRSPACE_CONFIG\" \"\$AIRSPACE_LIB_DIR\" \"\$AIRSPACE_SOCKET\" \"\$AIRSPACE_STATE_DIR\" \\
  \"\$HOME\" \"\$PREFIX\" \"\$SYSTEMD_USER_DIR\" \"\$XDG_CONFIG_HOME\" \"\$XDG_RUNTIME_DIR\"; do
  case \$path in '$work/tmp/'*) ;; *) exit 92 ;; esac
done"

# Makes an unpacked archive that passes, in $tree.
fresh_tree() {
  fresh
  tree=$here/tree
  mkdir -p "$tree/bundle/bin" "$tree/licenses"
  write_programs "$tree/bundle/bin" "$isolation"
  printf '{"format":1,"commit":"%s","version":"1.2.3"}\n' "$commit" >"$tree/bundle/MANIFEST.json"
  for file in $licenses; do
    echo text >"$tree/licenses/$file"
  done
  symbols aspc 2.39 >"$here/symbols/aspc"
  symbols airspaced 2.39 >"$here/symbols/airspaced"
}

smoke() {
  (cd "$tree" && find . -mindepth 1 -maxdepth 1 -printf '%P\n' | tar -czf "$here/archive.tar.gz" -T -)
  run smoke "$here/archive.tar.gz" 1.2.3 "$commit"
}

fresh_tree
smoke
accepted 'smoke'

fresh_tree
echo notes >"$tree/README"
smoke
refused 'smoke of an extra root entry' 'smoke: the archive root does not hold exactly bundle and licenses'

fresh_tree
echo notes >"$tree/.hidden"
smoke
refused 'smoke of a hidden root entry' 'smoke: the archive root does not hold exactly bundle and licenses'

fresh_tree
mv "$tree/licenses" "$here/moved"
smoke
refused 'smoke without licenses' 'smoke: the archive root does not hold exactly bundle and licenses'

fresh_tree
echo 'not an archive' >"$here/archive.tar.gz"
run smoke "$here/archive.tar.gz" 1.2.3 "$commit"
refused 'smoke of a broken archive' "smoke: $here/archive.tar.gz does not unpack"

for file in $licenses; do
  fresh_tree
  mv "$tree/licenses/$file" "$here/moved"
  smoke
  refused "smoke without $file" "smoke: licenses/$file is missing"
done

fresh_tree
: >"$tree/licenses/NOTICE"
smoke
refused 'smoke with an empty license file' 'smoke: licenses/NOTICE is missing'

for named in 0123456789abcdef0123456789abcdef01234567 "dirty"; do
  fresh_tree
  [ "$named" != dirty ] || named=$commit-dirty
  printf '{"format":1,"commit":"%s","version":"1.2.3"}\n' "$named" >"$tree/bundle/MANIFEST.json"
  smoke
  refused "smoke of a build of $named" "smoke: MANIFEST.json does not name $commit"
done

for version in 2.4 2.9 2.39; do
  fresh_tree
  symbols aspc "$version" >"$here/symbols/aspc"
  smoke
  accepted "smoke with glibc $version"
done
for program in aspc airspaced; do
  for version in 2.40 2.100 3.0; do
    fresh_tree
    symbols "$program" "$version" >"$here/symbols/$program"
    smoke
    refused "smoke of $program with glibc $version" \
      "smoke: bin/$program needs GLIBC_$version, above glibc 2.39"
  done
  fresh_tree
  mv "$here/symbols/$program" "$here/moved"
  smoke
  refused "smoke of an unreadable $program" "smoke: objdump cannot read bin/$program"
done

for aspc_version in 'aspc 1.2.4' 'aspc 1.2.3 extra' '1.2.3'; do
  fresh_tree
  smoke
  refused "smoke of a program that says '$aspc_version'" \
    'smoke: aspc --version does not print aspc 1.2.3'
done
aspc_version='aspc 1.2.3'

config_status=65
fresh_tree
smoke
refused 'smoke with a failing airspaced' 'smoke: airspaced --print-config fails'
config_status=0

import_status=65
fresh_tree
smoke
refused 'smoke with a failing import' 'smoke: aspc import bundle fails'

run_line='exit 69'
fresh_tree
smoke
refused 'every failed smoke check is named' 'smoke: aspc import bundle fails
smoke: aspc run does not print smoke without a daemon'
import_status=0

for run_line in 'exit 69' 'echo smoke; exit 69' 'echo queued' ':'; do
  fresh_tree
  smoke
  refused "smoke with a run that does '$run_line'" \
    'smoke: aspc run does not print smoke without a daemon'
done

# Puts both archives of version 1.2.3 into $here/in.
fresh_archives() {
  fresh
  mkdir "$here/in"
  echo 'arm bytes' >"$here/in/airspace-1.2.3-$arm.tar.gz"
  echo 'intel bytes' >"$here/in/airspace-1.2.3-$intel.tar.gz"
}
sums() {
  for file in "airspace-1.2.3-$arm.tar.gz" "airspace-1.2.3-$intel.tar.gz"; do
    printf '%s  %s\n' "$(sha256sum <"$here/in/$file" | cut -c1-64)" "$file"
  done
}

fresh_archives
from=$here
run assets 1.2.3 in out
accepted 'assets'
expect 'assets: the archives and their sums' "SHA256SUMS
airspace-1.2.3-$arm.tar.gz
airspace-1.2.3-$intel.tar.gz" "$(LC_ALL=C ls -A "$here/out")"
expect 'assets: sums of both archives by bare name' "$(sums)" "$(cat "$here/out/SHA256SUMS")"
for file in "airspace-1.2.3-$arm.tar.gz" "airspace-1.2.3-$intel.tar.gz"; do
  cmp -s "$here/in/$file" "$here/out/$file" || fail "assets: $file was changed"
done

run assets 1.2.3 in out
refused 'assets into a used folder' "$here/out is not empty"

fresh_archives
from=$here
printf '%s\n' '[ "$#" -eq 3 ] || exit 99' '{ echo "for $1"; cat "$2"; } >"$3"' \
  >"$repo/packaging/make-bootstrap.sh"
run assets 1.2.3 in out
accepted 'assets with a bootstrap script'
expect 'assets with a bootstrap script: it gets the version and the sums' "for 1.2.3
$(sums)" "$(cat "$here/out/install.sh")"
expect 'assets with a bootstrap script: the sums still name only the archives' "$(sums)" \
  "$(cat "$here/out/SHA256SUMS")"

for body in ':' ': >"$3"'; do
  fresh_archives
  echo "$body" >"$repo/packaging/make-bootstrap.sh"
  run assets 1.2.3 "$here/in" "$here/out"
  refused "a bootstrap script that does '$body'" 'packaging/make-bootstrap.sh wrote nothing'
done

fresh_archives
echo 'echo part >"$3"; exit 3' >"$repo/packaging/make-bootstrap.sh"
run assets 1.2.3 "$here/in" "$here/out"
refused 'a bootstrap script that fails' 'packaging/make-bootstrap.sh failed'

for target in "$arm" "$intel"; do
  fresh_archives
  mv "$here/in/airspace-1.2.3-$target.tar.gz" "$here/moved"
  run assets 1.2.3 "$here/in" "$here/out"
  refused "assets without $target" "airspace-1.2.3-$target.tar.gz is missing"
  [ ! -e "$here/out" ] || fail "assets without $target: writes a folder"
done

for extra in "airspace-1.2.4-$arm.tar.gz" notes.txt .hidden airspace-1.2.3 "airspace-1.2.3-$arm.tar.gz.sha256"; do
  fresh_archives
  echo extra >"$here/in/$extra"
  run assets 1.2.3 "$here/in" "$here/out"
  refused "assets with $extra" "$extra does not belong in this release"
  [ ! -e "$here/out" ] || fail "assets with $extra: writes a folder"
done

fresh_archives
run assets 1.2.4 "$here/in" "$here/out"
refused 'assets of another version' "airspace-1.2.4-$arm.tar.gz is missing
airspace-1.2.4-$intel.tar.gz is missing
airspace-1.2.3-$arm.tar.gz does not belong in this release
airspace-1.2.3-$intel.tar.gz does not belong in this release"

# Puts a finished asset folder for version $1 into $here/assets; its annotated tag is on GitHub.
fresh_assets() {
  fresh
  : >"$repo/packaging/make-bootstrap.sh"
  git clone --quiet --bare "$repo" "$here/gh/remote"
  git -C "$here/gh/remote" tag -a -m release "v$1" "$commit"
  mkdir "$here/assets"
  (
    cd "$here/assets"
    echo 'arm bytes' >"airspace-$1-$arm.tar.gz"
    echo 'intel bytes' >"airspace-$1-$intel.tar.gz"
    sha256sum "airspace-$1-$arm.tar.gz" "airspace-$1-$intel.tar.gz" >SHA256SUMS
    echo 'the bootstrap' >install.sh
  )
}
move_tag() {
  other=$(git -C "$here/gh/remote" commit-tree -m other "$commit^{tree}")
  git -C "$here/gh/remote" tag -f "$@" v1.2.3 "$other" >/dev/null
}
existing_release() {
  echo "$1" >"$here/gh/draft"
  echo "$2" >"$here/gh/immutable"
  mkdir "$here/gh/assets"
  echo old >"$here/gh/assets/old.tar.gz"
}
# Makes the next $1 lookups of the release fail once it is public.
failing_lookups() {
  seq "$1" >"$here/gh/published-lookups"
}
look='isDraft,isImmutable'
create_call="create v1.2.3 --draft --verify-tag --title v1.2.3 --notes-file NOTES SHA256SUMS airspace-1.2.3-$arm.tar.gz airspace-1.2.3-$intel.tar.gz install.sh"
tag_call='api repos/{owner}/{repo}/commits/refs/tags/v1.2.3 --jq .sha'
# The calls that follow the draft's checks.
after_draft() {
  calls gh/calls | awk 'on { print } index($0, "api ") == 1 { on = 1 }'
}

fresh_assets 1.2.3
from=$here
run publish v1.2.3 "$commit" assets
accepted 'publish'
expect 'publish: a checked draft comes before the release' "view v1.2.3 $look
$create_call
view v1.2.3 assets
$tag_call
edit v1.2.3 --draft=false
view v1.2.3 $look" "$(calls gh/calls)"
expect 'publish: the notes of the version' '### Added

- First.

- Second [link](https://example.invalid).' "$(cat "$here/gh/notes")"
diff -r "$here/assets" "$here/gh/assets" >&2 || fail 'publish: the uploaded files differ'

fresh_assets 1.3.0-rc.1
run publish v1.3.0-rc.1 "$commit" "$here/assets"
accepted 'publish a prerelease'
expect 'publish a prerelease: marked, and never the latest' \
  "create v1.3.0-rc.1 --draft --verify-tag --title v1.3.0-rc.1 --notes-file NOTES --prerelease --latest=false SHA256SUMS airspace-1.3.0-rc.1-$arm.tar.gz airspace-1.3.0-rc.1-$intel.tar.gz install.sh" \
  "$(grep '^create' "$here/gh/calls")"
expect 'publish a prerelease: the unreleased notes' '- Not out yet.' "$(cat "$here/gh/notes")"

fresh_assets 1.2.3
existing_release true false
run publish v1.2.3 "$commit" "$here/assets"
accepted 'publish over a leftover draft'
expect 'publish over a leftover draft: replaces it' "view v1.2.3 $look
delete v1.2.3 --yes
$create_call
view v1.2.3 assets
$tag_call
edit v1.2.3 --draft=false
view v1.2.3 $look" "$(calls gh/calls)"
diff -r "$here/assets" "$here/gh/assets" >&2 ||
  fail 'publish over a leftover draft: old files stay'

for immutable in true false; do
  fresh_assets 1.2.3
  existing_release false "$immutable"
  run publish v1.2.3 "$commit" "$here/assets"
  refused "publish twice (immutable $immutable)" 'v1.2.3 is already published; cut a new version'
  expect "publish twice (immutable $immutable): only looks" "view v1.2.3 $look" "$(calls gh/calls)"
done

fresh_assets 1.2.3
existing_release null false
run publish v1.2.3 "$commit" "$here/assets"
refused 'publish over an unreadable state' 'the release for v1.2.3 has an unknown state: null false'
expect 'publish over an unreadable state: only looks' "view v1.2.3 $look" "$(calls gh/calls)"

fresh_assets 1.2.3
: >"$here/gh/fails.view"
run publish v1.2.3 "$commit" "$here/assets"
refused 'publish when the lookup fails' 'the release for v1.2.3 could not be looked up'
expect 'publish when the lookup fails: stops there' "view v1.2.3 $look" "$(calls gh/calls)"
grep -qx 'HTTP 502: Bad Gateway' "$here/stderr" || fail "publish when the lookup fails: hides gh's error"

for upload in "loses.airspace-1.2.3-$arm.tar.gz" "cuts.airspace-1.2.3-$intel.tar.gz" \
  loses.install.sh alters.install.sh "alters.airspace-1.2.3-$arm.tar.gz"; do
  fresh_assets 1.2.3
  : >"$here/gh/$upload"
  run publish v1.2.3 "$commit" "$here/assets"
  refused "an upload that $upload" \
    "the uploaded assets of v1.2.3 differ from $here/assets; it stays a draft"
  expect "an upload that $upload: stays a draft" true "$(cat "$here/gh/draft")"
  expect "an upload that $upload: is not edited" "view v1.2.3 $look
$create_call
view v1.2.3 assets" "$(calls gh/calls)"
done

fresh_assets 1.2.3
: >"$here/gh/fails.view.assets"
run publish v1.2.3 "$commit" "$here/assets"
refused 'publish when the upload cannot be checked' \
  'the assets of v1.2.3 could not be looked up; it stays a draft'
expect 'publish when the upload cannot be checked: stays a draft' true "$(cat "$here/gh/draft")"

fresh_assets 1.2.3
git -C "$here/gh/remote" tag -f v1.2.3 "$commit" >/dev/null
run publish v1.2.3 "$commit" "$here/assets"
accepted 'publish from a lightweight tag'

for kind in lightweight annotated; do
  fresh_assets 1.2.3
  if [ "$kind" = annotated ]; then move_tag -a -m moved; else move_tag; fi
  run publish v1.2.3 "$commit" "$here/assets"
  refused "publish after a moved $kind tag" \
    "tag v1.2.3 names $other, not the tested commit $commit; it stays a draft"
  expect "publish after a moved $kind tag: is not edited" "view v1.2.3 $look
$create_call
view v1.2.3 assets
$tag_call" "$(calls gh/calls)"
  expect "publish after a moved $kind tag: stays a draft" true "$(cat "$here/gh/draft")"
done

fresh_assets 1.2.3
: >"$here/gh/deletes-tag"
run publish v1.2.3 "$commit" "$here/assets"
refused 'publish after the tag is gone' \
  'the commit of tag v1.2.3 could not be looked up; it stays a draft'
expect 'publish after the tag is gone: stays a draft' true "$(cat "$here/gh/draft")"

fresh_assets 1.2.3
: >"$here/gh/fails.create"
run publish v1.2.3 "$commit" "$here/assets"
refused 'publish when the draft fails' 'the draft of v1.2.3 was not created'

fresh_assets 1.2.3
existing_release true false
: >"$here/gh/fails.delete"
run publish v1.2.3 "$commit" "$here/assets"
refused 'publish when the leftover stays' 'the leftover draft of v1.2.3 was not deleted'
expect 'publish when the leftover stays: makes no second draft' "view v1.2.3 $look
delete v1.2.3 --yes" "$(calls gh/calls)"

fresh_assets 1.2.3
: >"$here/gh/fails.edit"
run publish v1.2.3 "$commit" "$here/assets"
refused 'publish when the last step fails' \
  'v1.2.3 could not be published; it was last seen as a draft; follow docs/releasing.md'
expect 'publish when the last step fails: stays a draft' true "$(cat "$here/gh/draft")"

fresh_assets 1.2.3
: >"$here/gh/fails.edit--draft=false"
run publish v1.2.3 "$commit" "$here/assets"
refused 'publish when only the promotion fails' \
  'v1.2.3 could not be published; it is a draft again; follow docs/releasing.md'

fresh_assets 1.2.3
: >"$here/gh/unanswered.edit--draft=false"
run publish v1.2.3 "$commit" "$here/assets"
expect 'publish when the promotion works but its answer is lost' 0 "$status"

fresh_assets 1.2.3
: >"$here/gh/mutable"
: >"$here/gh/unanswered.edit--draft=false"
run publish v1.2.3 "$commit" "$here/assets"
refused 'publish mutably when the answer is lost' \
  'v1.2.3 was not immutable; it is a draft again; follow docs/releasing.md'
expect 'publish mutably when the answer is lost: ends as a draft' true "$(cat "$here/gh/draft")"

fresh_assets 1.2.3
: >"$here/gh/mutable"
run publish v1.2.3 "$commit" "$here/assets"
refused 'publish without immutable releases' \
  'v1.2.3 was not immutable; it is a draft again; follow docs/releasing.md'
expect 'publish without immutable releases: takes the release back' "view v1.2.3 $look
$create_call
view v1.2.3 assets
$tag_call
edit v1.2.3 --draft=false
view v1.2.3 $look
edit v1.2.3 --draft=true" "$(calls gh/calls)"
expect 'publish without immutable releases: ends as a draft' true "$(cat "$here/gh/draft")"

mv "$here/gh/mutable" "$here/moved"
run publish v1.2.3 "$commit" "$here/assets"
accepted 'publish again with immutable releases'

fresh_assets 1.2.3
: >"$here/gh/mutable"
: >"$here/gh/fails.edit--draft=true"
run publish v1.2.3 "$commit" "$here/assets"
refused 'publish when the release cannot be taken back' \
  'v1.2.3 was not immutable; it may still be public and changeable; follow docs/releasing.md'
expect 'publish when the release cannot be taken back: tries again' 4 \
  "$(after_draft | grep -cxF 'edit v1.2.3 --draft=true')"

fresh_assets 1.2.3
failing_lookups 3
run publish v1.2.3 "$commit" "$here/assets"
expect 'publish when a later lookup works' '0 false' "$status $(cat "$here/gh/draft")"
expect 'publish when a later lookup works: waits between lookups' "edit v1.2.3 --draft=false
view v1.2.3 $look
sleep 1
view v1.2.3 $look
sleep 2
view v1.2.3 $look
sleep 4
view v1.2.3 $look" "$(after_draft)"

fresh_assets 1.2.3
: >"$here/gh/mutable"
failing_lookups 1
run publish v1.2.3 "$commit" "$here/assets"
refused 'publish mutably when the first lookup fails' \
  'v1.2.3 was not immutable; it is a draft again; follow docs/releasing.md'
expect 'publish mutably when the first lookup fails: ends as a draft' true "$(cat "$here/gh/draft")"

fresh_assets 1.2.3
: >"$here/gh/mutable"
failing_lookups 9
run publish v1.2.3 "$commit" "$here/assets"
refused 'publish when every lookup fails' \
  'v1.2.3 could not be confirmed as immutable; it is a draft again; follow docs/releasing.md'
expect 'publish when every lookup fails: ends as a draft' true "$(cat "$here/gh/draft")"

fresh_assets 1.2.3
: >"$here/gh/fails.edit--draft=true"
failing_lookups 9
run publish v1.2.3 "$commit" "$here/assets"
refused 'publish when nothing answers' \
  'v1.2.3 could not be confirmed as immutable; it may still be public and changeable; follow docs/releasing.md'

for signal in HUP INT TERM; do
  fresh_assets 1.2.3
  : >"$here/gh/mutable"
  echo "$signal" >"$here/gh/signal.edit--draft=false"
  run publish v1.2.3 "$commit" "$here/assets"
  refused "publish stopped by $signal" \
    'v1.2.3 was not immutable; it is a draft again; follow docs/releasing.md'
  expect "publish stopped by $signal: ends as a draft" true "$(cat "$here/gh/draft")"
done

fresh_assets 1.2.3
echo TERM >"$here/gh/signal.edit--draft=false"
run publish v1.2.3 "$commit" "$here/assets"
expect 'publish stopped once immutable' '0 false' "$status $(cat "$here/gh/draft")"

fresh_assets 1.2.3
: >"$here/gh/mutable"
failing_lookups 9
echo TERM >"$here/gh/signal.sleep"
run publish v1.2.3 "$commit" "$here/assets"
refused 'publish stopped between lookups' \
  'v1.2.3 could not be confirmed as immutable; it is a draft again; follow docs/releasing.md'
expect 'publish stopped between lookups: waits no more' "edit v1.2.3 --draft=false
view v1.2.3 $look
sleep 1
view v1.2.3 $look
view v1.2.3 $look
view v1.2.3 $look
edit v1.2.3 --draft=true" "$(after_draft)"

fresh_assets 1.2.3
echo 'other bytes' >"$here/assets/airspace-1.2.3-$arm.tar.gz"
run publish v1.2.3 "$commit" "$here/assets"
refused 'publish a changed archive' 'an archive does not match SHA256SUMS'
expect 'publish a changed archive: never asks GitHub' '' "$(calls gh/calls)"

fresh_assets 1.2.3
sed 1d "$here/assets/SHA256SUMS" >"$here/one-sum"
cp "$here/one-sum" "$here/assets/SHA256SUMS"
run publish v1.2.3 "$commit" "$here/assets"
refused 'publish with one sum' 'SHA256SUMS does not name both archives of 1.2.3'
expect 'publish with one sum: never asks GitHub' '' "$(calls gh/calls)"

fresh_assets 1.2.3
mv "$here/assets/SHA256SUMS" "$here/moved"
run publish v1.2.3 "$commit" "$here/assets"
refused 'publish without sums' 'SHA256SUMS is missing'

fresh_assets 1.2.3
mv "$here/assets/install.sh" "$here/moved"
run publish v1.2.3 "$commit" "$here/assets"
refused 'publish without the bootstrap' 'install.sh is missing'
expect 'publish without the bootstrap: never asks GitHub' '' "$(calls gh/calls)"

for extra in notes.txt .hidden "airspace-1.2.4-$arm.tar.gz"; do
  fresh_assets 1.2.3
  echo extra >"$here/assets/$extra"
  run publish v1.2.3 "$commit" "$here/assets"
  refused "publish with $extra" "$extra does not belong in this release"
  expect "publish with $extra: never asks GitHub" '' "$(calls gh/calls)"
done

fresh_assets 1.2.3
mv "$repo/packaging/make-bootstrap.sh" "$here/moved"
run publish v1.2.3 "$commit" "$here/assets"
refused 'publish an unexpected bootstrap' 'install.sh does not belong in this release'
mv "$here/assets/install.sh" "$here/moved-asset"
run publish v1.2.3 "$commit" "$here/assets"
accepted 'publish without a bootstrap script'

fresh_assets 1.4.0
existing_release true false
run publish v1.4.0 "$commit" "$here/assets"
refused 'publish without notes' 'CHANGELOG.md has no notes for 1.4.0'
expect 'publish without notes: leaves the draft alone' '' "$(calls gh/calls)"

expect 'no run leaves a temporary folder' '' "$(ls -A "$work/tmp")"

# The strings of the array $2 in $1, one per line.
list_of() {
  awk -v key="$2 = [" 'index($0, key) == 1 { on = 1 } on && !/^ *#/ { print } on && /\]/ { exit }' "$1" |
    grep -o '"[^"]*"' | LC_ALL=C sort
}
allowed=$(list_of "$source_root/deny.toml" allow)
[ -n "$allowed" ] || fail 'deny.toml has no allow list'
expect 'about.toml accepts what deny.toml allows' "$allowed" \
  "$(list_of "$source_root/.config/about.toml" accepted)"
expect 'about.toml covers both targets' "\"$arm\"
\"$intel\"" "$(list_of "$source_root/.config/about.toml" targets)"

if [ "$failures" -ne 0 ]; then
  echo "$failures check(s) failed" >&2
  exit 1
fi
echo 'release: ok'
