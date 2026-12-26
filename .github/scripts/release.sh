#!/bin/sh
# Every decision the release workflow makes, one command per step.
set -eu

license_files='LICENSE NOTICE OFL-Inter.txt OFL-JetBrainsMono.txt RUST-STD.html THIRD-PARTY.txt'

usage() {
  cat >&2 <<'USAGE'
usage: release.sh check TAG
       release.sh notes VERSION
       release.sh archive TARGET OUT_DIR
       release.sh smoke ARCHIVE VERSION COMMIT
       release.sh assets VERSION IN_DIR OUT_DIR
       release.sh draft TAG COMMIT ASSET_DIR
USAGE
  exit 64
}

complain() {
  printf 'release: %s\n' "$1" >&2
  failed=1
}

die() {
  complain "$1"
  exit 1
}

absolute() {
  case $1 in
    /*) printf '%s\n' "$1" ;;
    *) printf '%s/%s\n' "$PWD" "$1" ;;
  esac
}

workspace_version() {
  awk '
    /^\[/ { inside = ($0 == "[workspace.package]") }
    inside && /^version = "/ { split($0, part, "\""); print part[2]; exit }
  ' Cargo.toml
}

archive_names() {
  printf 'airspace-%s-%s.tar.gz\n' "$1" aarch64-unknown-linux-gnu "$1" x86_64-unknown-linux-gnu
}

section() {
  [ -f CHANGELOG.md ] || return 0
  heading="## [$1]" awk '
    /^## / { inside = (index($0, ENVIRON["heading"]) == 1); next }
    inside && (started || NF) { started = 1; print }
  ' CHANGELOG.md
}

notes() {
  body=$(section "$1")
  case $1 in
    *-*) [ -n "$body" ] || body=$(section Unreleased) ;;
  esac
  [ -n "$body" ] || die "CHANGELOG.md has no notes for $1"
  printf '%s\n' "$body"
}

check() {
  version=$(workspace_version)
  [ -n "$version" ] || die 'Cargo.toml names no workspace version'
  [ "$1" = "v$version" ] || complain "tag $1 does not match the workspace version $version"
  git merge-base --is-ancestor HEAD origin/main || complain 'this commit is not on main'
  (notes "$version" >/dev/null) || failed=1
  if [ ! -f NOTICE ]; then
    complain 'NOTICE is missing'
  elif grep -q '^Not yet covered:' NOTICE; then
    complain 'NOTICE still lists a contribution without a license agreement'
  fi
  [ "$failed" -eq 0 ] || exit 1
  case $version in
    *-*) prerelease=true ;;
    *) prerelease=false ;;
  esac
  printf 'version=%s\nprerelease=%s\n' "$version" "$prerelease"
}

add_license() {
  [ -s "$1" ] || die "$1 is missing"
  cp -- "$1" "$tmp/root/licenses/$2"
}

archive() {
  target=$1
  out=$2
  host=$(rustc -vV | sed -n 's/^host: //p')
  [ "$host" = "$target" ] || die "this machine builds $host, not $target"
  version=$(workspace_version)
  [ -n "$version" ] || die 'Cargo.toml names no workspace version'

  # The same commit must give the same archive whoever packs it.
  umask 022
  mkdir -p "$tmp/root/licenses"
  add_license LICENSE LICENSE
  add_license NOTICE NOTICE
  for font in OFL-Inter.txt OFL-JetBrainsMono.txt; do
    add_license "crates/airspace-web/assets/fonts/$font" "$font"
  done
  add_license "$(rustc --print sysroot)/share/doc/rust/COPYRIGHT-library.html" RUST-STD.html

  cargo fetch --locked
  # A new file in the repository would make the tree dirty, and bundle.sh refuses that.
  bash packaging/bundle.sh "$tmp/root/bundle"
  cargo about generate --workspace --offline --locked --fail \
    -c .config/about.toml .config/about.hbs >"$tmp/root/licenses/THIRD-PARTY.txt" ||
    die 'cargo about could not list the third-party licenses'
  [ -s "$tmp/root/licenses/THIRD-PARTY.txt" ] || die 'THIRD-PARTY.txt is missing'

  tar --sort=name --owner=0 --group=0 --numeric-owner --mtime="@$(git show -s --format=%ct HEAD)" \
    -C "$tmp/root" -cf "$tmp/archive.tar" bundle licenses
  mkdir -p "$out"
  gzip -n <"$tmp/archive.tar" >"$out/airspace-$version-$target.tar.gz"
}

# Runs a program of the unpacked bundle where it can reach neither this account nor a daemon.
isolated() (
  cd "$tmp/root"
  exec env -i PATH=/usr/bin:/bin HOME="$tmp/home" AIRSPACE_STATE_DIR="$tmp/state" \
    AIRSPACE_SOCKET="$tmp/run/airspace.sock" AIRSPACE_CONFIG="$tmp/config/machine.toml" \
    AIRSPACE_LIB_DIR="$tmp/lib" PREFIX="$tmp/prefix" SYSTEMD_USER_DIR="$tmp/units" \
    XDG_CONFIG_HOME="$tmp/config" XDG_RUNTIME_DIR="$tmp/run" "$@"
)

check_glibc() {
  if ! objdump -T "$tmp/root/bundle/$1" >"$tmp/symbols"; then
    complain "smoke: objdump cannot read $1"
    return
  fi
  newer=$(grep -o 'GLIBC_[0-9][0-9.]*' "$tmp/symbols" | sort -u | awk -F '[_.]' '
    $2 > 2 || ($2 == 2 && $3 > 39)' | paste -sd ' ' -)
  [ -z "$newer" ] || complain "smoke: $1 needs $newer, above glibc 2.39"
}

smoke() {
  file=$1
  version=$2
  commit=$3
  mkdir "$tmp/root" "$tmp/home" "$tmp/state" "$tmp/config" "$tmp/lib" "$tmp/prefix" "$tmp/units"
  mkdir -m 700 "$tmp/run"
  tar -xzf "$file" -C "$tmp/root" || die "smoke: $file does not unpack"
  [ "$(LC_ALL=C ls -A "$tmp/root")" = 'bundle
licenses' ] || die 'smoke: the archive root does not hold exactly bundle and licenses'

  for name in $license_files; do
    [ -s "$tmp/root/licenses/$name" ] || complain "smoke: licenses/$name is missing"
  done
  grep -qF "\"commit\":\"$commit\"" "$tmp/root/bundle/MANIFEST.json" ||
    complain "smoke: MANIFEST.json does not name $commit"
  check_glibc bin/aspc
  check_glibc bin/airspaced
  [ "$(isolated bundle/bin/aspc --version)" = "aspc $version" ] ||
    complain "smoke: aspc --version does not print aspc $version"
  isolated bundle/bin/airspaced --print-config >/dev/null ||
    complain 'smoke: airspaced --print-config fails'
  isolated bundle/bin/aspc import bundle >/dev/null || complain 'smoke: aspc import bundle fails'
  if ! said=$(isolated bundle/bin/aspc run -- /bin/echo smoke) || [ "$said" != smoke ]; then
    complain 'smoke: aspc run does not print smoke without a daemon'
  fi
  [ "$failed" -eq 0 ] || exit 1
}

holds_exactly() {
  for name in $2; do
    [ -f "$1/$name" ] || complain "$name is missing"
  done
  for path in "$1"/* "$1"/.[!.]* "$1"/..?*; do
    [ -e "$path" ] || [ -L "$path" ] || continue
    printf '%s\n' "$2" | grep -qxF -e "${path##*/}" ||
      complain "${path##*/} does not belong in this release"
  done
  [ "$failed" -eq 0 ] || exit 1
}

assets() {
  version=$1
  in=$2
  out=$3
  names=$(archive_names "$version")
  holds_exactly "$in" "$names"

  mkdir -p "$out"
  # Everything in this folder is published, so a leftover from another run must not stay in it.
  [ -z "$(ls -A "$out")" ] || die "$out is not empty"
  for name in $names; do
    cp -- "$in/$name" "$out/$name"
  done
  # shellcheck disable=SC2086
  (cd "$out" && sha256sum $names >SHA256SUMS)
  if [ -e packaging/make-bootstrap.sh ]; then
    bash packaging/make-bootstrap.sh "$version" "$out/SHA256SUMS" "$out/install.sh" ||
      die 'packaging/make-bootstrap.sh failed'
    [ -s "$out/install.sh" ] || die 'packaging/make-bootstrap.sh wrote nothing'
    (cd "$out" && sha256sum install.sh >>SHA256SUMS)
  fi
}

# Prints true, false or absent.
is_draft() {
  if ! gh release view "$1" --json isDraft --jq .isDraft 2>"$tmp/lookup"; then
    if ! grep -qx 'release not found' "$tmp/lookup"; then
      cat "$tmp/lookup" >&2
      return 1
    fi
    echo absent
  fi
}

draft() {
  tag=$1
  commit=$2
  dir=$3
  version=${tag#v}
  names=$(archive_names "$version")
  [ ! -e packaging/make-bootstrap.sh ] || names=$(printf '%s\ninstall.sh' "$names")
  holds_exactly "$dir" "$(printf 'SHA256SUMS\n%s' "$names")"
  # A sums file that lost a line would still pass for the files it does name.
  [ "$(sed 's/^[0-9a-f]*  //' "$dir/SHA256SUMS")" = "$names" ] ||
    die "SHA256SUMS does not name every file of $version"
  (cd "$dir" && sha256sum --check --strict --quiet SHA256SUMS) ||
    die 'a file does not match SHA256SUMS'
  notes "$version" >"$tmp/notes"

  # A rerun of an old run must not make a draft for a tag that has since moved.
  # GitHub finds no commit for an annotated tag under the shorter commits/tags/TAG.
  named=$(gh api "repos/{owner}/{repo}/commits/refs/tags/$tag" --jq .sha) ||
    die "the commit of tag $tag could not be looked up"
  [ "$named" = "$commit" ] || die "tag $tag names $named, not the tested commit $commit"

  # Never delete here: a maintainer may publish between the look and the delete, and an immutable
  # release's tag name is then lost for good.
  state=$(is_draft "$tag") || die "the release for $tag could not be looked up"
  case $state in
    absent) ;;
    true) die "$tag already has a draft release; delete it with gh release delete $tag, then rerun this run" ;;
    false) die "$tag is already published; cut a new version" ;;
    *) die "the release for $tag has an unknown state: $state" ;;
  esac

  set -- --draft --verify-tag --title "$tag" --notes-file "$tmp/notes"
  case $version in
    *-*) set -- "$@" --prerelease --latest=false ;;
  esac
  gh release create "$tag" "$@" "$dir"/* || die "the draft of $tag was not created"

  (cd "$dir" && sha256sum -- *) | sed 's/^/sha256:/; s/  / /' | LC_ALL=C sort >"$tmp/local"
  gh release view "$tag" --json assets --jq '.assets[] | "\(.digest) \(.name)"' >"$tmp/uploaded" ||
    die "the assets of $tag could not be looked up"
  LC_ALL=C sort "$tmp/uploaded" | diff "$tmp/local" - >&2 ||
    die "the uploaded assets of $tag differ from $dir"
}

failed=0
command=${1-}
[ "$#" -eq 0 ] || shift
case $command:$# in
  check:1 | notes:1) ;;
  archive:2) set -- "$1" "$(absolute "$2")" ;;
  smoke:3) set -- "$(absolute "$1")" "$2" "$3" ;;
  assets:3) set -- "$1" "$(absolute "$2")" "$(absolute "$3")" ;;
  draft:3) set -- "$1" "$2" "$(absolute "$3")" ;;
  *) usage ;;
esac

root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$root"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
"$command" "$@"
