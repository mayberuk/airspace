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

# Holds one release in $STUB_GH: draft (true or false), immutable, assets/, its id if not 101, and the
# repository remote; and the repository's setting in enabled, its rulesets in rulesets/ and its newest
# release run in run.
cat >"$work/stubs/gh" <<'STUB'
#!/bin/sh
cd "$STUB_GH" || exit 99
current() { cat id 2>/dev/null || echo 101; }
missing() {
  echo '{"message":"Not Found","status":"404"}'
  echo 'gh: Not Found (HTTP 404)' >&2
  exit 1
}
broken() {
  echo "HTTP 502: Bad Gateway" >&2
  exit 1
}
# A CI rerun deletes the draft and makes another under the same tag.
replace() {
  echo 102 >id
  echo 'unchecked bytes' >assets/install.sh
}
release() {
  number=0
  for file in assets/* assets/.[!.]*; do
    [ -f "$file" ] || continue
    number=$((number + 1))
    echo "$(current)$number sha256:$(sha256sum <"$file" | cut -c1-64) ${file#assets/}"
  done | jq -Rn --argjson id "$(current)" --argjson draft "$(cat draft)" \
    --argjson immutable "$(cat immutable)" --arg tag "$(cat name 2>/dev/null || echo v1.2.3)" '
    {id: $id, tag_name: $tag, draft: $draft, immutable: $immutable,
     assets: [inputs | split(" ") | {id: (.[0] | tonumber), digest: .[1], name: .[2]}]}'
}
publish() {
  [ ! -e renames.publish ] || cp renames.publish name
  [ ! -e replaces.publish ] || replace
  [ ! -e swaps.publish ] || echo 'unchecked bytes' >assets/install.sh
  [ ! -e fails.publish ] || broken
  [ ! -e forbids.publish ] || missing
  [ ! -e revokes.publish ] || { : >revoked; missing; }
}
move() {
  git -C remote tag -f v1.2.3 "$(cat "$1")" >/dev/null
}
published() {
  echo false >draft
  [ -e mutable ] || echo true >immutable
  [ ! -e moves.publish ] || move moves.publish
  [ ! -e hides.publish ] || : >fails.tag
  [ ! -e unanswered.publish ] || broken
}
if [ "$1" = api ]; then
  shift
  method=GET path= program= fields= accept= paginate=no
  while [ "$#" -gt 0 ]; do
    case $1 in
      --paginate) paginate=yes ;;
      -X) shift; method=$1 ;;
      -H) shift; accept=$1 ;;
      -F | -f) shift; fields="$fields $1" ;;
      --jq) shift; program=$1 ;;
      *) [ -z "$path" ] || exit 99; path=$1 ;;
    esac
    shift
  done
  case $path in
    'repos/{owner}/{repo}/releases'*) echo "api $method $path$fields" >>calls ;;
    *) echo "api $path --jq $program" >>calls ;;
  esac
  case "$method $path" in
    'GET repos/{owner}/{repo}/commits/refs/tags/'*)
      [ "$program" = .sha ] || exit 99
      [ ! -e fails.tag ] || broken
      git -C remote rev-parse --verify --quiet "refs/${path#*/commits/refs/}^{commit}" && exit
      echo 'gh: No commit found (HTTP 422)' >&2
      exit 1 ;;
    'GET repos/{owner}/{repo}/immutable-releases') answer=enabled ;;
    'GET repos/{owner}/{repo}/actions/workflows/release.yml/runs?event=push&branch=v1.2.3&per_page=1') answer=run ;;
    'GET repos/{owner}/{repo}/releases?per_page=100')
      [ ! -e fails.list ] || broken
      # The release under test is older than the first page.
      if [ "$paginate" = no ] || [ ! -e draft ]; then
        echo '[]'
      elif [ -e second ]; then
        release | jq -s '. + .'
      else
        release | jq -s .
      fi | jq -r "$program"
      exit ;;
    'GET repos/{owner}/{repo}/rulesets?targets=tag&per_page=100')
      [ ! -e fails.rulesets ] || broken
      if [ "$paginate" = no ]; then
        echo '[]'
      else
        cat rulesets/*.json | jq -s 'map({id, target, enforcement})'
      fi | jq -r "$program"
      exit ;;
    'GET repos/{owner}/{repo}/rulesets/'*)
      [ ! -e fails.ruleset ] || broken
      [ -e "rulesets/${path##*/}.json" ] || missing
      jq -r "$program" "rulesets/${path##*/}.json"
      exit ;;
    'GET repos/{owner}/{repo}/releases/assets/'*)
      [ "$accept" = 'Accept: application/octet-stream' ] || exit 99
      [ ! -e replaces.download ] || replace
      [ ! -e moves.download ] || move moves.download
      [ ! -e unlocks.download ] || [ ! -e rulesets/2.json ] || mv rulesets/2.json unlocked.json
      [ ! -e fails.asset ] || broken
      asset=${path##*/}
      wanted=${asset#"$(current)"}
      [ "$wanted" != "$asset" ] || missing
      number=0
      for file in assets/* assets/.[!.]*; do
        [ -f "$file" ] || continue
        number=$((number + 1))
        [ "$number" = "$wanted" ] || continue
        if [ -e cuts.asset ]; then head -c 3 "$file"; else cat "$file"; fi
        exit
      done
      missing ;;
    'GET repos/{owner}/{repo}/releases/'*)
      [ ! -e fails.readback ] || broken
      [ ! -e revoked ] || missing
      [ -e draft ] && [ "${path##*/}" = "$(current)" ] || missing
      release | jq -r "$program"
      exit ;;
    'PATCH repos/{owner}/{repo}/releases/'*)
      [ "$fields" = ' draft=false tag_name=v1.2.3' ] || exit 99
      publish
      [ "${path##*/}" = "$(current)" ] || missing
      published
      release | jq -r "${program:-.}"
      exit ;;
    *) exit 99 ;;
  esac
  [ -e "$answer" ] || missing
  jq -r "$program" "$answer"
  exit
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

if [ -e "fails.$verb" ] || { [ "$verb" = view ] && [ -e "fails.view.$2" ]; }; then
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
    done ;;
  *) exit 99 ;;
esac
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
  cp "$source_root/.github/scripts/release.sh" "$source_root/.github/scripts/publish-release.sh" \
    "$repo/.github/scripts/"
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
  script release "$@"
}

script() {
  ran=$1
  shift
  status=0
  (
    cd "$from"
    env LC_ALL=C TMPDIR="$work/tmp" PATH="$work/stubs:$PATH" STUB_CALLS="$here/calls" \
      STUB_PROGRAMS="$here/programs" STUB_SYSROOT="${sysroot:-$work/sysroot}" STUB_HOST="$host" \
      STUB_SYMBOLS="$here/symbols" STUB_GH="$here/gh" CARGO_TARGET_DIR="$here/target" \
      sh "$repo/.github/scripts/$ran.sh" "$@"
  ) >"$here/stdout" 2>"$here/stderr" || status=$?
  out=$(cat "$here/stdout")
  said=$(sed -n "s/^$ran: //p" "$here/stderr")
}

accepted() {
  expect "$1: exits 0" "0 " "$status $(cat "$here/stderr")"
}

# Every problem of a refusal is given, in order, without the script's prefix.
refused() {
  expect "$1: exits 1" 1 "$status"
  expect "$1: says why" "$2" "$said"
}

calls() {
  if [ -e "$here/$1" ]; then cat "$here/$1"; fi
}

for usage in '' 'bogus' 'check' 'check v1 v2' 'notes' 'archive x' 'smoke a b' 'assets a b' 'draft v1' 'draft v1 x' 'publish v1 x y' 'die x'; do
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
expect 'assets with a bootstrap script: the published sums name it too' "$(sums)
$(cd "$here/out" && sha256sum install.sh)" "$(cat "$here/out/SHA256SUMS")"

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
  commit_all
  git clone --quiet --bare "$repo" "$here/gh/remote"
  git -C "$here/gh/remote" tag -a -m release "v$1" "$commit"
  mkdir "$here/assets"
  (
    cd "$here/assets"
    echo 'arm bytes' >"airspace-$1-$arm.tar.gz"
    echo 'intel bytes' >"airspace-$1-$intel.tar.gz"
    echo 'the bootstrap' >install.sh
    sha256sum "airspace-$1-$arm.tar.gz" "airspace-$1-$intel.tar.gz" install.sh >SHA256SUMS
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
look=isDraft
create_call="create v1.2.3 --draft --verify-tag --title v1.2.3 --notes-file NOTES SHA256SUMS airspace-1.2.3-$arm.tar.gz airspace-1.2.3-$intel.tar.gz install.sh"
tag_call='api repos/{owner}/{repo}/commits/refs/tags/v1.2.3 --jq .sha'
fresh_assets 1.2.3
from=$here
run draft v1.2.3 "$commit" assets
accepted 'draft'
expect 'draft: checks the tag, makes the draft, checks it and stops' "$tag_call
view v1.2.3 $look
$create_call
view v1.2.3 assets" "$(calls gh/calls)"
expect 'draft: the notes of the version' '### Added

- First.

- Second [link](https://example.invalid).' "$(cat "$here/gh/notes")"
diff -r "$here/assets" "$here/gh/assets" >&2 || fail 'draft: the uploaded files differ'

fresh_assets 1.3.0-rc.1
run draft v1.3.0-rc.1 "$commit" "$here/assets"
accepted 'draft a prerelease'
expect 'draft a prerelease: marked, and never the latest' \
  "create v1.3.0-rc.1 --draft --verify-tag --title v1.3.0-rc.1 --notes-file NOTES --prerelease --latest=false SHA256SUMS airspace-1.3.0-rc.1-$arm.tar.gz airspace-1.3.0-rc.1-$intel.tar.gz install.sh" \
  "$(grep '^create' "$here/gh/calls")"
expect 'draft a prerelease: the unreleased notes' '- Not out yet.' "$(cat "$here/gh/notes")"

fresh_assets 1.2.3
existing_release true false
run draft v1.2.3 "$commit" "$here/assets"
refused 'draft over a leftover draft' \
  'v1.2.3 already has a draft release; delete it with gh release delete v1.2.3, then rerun this run'
expect 'draft over a leftover draft: only looks' "$tag_call
view v1.2.3 $look" "$(calls gh/calls)"
expect 'draft over a leftover draft: leaves it' 'true old' \
  "$(cat "$here/gh/draft" "$here/gh/assets/old.tar.gz" | paste -sd ' ' -)"

for immutable in true false; do
  fresh_assets 1.2.3
  existing_release false "$immutable"
  run draft v1.2.3 "$commit" "$here/assets"
  refused "draft twice (immutable $immutable)" 'v1.2.3 is already published; cut a new version'
  expect "draft twice (immutable $immutable): only looks" "$tag_call
view v1.2.3 $look" "$(calls gh/calls)"
done

fresh_assets 1.2.3
existing_release null false
run draft v1.2.3 "$commit" "$here/assets"
refused 'draft over an unreadable state' 'the release for v1.2.3 has an unknown state: null'
expect 'draft over an unreadable state: only looks' "$tag_call
view v1.2.3 $look" "$(calls gh/calls)"

fresh_assets 1.2.3
: >"$here/gh/fails.view"
run draft v1.2.3 "$commit" "$here/assets"
refused 'draft when the lookup fails' 'the release for v1.2.3 could not be looked up'
expect 'draft when the lookup fails: stops there' "$tag_call
view v1.2.3 $look" "$(calls gh/calls)"
grep -qx 'HTTP 502: Bad Gateway' "$here/stderr" || fail "draft when the lookup fails: hides gh's error"

for upload in "loses.airspace-1.2.3-$arm.tar.gz" "cuts.airspace-1.2.3-$intel.tar.gz" \
  loses.install.sh alters.install.sh "alters.airspace-1.2.3-$arm.tar.gz"; do
  fresh_assets 1.2.3
  : >"$here/gh/$upload"
  run draft v1.2.3 "$commit" "$here/assets"
  refused "an upload that $upload" \
    "the uploaded assets of v1.2.3 differ from $here/assets"
done

fresh_assets 1.2.3
: >"$here/gh/fails.view.assets"
run draft v1.2.3 "$commit" "$here/assets"
refused 'draft when the upload cannot be checked' \
  'the assets of v1.2.3 could not be looked up'

fresh_assets 1.2.3
git -C "$here/gh/remote" tag -f v1.2.3 "$commit" >/dev/null
run draft v1.2.3 "$commit" "$here/assets"
accepted 'draft from a lightweight tag'

for kind in lightweight annotated; do
  fresh_assets 1.2.3
  existing_release true false
  if [ "$kind" = annotated ]; then move_tag -a -m moved; else move_tag; fi
  run draft v1.2.3 "$commit" "$here/assets"
  refused "draft after a moved $kind tag" \
    "tag v1.2.3 names $other, not the tested commit $commit"
  expect "draft after a moved $kind tag: leaves its draft alone" "$tag_call" "$(calls gh/calls)"
done

fresh_assets 1.2.3
git -C "$here/gh/remote" tag -d v1.2.3 >/dev/null
run draft v1.2.3 "$commit" "$here/assets"
refused 'draft after the tag is gone' 'the commit of tag v1.2.3 could not be looked up'

fresh_assets 1.2.3
: >"$here/gh/fails.create"
run draft v1.2.3 "$commit" "$here/assets"
refused 'draft when the draft fails' 'the draft of v1.2.3 was not created'

fresh_assets 1.2.3
echo 'other bytes' >"$here/assets/airspace-1.2.3-$arm.tar.gz"
run draft v1.2.3 "$commit" "$here/assets"
refused 'draft a changed archive' 'a file does not match SHA256SUMS'
expect 'draft a changed archive: never asks GitHub' '' "$(calls gh/calls)"

fresh_assets 1.2.3
sed 1d "$here/assets/SHA256SUMS" >"$here/one-sum"
cp "$here/one-sum" "$here/assets/SHA256SUMS"
run draft v1.2.3 "$commit" "$here/assets"
refused 'draft with one sum' 'SHA256SUMS does not name every file of 1.2.3'
expect 'draft with one sum: never asks GitHub' '' "$(calls gh/calls)"

fresh_assets 1.2.3
mv "$here/assets/SHA256SUMS" "$here/moved"
run draft v1.2.3 "$commit" "$here/assets"
refused 'draft without sums' 'SHA256SUMS is missing'

fresh_assets 1.2.3
mv "$here/assets/install.sh" "$here/moved"
run draft v1.2.3 "$commit" "$here/assets"
refused 'draft without the bootstrap' 'install.sh is missing'
expect 'draft without the bootstrap: never asks GitHub' '' "$(calls gh/calls)"

for extra in notes.txt .hidden "airspace-1.2.4-$arm.tar.gz"; do
  fresh_assets 1.2.3
  echo extra >"$here/assets/$extra"
  run draft v1.2.3 "$commit" "$here/assets"
  refused "draft with $extra" "$extra does not belong in this release"
  expect "draft with $extra: never asks GitHub" '' "$(calls gh/calls)"
done

fresh_assets 1.2.3
mv "$repo/packaging/make-bootstrap.sh" "$here/moved"
run draft v1.2.3 "$commit" "$here/assets"
refused 'draft an unexpected bootstrap' 'install.sh does not belong in this release'
mv "$here/assets/install.sh" "$here/moved-asset"
sed '$d' "$here/assets/SHA256SUMS" >"$here/archive-sums"
cp "$here/archive-sums" "$here/assets/SHA256SUMS"
run draft v1.2.3 "$commit" "$here/assets"
accepted 'draft without a bootstrap script'

fresh_assets 1.4.0
existing_release true false
run draft v1.4.0 "$commit" "$here/assets"
refused 'draft without notes' 'CHANGELOG.md has no notes for 1.4.0'
expect 'draft without notes: leaves the draft alone' '' "$(calls gh/calls)"

# Makes the draft of v1.2.3 that CI leaves, with everything that publishing it needs.
fresh_draft() {
  fresh_assets 1.2.3
  existing_release true false
  mv "$here/gh/assets" "$here/moved"
  cp -r "$here/assets" "$here/gh/assets"
  echo '{"enabled":true,"enforced_by_owner":false}' >"$here/gh/enabled"
  ran success "$commit"
  mkdir "$here/gh/rulesets"
  ruleset 1 tag-creation .
  ruleset 2 tag-lock .
  sums=$(sha256sum <"$here/gh/assets/SHA256SUMS" | cut -c1-64)
}
# ruleset ID NAME JQ: the shipped ruleset NAME, as GitHub answers it, changed by JQ.
ruleset() {
  jq --argjson id "$1" ".id = \$id | $3" "$source_root/.github/rulesets/$2.json" >"$here/gh/rulesets/$1.json"
}
masked() {
  printf '%s\n' "$out" | sed "s/$commit/COMMIT/;s/$sums/SUMS/"
}
ran() {
  printf '{"workflow_runs":[{"conclusion":"%s","head_sha":"%s"}]}\n' "$1" "$2" >"$here/gh/run"
}
resum() {
  (cd "$here/gh/assets" && sha256sum "$@" >SHA256SUMS)
}
stops() {
  script publish-release --apply v1.2.3
  refused "publish-release $1" "$2"
  ! grep -q '^api PATCH' "$here/gh/calls" || fail "publish-release $1: publishes"
}
checked="publish-release: v1.2.3 is a draft of COMMIT, and its files match SHA256SUMS (sha256:SUMS)"

for usage in '' --apply 'v1.2.3 --apply' '--publish v1.2.3' 1.2.3 'v1/../2' 'v1&page=2' 'v1.2.3 x'; do
  fresh_draft
  # shellcheck disable=SC2086
  script publish-release $usage
  expect "publish-release '$usage' is a usage error" '64 ' "$status $(calls gh/calls)"
done

fresh_draft
from=$here
script publish-release v1.2.3
accepted 'publish-release without the flag'
expect 'publish-release without the flag: prints its plan' "$checked
publish-release: would run: gh api -X PATCH repos/{owner}/{repo}/releases/101 -F draft=false -f tag_name=v1.2.3" \
  "$(masked)"
expect 'publish-release without the flag: publishes nothing' 'true false' \
  "$(cat "$here/gh/draft" "$here/gh/immutable" | paste -sd ' ' -)"
! grep -q '^api PATCH' "$here/gh/calls" || fail 'publish-release without the flag: edits the release'

script publish-release --apply v1.2.3
accepted 'publish-release'
expect 'publish-release: says so' "$checked
publish-release: v1.2.3 is published and immutable" "$(masked)"
publish_calls='api PATCH repos/{owner}/{repo}/releases/101 draft=false tag_name=v1.2.3
api GET repos/{owner}/{repo}/releases/101'
expect 'publish-release: reads the tag just before publishing and again after' "$tag_call
$publish_calls
$tag_call" "$(tail -n 4 "$here/gh/calls")"
expect 'publish-release: reads the draft once, then takes its files by id' \
  'api GET repos/{owner}/{repo}/releases?per_page=100
api GET repos/{owner}/{repo}/releases/assets/1011
api GET repos/{owner}/{repo}/releases/assets/1012
api GET repos/{owner}/{repo}/releases/assets/1013
api GET repos/{owner}/{repo}/releases/assets/1014' \
  "$(awk '/releases[?\/]/' "$here/gh/calls" | tail -n 7 | head -n 5)"

setting='immutable releases are not confirmed as on; as a repository admin, run sh .github/scripts/apply-settings.sh --apply immutable'
for answer in '{"enabled":false}' '{"enabled":null}' '{}' ''; do
  fresh_draft
  echo "$answer" >"$here/gh/enabled"
  stops "with the setting '$answer'" "$setting"
done
fresh_draft
mv "$here/gh/enabled" "$here/moved-setting"
stops 'with an unreadable setting' "$setting"

redraft='v1.2.3 is public but not immutable; run gh release edit v1.2.3 --draft=true, then turn on immutable releases and publish again'
for immutable in true false; do
  fresh_draft
  echo false >"$here/gh/draft"
  echo "$immutable" >"$here/gh/immutable"
  case $immutable in
    true) why='v1.2.3 is not a draft; to check the published release, run this without --apply' ;;
    false) why=$redraft ;;
  esac
  stops "of a public release (immutable $immutable)" "$why"
done

for flag in '' --apply; do
  fresh_draft
  echo false >"$here/gh/draft"
  echo '{"enabled":false}' >"$here/gh/enabled"
  mv "$here/gh/rulesets/2.json" "$here/moved-ruleset"
  # shellcheck disable=SC2086
  script publish-release $flag v1.2.3
  refused "publish-release $flag of a mutable release with the setting and the tag lock off" "$redraft"
done

# Publishes the fixture's draft behind the script's back.
fresh_published() {
  fresh_draft
  echo false >"$here/gh/draft"
  echo true >"$here/gh/immutable"
}
fresh_published
script publish-release v1.2.3
accepted 'publish-release of a published release'
expect 'publish-release of a published release: says what it checked' \
  'publish-release: v1.2.3 is published and immutable from COMMIT, and its files match SHA256SUMS (sha256:SUMS)' \
  "$(masked)"
! grep -q '^api PATCH' "$here/gh/calls" || fail 'publish-release of a published release: edits it'
fresh_published
echo '{"enabled":false}' >"$here/gh/enabled"
script publish-release v1.2.3
accepted 'publish-release of a published release with the setting off'
fresh_published
echo other >"$here/gh/assets/install.sh"
script publish-release v1.2.3
refused 'publish-release of a published release with another file' \
  'a file of v1.2.3 does not match SHA256SUMS'
fresh_published
move_tag
script publish-release v1.2.3
refused 'publish-release of a published release with a moved tag' \
  "tag v1.2.3 names $other, but CI built $commit"

unlocked='tag v1.2.3 is not confirmed as locked against moving and deleting; as a repository admin, run sh .github/scripts/apply-settings.sh --apply tags'
fresh_draft
: >"$here/gh/unlocks.download"
stops 'after the tag lock is removed during the run' "$unlocked"
for change in '.enforcement = "disabled"' '.enforcement = "evaluate"' '.target = "branch"' \
  '.rules = [{type: "update"}]' '.rules = [{type: "deletion"}]' \
  '.conditions.ref_name.include = ["refs/tags/release-*"]' '.conditions.ref_name.include = []' \
  '.conditions.ref_name.exclude = ["refs/tags/v1*"]' 'del(.conditions)' \
  '.bypass_actors = [{actor_id: 5, actor_type: "RepositoryRole", bypass_mode: "always"}]' \
  'del(.bypass_actors)'; do
  fresh_draft
  ruleset 2 tag-lock "$change"
  stops "with a tag ruleset changed by $change" "$unlocked"
done
fresh_draft
mv "$here/gh/rulesets/2.json" "$here/moved-ruleset"
stops 'with only the creation ruleset' "$unlocked"
for unreadable in rulesets ruleset; do
  fresh_draft
  : >"$here/gh/fails.$unreadable"
  stops "with unreadable $unreadable" "$unlocked"
done
for include in '~ALL' refs/tags/v1.2.3; do
  fresh_draft
  ruleset 2 tag-lock ".conditions.ref_name.include = [\"$include\"]"
  script publish-release v1.2.3
  accepted "publish-release with a tag lock on $include"
done
fresh_draft
ruleset 2 tag-lock '.rules = [{type: "update"}]'
ruleset 3 tag-lock '.rules = [{type: "deletion"}]'
script publish-release v1.2.3
accepted 'publish-release with the lock split over two rulesets'

fresh_draft
git -C "$here/gh/remote" commit-tree -m other "$commit^{tree}" >"$here/gh/moves.download"
stops 'of a tag moved while downloading' \
  "tag v1.2.3 now names $(cat "$here/gh/moves.download"), but CI built $commit; nothing was published"
fresh_draft
git -C "$here/gh/remote" commit-tree -m other "$commit^{tree}" >"$here/gh/moves.publish"
script publish-release --apply v1.2.3
refused 'publish-release of a tag moved while publishing' \
  "v1.2.3 is public, but its tag names $(cat "$here/gh/moves.publish") and CI built $commit; withdraw it as docs/releasing.md says"
fresh_draft
: >"$here/gh/hides.publish"
script publish-release --apply v1.2.3
refused 'publish-release when the tag cannot be read back' \
  'v1.2.3 is published and immutable, but its tag could not be read back; check it with sh .github/scripts/publish-release.sh v1.2.3'
fresh_draft
mv "$here/gh/draft" "$here/moved-draft"
stops 'without a release' 'there is no release v1.2.3'
fresh_draft
: >"$here/gh/fails.list"
stops 'when the releases cannot be listed' 'the release v1.2.3 could not be read'
fresh_draft
: >"$here/gh/second"
stops 'with two releases of one tag' \
  'v1.2.3 has more than one release; delete the extra drafts by hand'
fresh_draft
: >"$here/gh/cuts.asset"
stops 'when a download is not what the release lists' 'a file of v1.2.3 is not the one its release lists'
fresh_draft
: >"$here/gh/replaces.download"
stops 'of a draft replaced while downloading' 'the files of v1.2.3 could not be downloaded'

for conclusion in failure cancelled null; do
  fresh_draft
  ran "$conclusion" "$commit"
  stops "after a run that ended in $conclusion" 'the newest release run of v1.2.3 has not succeeded'
done
fresh_draft
echo '{"workflow_runs":[]}' >"$here/gh/run"
stops 'without a run' 'the newest release run of v1.2.3 has not succeeded'
fresh_draft
mv "$here/gh/run" "$here/moved-run"
stops 'with an unreadable run' 'the release run of v1.2.3 could not be read'

for kind in lightweight annotated; do
  fresh_draft
  if [ "$kind" = annotated ]; then move_tag -a -m moved; else move_tag; fi
  stops "after a moved $kind tag" "tag v1.2.3 names $other, but CI built $commit"
done
fresh_draft
git -C "$here/gh/remote" tag -d v1.2.3 >/dev/null
stops 'after the tag is gone' 'the commit of tag v1.2.3 could not be read'
fresh_draft
move_tag
ran success "$other"
stops 'from a checkout without the commit' "this checkout does not have $other; run git fetch"

fresh_draft
: >"$here/gh/fails.asset"
stops 'when the download fails' 'the files of v1.2.3 could not be downloaded'
for missing in SHA256SUMS install.sh "airspace-1.2.3-$arm.tar.gz"; do
  fresh_draft
  mv "$here/gh/assets/$missing" "$here/moved-asset"
  stops "without $missing" 'v1.2.3 does not hold exactly the expected files; it holds:'
done
for extra in notes.txt .hidden; do
  fresh_draft
  echo extra >"$here/gh/assets/$extra"
  stops "with $extra" 'v1.2.3 does not hold exactly the expected files; it holds:'
done
for altered in install.sh "airspace-1.2.3-$intel.tar.gz"; do
  fresh_draft
  echo other >"$here/gh/assets/$altered"
  stops "with another $altered" 'a file of v1.2.3 does not match SHA256SUMS'
done
fresh_draft
resum "airspace-1.2.3-$arm.tar.gz" "airspace-1.2.3-$intel.tar.gz"
stops 'with a sum missing' 'SHA256SUMS of v1.2.3 does not name exactly the expected files'

fresh_draft
git -C "$repo" rm --quiet -f packaging/make-bootstrap.sh
commit_all
git -C "$here/gh/remote" fetch --quiet "$repo" main
git -C "$here/gh/remote" tag -f v1.2.3 "$commit" >/dev/null
ran success "$commit"
: >"$repo/packaging/make-bootstrap.sh"
stops 'with a bootstrap that its commit cannot make' \
  'v1.2.3 does not hold exactly the expected files; it holds:'
mv "$here/gh/assets/install.sh" "$here/moved-asset"
resum "airspace-1.2.3-$arm.tar.gz" "airspace-1.2.3-$intel.tar.gz"
script publish-release --apply v1.2.3
accepted 'publish-release without a bootstrap in its commit'

fresh_draft
: >"$here/gh/mutable"
script publish-release --apply v1.2.3
refused 'publish-release of a release that is not immutable' \
  'v1.2.3 is public but not immutable; run gh release edit v1.2.3 --draft=true, then turn on immutable releases and publish again'
expect 'publish-release of a release that is not immutable: changes nothing further' \
  "$publish_calls" "$(tail -n 2 "$here/gh/calls")"

fresh_draft
: >"$here/gh/replaces.publish"
script publish-release --apply v1.2.3
unfound='GitHub answered 404 to publishing v1.2.3 and to reading it back, so nothing was published; the checked draft was deleted or replaced, or the gh token lost access to it: check gh auth status, then run this again'
refused 'publish-release of a draft replaced after the check' "$unfound"
expect 'publish-release of a draft replaced after the check: publishes nothing' 'true false' \
  "$(cat "$here/gh/draft" "$here/gh/immutable" | paste -sd ' ' -)"
fresh_draft
: >"$here/gh/revokes.publish"
script publish-release --apply v1.2.3
refused 'publish-release after access to the draft is lost' "$unfound"

workflow='the gh token lacks the workflow permission, which GitHub needs when the commit changes workflow files'
fresh_draft
: >"$here/gh/forbids.publish"
script publish-release --apply v1.2.3
refused 'publish-release that GitHub answers 404' \
  "GitHub answered 404 to publishing, but the checked draft of v1.2.3 is still there, so nothing was published; probably $workflow: run gh auth refresh -s workflow, then publish again"
: >"$here/gh/fails.readback"
script publish-release --apply v1.2.3
refused 'publish-release that GitHub answers 404, with no readback' \
  "GitHub answered 404 to publishing v1.2.3, and the release could not be read back: either the draft was deleted or replaced, or $workflow; see gh release view v1.2.3"

fresh_draft
: >"$here/gh/swaps.publish"
script publish-release --apply v1.2.3
refused 'publish-release of files changed after the check' \
  'v1.2.3 is public, but its files are not the ones checked; withdraw it as docs/releasing.md says'

# A tag that starts with the requested one is still another tag, and the second one runs a command
# wherever a shell reads it as code.
by_id='gh api -X PATCH repos/{owner}/{repo}/releases/101 -F'
for other in v1.2.30 'v9%s$(touch>injected);true'; do
  for answer in immutable mutable fails forbids; do
    fresh_draft
    printf '%s\n' "$other" >"$here/gh/renames.publish"
    draft_why="release 101 is still a draft, but its tag is now $other, not v1.2.3, so nothing was published; delete it and run the release workflow for v1.2.3 again"
    case $answer in
      immutable)
        why="release 101 is public and immutable under the tag $other, not v1.2.3; withdraw it: $by_id prerelease=true, then follow docs/releasing.md"
        ;;
      mutable)
        : >"$here/gh/mutable"
        why="release 101 is public under the tag $other, not v1.2.3, and is not immutable; make it a draft again: $by_id draft=true, then check who changed it"
        ;;
      *)
        : >"$here/gh/$answer.publish"
        why=$draft_why
        ;;
    esac
    script publish-release --apply v1.2.3
    refused "publish-release ($answer) of a release read back as $other" "$why"
    expect "publish-release ($answer) of a release read back as $other: runs nothing from the tag" \
      '' "$(find "$here" -name injected)"
  done
done

fresh_draft
: >"$here/gh/unanswered.publish"
script publish-release --apply v1.2.3
expect 'publish-release when the answer is lost: the release read back decides' 0 "$status"
fresh_draft
: >"$here/gh/fails.publish"
script publish-release --apply v1.2.3
refused 'publish-release when GitHub refuses' 'v1.2.3 is still a draft; publish again'
fresh_draft
: >"$here/gh/fails.readback"
script publish-release --apply v1.2.3
refused 'publish-release when the release cannot be read back' \
  'v1.2.3 may be public; check it with sh .github/scripts/publish-release.sh v1.2.3, then follow docs/releasing.md'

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
