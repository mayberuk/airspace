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

# Publishing has no commit precondition, so only a ruleset can hold the tag still until the release
# locks it. One with an exclusion or a bypass actor does not count, and neither does an unreadable one.
locks="select(.target == \"tag\" and .enforcement == \"active\" and .bypass_actors == []
  and .conditions.ref_name.exclude == []
  and (.conditions.ref_name.include | any(. == \"~ALL\" or . == \"refs/tags/v*\" or . == \"refs/tags/$tag\")))
  | .rules[].type"
require_lock() {
  rulesets=$(gh api --paginate 'repos/{owner}/{repo}/rulesets?targets=tag&per_page=100' --jq '.[].id') ||
    rulesets=
  locked=$(for ruleset in $rulesets; do
    rules=$(gh api "repos/{owner}/{repo}/rulesets/$ruleset" --jq "$locks") || continue
    printf '%s\n' "$rules"
  done)
  { printf '%s\n' "$locked" | grep -qx update && printf '%s\n' "$locked" | grep -qx deletion; } ||
    die "tag $tag is not confirmed as locked against moving and deleting; as a repository admin, run sh .github/scripts/apply-settings.sh --apply tags"
}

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
esac
id=${header#release }
id=${id%% *}
redraft="$tag is public but not immutable; run gh release edit $tag --draft=true, then turn on immutable releases and publish again"
published=no
# Only a draft needs the setting and the lock to be reported: a public mutable release must reach its
# instruction while either is off.
case ${header#"release $id "} in
  'true '*)
    enabled=$(gh api 'repos/{owner}/{repo}/immutable-releases' --jq .enabled) || enabled=unreadable
    [ "$enabled" = true ] ||
      die 'immutable releases are not confirmed as on; as a repository admin, run sh .github/scripts/apply-settings.sh --apply immutable'
    ;;
  'false true '*)
    [ "$apply" = no ] || die "$tag is not a draft; to check the published release, run this without --apply"
    published=yes
    ;;
  'false false '*) die "$redraft" ;;
  *) die "$tag is not a draft" ;;
esac
require_lock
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

tag_commit() {
  gh api "repos/{owner}/{repo}/commits/refs/tags/$tag" --jq .sha
}
named=$(tag_commit) || die "the commit of tag $tag could not be read"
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

what="a draft of"
[ "$published" = no ] || what="published and immutable from"
sums=$(sha256sum <"$tmp/files/SHA256SUMS" | cut -c1-64)
echo "publish-release: $tag is $what $built, and its files match SHA256SUMS (sha256:$sums)"
[ "$published" = no ] || exit 0
if [ "$apply" = no ]; then
  echo "publish-release: would run: gh api -X PATCH $releases/$id -F draft=false -f tag_name=$tag"
  exit 0
fi

require_lock
named=$(tag_commit) || die "the commit of tag $tag could not be read"
[ "$named" = "$built" ] || die "tag $tag now names $named, but CI built $built; nothing was published"

# GitHub may apply a change whose answer was lost, so the release read back decides.
refused=no
if ! gh api -X PATCH "$releases/$id" -F draft=false -f "tag_name=$tag" >/dev/null 2>"$tmp/patch"; then
  cat "$tmp/patch" >&2
  ! grep -q 'HTTP 404' "$tmp/patch" || refused=yes
fi
if ! state=$(gh api "$releases/$id" --jq "$lines" 2>"$tmp/readback"); then
  cat "$tmp/readback" >&2
  state=unreadable
  ! grep -q 'HTTP 404' "$tmp/readback" || state=gone
fi
# A release under another tag comes first, because every message after it names $tag. The commands
# take the id, as a tag may hold characters that a shell acts on.
line=$(printf '%s\n' "$state" | sed -n 1p)
case $line in
  "release $id "*)
    found_tag=${line#* * * * }
    if [ "$found_tag" != "$tag" ]; then
      case $line in
        "release $id false true "*) die "release $id is public and immutable under the tag $found_tag, not $tag; withdraw it: gh api -X PATCH $releases/$id -F prerelease=true, then follow docs/releasing.md" ;;
        "release $id false "*) die "release $id is public under the tag $found_tag, not $tag, and is not immutable; make it a draft again: gh api -X PATCH $releases/$id -F draft=true, then check who changed it" ;;
        *) die "release $id is still a draft, but its tag is now $found_tag, not $tag, so nothing was published; delete it and run the release workflow for $tag again" ;;
      esac
    fi
    ;;
esac
# GitHub answers 404 both for a release that is gone and for a token that may not publish it.
if [ "$refused" = yes ]; then
  workflow='the gh token lacks the workflow permission, which GitHub needs when the commit changes workflow files'
  case $state in
    "release $id true "*)
      die "GitHub answered 404 to publishing, but the checked draft of $tag is still there, so nothing was published; probably $workflow: run gh auth refresh -s workflow, then publish again"
      ;;
    gone)
      die "GitHub answered 404 to publishing $tag and to reading it back, so nothing was published; the checked draft was deleted or replaced, or the gh token lost access to it: check gh auth status, then run this again"
      ;;
    unreadable)
      die "GitHub answered 404 to publishing $tag, and the release could not be read back: either the draft was deleted or replaced, or $workflow; see gh release view $tag"
      ;;
  esac
fi
now=$(printf '%s\n' "$state" | sed -n '/^asset /p' | LC_ALL=C sort -k4)
case $line in
  "release $id false true $tag")
    [ "$now" = "$assets" ] ||
      die "$tag is public, but its files are not the ones checked; withdraw it as docs/releasing.md says"
    named=$(tag_commit) ||
      die "$tag is published and immutable, but its tag could not be read back; check it with sh .github/scripts/publish-release.sh $tag"
    [ "$named" = "$built" ] ||
      die "$tag is public, but its tag names $named and CI built $built; withdraw it as docs/releasing.md says"
    echo "publish-release: $tag is published and immutable"
    ;;
  "release $id false false "*) die "$redraft" ;;
  "release $id true "*) die "$tag is still a draft; publish again" ;;
  *) die "$tag may be public; check it with sh .github/scripts/publish-release.sh $tag, then follow docs/releasing.md" ;;
esac
