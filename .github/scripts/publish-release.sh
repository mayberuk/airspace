#!/bin/sh
# Publishes the draft release that CI made for a tag of this checkout's repository.
set -eu

usage() {
  echo 'publish-release: usage: publish-release.sh [--apply] TAG' >&2
  exit 64
}

die() {
  printf 'publish-release: %s\n' "$1" >&2
  exit 1
}

apply=no
if [ "${1-}" = --apply ]; then
  apply=yes
  shift
fi
[ "$#" -eq 1 ] || usage
tag=$1
case $tag in
  *[!0-9A-Za-z.-]*) usage ;;
  v[0-9]*) version=${tag#v} ;;
  *) usage ;;
esac

cd "$(dirname "$0")/../.."
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

enabled=$(gh api 'repos/{owner}/{repo}/immutable-releases' --jq .enabled) || enabled=unreadable
[ "$enabled" = true ] ||
  die 'immutable releases are not confirmed as on; as a repository admin, run sh .github/scripts/apply-settings.sh --apply immutable'

# A rerun of CI can replace the draft under the same tag, so every later step names the id read here.
# Only the list shows drafts: releases/tags/TAG finds published releases alone.
releases='repos/{owner}/{repo}/releases'
# The release's own line, then one line for each of its files.
lines='"release \(.id) \(.draft) \(.immutable) \(.tag_name)", (.assets[] | "asset \(.id) \(.digest) \(.name)")'
draft=$(gh api --paginate "$releases?per_page=100" --jq ".[] | select(.tag_name == \"$tag\") | $lines") ||
  die "the release $tag could not be read"
header=$(printf '%s\n' "$draft" | grep '^release ') || die "there is no release $tag"
case $header in
  *'
'*) die "$tag has more than one release; delete the extra drafts by hand" ;;
  *' true '*) ;;
  *) die "$tag is not a draft" ;;
esac
id=${header#release }
id=${id%% *}
assets=$(printf '%s\n' "$draft" | sed -n '/^asset /p' | LC_ALL=C sort -k4)

# GitHub itself records the pushed commit on the run, and neither moving the tag nor editing the
# draft changes that record. A moved tag starts a newer run, so an older one does not count.
run=$(gh api "repos/{owner}/{repo}/actions/workflows/release.yml/runs?event=push&branch=$tag&per_page=1" \
  --jq '.workflow_runs[0] | "\(.conclusion) \(.head_sha)"') ||
  die "the release run of $tag could not be read"
case $run in
  'success '*) built=${run#success } ;;
  *) die "the newest release run of $tag has not succeeded" ;;
esac

named=$(gh api "repos/{owner}/{repo}/commits/refs/tags/$tag" --jq .sha) ||
  die "the commit of tag $tag could not be read"
[ "$named" = "$built" ] || die "tag $tag names $named, but CI built $built"

bootstrap=$(git ls-tree --name-only "$built" packaging/make-bootstrap.sh) ||
  die "this checkout does not have $built; run git fetch"
summed="airspace-$version-aarch64-unknown-linux-gnu.tar.gz
airspace-$version-x86_64-unknown-linux-gnu.tar.gz${bootstrap:+
install.sh}"

# The names are checked before any download, because each one becomes a path.
found=$(printf '%s\n' "$assets" | sed 's/^asset [^ ]* [^ ]* //')
[ "$found" = "SHA256SUMS
$summed" ] || die "$tag does not hold exactly the expected files; it holds:
$found"
mkdir "$tmp/files"
printf '%s\n' "$assets" | while read -r _ asset _ name; do
  gh api -H 'Accept: application/octet-stream' "$releases/assets/$asset" >"$tmp/files/$name" || exit 1
done || die "the files of $tag could not be downloaded"
got=$(printf '%s\n' "$assets" | while read -r _ asset _ name; do
  printf 'asset %s sha256:%s %s\n' "$asset" "$(sha256sum <"$tmp/files/$name" | cut -c1-64)" "$name"
done)
[ "$got" = "$assets" ] || die "a file of $tag is not the one its release lists"
[ "$(sed 's/^[0-9a-f]*  //' "$tmp/files/SHA256SUMS")" = "$summed" ] ||
  die "SHA256SUMS of $tag does not name exactly the expected files"
(cd "$tmp/files" && sha256sum --check --strict --quiet SHA256SUMS) ||
  die "a file of $tag does not match SHA256SUMS"

echo "publish-release: $tag is a draft of $built, and its files match SHA256SUMS"
if [ "$apply" = no ]; then
  echo "publish-release: would run: gh api -X PATCH $releases/$id -F draft=false -f tag_name=$tag"
  exit 0
fi

# GitHub may apply a change whose answer was lost, so the release read back decides. A 404 is the
# exception: that release is gone, so nothing was published.
if ! gh api -X PATCH "$releases/$id" -F draft=false -f "tag_name=$tag" >/dev/null 2>"$tmp/patch"; then
  cat "$tmp/patch" >&2
  ! grep -q 'HTTP 404' "$tmp/patch" ||
    die "the checked draft of $tag is gone, so nothing was published; run this again"
fi
state=$(gh api "$releases/$id" --jq "$lines") || state=unreadable
now=$(printf '%s\n' "$state" | sed -n '/^asset /p' | LC_ALL=C sort -k4)
case $(printf '%s\n' "$state" | sed -n 1p) in
  "release $id false true $tag")
    [ "$now" = "$assets" ] ||
      die "$tag is public, but its files are not the ones checked; withdraw it as docs/releasing.md says"
    echo "publish-release: $tag is published and immutable"
    ;;
  "release $id false false "*)
    die "$tag is public but not immutable; run gh release edit $tag --draft=true, then turn on immutable releases and publish again"
    ;;
  "release $id true "*) die "$tag is still a draft; publish again" ;;
  *) die "$tag may be public; run gh release view $tag --json isDraft,isImmutable, then follow docs/releasing.md" ;;
esac
