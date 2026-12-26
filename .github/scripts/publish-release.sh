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

draft=$(gh release view "$tag" --json isDraft --jq .isDraft) || die "the release $tag could not be read"
[ "$draft" = true ] || die "$tag is not a draft"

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

mkdir "$tmp/files"
gh release download "$tag" --dir "$tmp/files" || die "the files of $tag could not be downloaded"
found=$(LC_ALL=C ls -A "$tmp/files")
[ "$found" = "SHA256SUMS
$summed" ] || die "$tag does not hold exactly the expected files; it holds:
$found"
[ "$(sed 's/^[0-9a-f]*  //' "$tmp/files/SHA256SUMS")" = "$summed" ] ||
  die "SHA256SUMS of $tag does not name exactly the expected files"
(cd "$tmp/files" && sha256sum --check --strict --quiet SHA256SUMS) ||
  die "a file of $tag does not match SHA256SUMS"

echo "publish-release: $tag is a draft of $built, and its files match SHA256SUMS"
if [ "$apply" = no ]; then
  echo "publish-release: would run: gh release edit $tag --draft=false"
  exit 0
fi

# GitHub may apply an edit whose answer was lost, so the release read back decides, not this command.
gh release edit "$tag" --draft=false || :
state=$(gh release view "$tag" --json isDraft,isImmutable --jq '"\(.isDraft) \(.isImmutable)"') ||
  state=unreadable
case $state in
  'false true') echo "publish-release: $tag is published and immutable" ;;
  'false false')
    die "$tag is public but not immutable; run gh release edit $tag --draft=true, then turn on immutable releases and publish again"
    ;;
  'true '*) die "$tag is still a draft; publish again" ;;
  *) die "$tag may be public; run gh release view $tag --json isDraft,isImmutable, then follow docs/releasing.md" ;;
esac
