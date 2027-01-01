#!/bin/sh
# usage: release-workflow-test.sh [WORKFLOW_DIR]
# With a folder, checks only the release.yml in it. The expected lines quote the workflow's own
# expressions, so they must not expand.
# shellcheck disable=SC2016
set -eu

self=$(cd "$(dirname "$0")" && pwd)/$(basename "$0")
root=$(git -C "$(dirname "$self")" rev-parse --show-toplevel)
dir=${1:-$root/.github/workflows}
file=$dir/release.yml
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
failed=0

fail() {
  printf 'FAIL %s\n' "$1"
  failed=1
}

# block INDENT KEY: that key's lines, without comments and blank lines.
block() {
  awk -v indent="$1" -v key="$2:" '
    /^ *(#|$)/ { next }
    { depth = match($0, /[^ ]/) - 1 }
    depth <= indent { inside = (depth == indent && index(substr($0, depth + 1), key) == 1) }
    inside
  ' "$file"
}

has() {
  printf '%s\n' "$2" | grep -qxF -e "$3" || fail "$1"
}

same() {
  [ "$2" = "$3" ] || fail "$1"
}

[ -f "$file" ] || {
  fail "$file is missing"
  exit 1
}

same 'triggers: v* tags, by hand, and pull requests that touch the release' "$(block 0 on)" \
  'on:
  push:
    tags: ["v*"]
  workflow_dispatch:
    inputs:
      baseline_run:
        description: Id of an earlier run of this workflow, to upgrade from on a clean machine
        type: string
        required: false
  pull_request:
    paths:
      - .github/workflows/release.yml
      - .github/scripts/release.sh
      - .config/about.*
      - packaging/bundle.sh
      - packaging/make-bootstrap.sh'
same 'concurrency is per ref and never cancels' "$(block 0 concurrency)" \
  'concurrency:
  group: ${{ github.workflow }}-${{ github.ref }}
  cancel-in-progress: false'

jobs=$(awk '
  /^[a-z]/ { inside = /^jobs:/ }
  inside && /^  [A-Za-z0-9_-]+:/ { sub(/:.*/, ""); print substr($0, 3) }
' "$file" | paste -sd ' ' -)
same 'the jobs are check, build, smoke, assets, clean-machine and draft' "$jobs" \
  'check build smoke assets clean-machine draft'

same 'only draft has contents write: the default is read' "$(block 0 permissions)" \
  'permissions:
  contents: read'
for job in check build smoke assets; do
  ! block 2 "$job" | grep -q '^    permissions:' ||
    fail "only draft has contents write: $job sets permissions"
done
! grep -v '^ *#' "$file" | grep -Eq -e '--draft=|publish-release' ||
  fail 'the workflow never publishes'
draft=$(block 2 draft)
same 'only draft has contents write: draft has it' \
  "$(printf '%s\n' "$draft" | awk '/^    [^ ]/ { inside = /^    permissions:/ } inside')" \
  '    permissions:
      contents: write'

by_hand="    if: github.event_name == 'workflow_dispatch' && inputs.baseline_run != ''"
same 'draft has exactly the tag push guard, and only clean-machine has another condition' \
  "$(grep -E '^ *(- )?if:' "$file" || true)" \
  "$by_hand
    if: github.event_name == 'push' && github.ref_type == 'tag'"
has 'draft has exactly the tag push guard: on the draft job' "$draft" \
  "    if: github.event_name == 'push' && github.ref_type == 'tag'"

clean=$(block 2 clean-machine)
has 'clean-machine runs only when started by hand with a baseline' "$clean" "$by_hand"
same 'clean-machine has no write permission' \
  "$(printf '%s\n' "$clean" | awk '/^    [^ ]/ { inside = /^    permissions:/ } inside')" \
  '    permissions:
      contents: read
      actions: read'
has 'clean-machine runs on the ARM runner' "$clean" '    runs-on: ubuntu-24.04-arm'
! printf '%s\n' "$draft" | grep -q 'clean-machine' || fail 'draft does not wait for clean-machine'
! grep -v '^ *#' "$file" | grep -q 'continue-on-error' ||
  fail 'a failed job stops the release: continue-on-error'

! grep -v '^ *#' "$file" | grep -Eq 'uses:.*cache|^ *[a-z-]*cache[a-z-]*:' ||
  fail 'no cache'

has 'build needs check' "$(block 2 build)" '    needs: check'
has 'smoke needs build' "$(block 2 smoke)" '    needs: [check, build]'
has 'assets needs smoke' "$(block 2 assets)" '    needs: [check, smoke]'
has 'draft needs assets' "$draft" '    needs: [check, assets]'

matrix='        include:
          - target: x86_64-unknown-linux-gnu
            runner: ubuntu-24.04
          - target: aarch64-unknown-linux-gnu
            runner: ubuntu-24.04-arm'
for job in build smoke; do
  text=$(block 2 "$job")
  same "$job runs both targets on 24.04" "$(printf '%s\n' "$text" |
    awk 'match($0, /[^ ]/) <= 8 { inside = 0 } /^        include:/ { inside = 1 } inside')" "$matrix"
  has "$job runs on the matrix runner" "$text" '    runs-on: ${{ matrix.runner }}'
done
for job in check assets draft; do
  has "$job runs on 24.04" "$(block 2 "$job")" '    runs-on: ubuntu-24.04'
done

# Any step or key can write a release, so both lists are exact.
same 'no key but the reviewed ones' \
  "$(awk '!/^ *(#|$)/ && match($0, /[^ ]/) <= 5' "$file")" "$(cat <<'KEYS'
name: release
on:
  push:
    tags: ["v*"]
  workflow_dispatch:
    inputs:
  pull_request:
    paths:
permissions:
  contents: read
concurrency:
  group: ${{ github.workflow }}-${{ github.ref }}
  cancel-in-progress: false
jobs:
  check:
    runs-on: ubuntu-24.04
    timeout-minutes: 5
    outputs:
    steps:
  build:
    needs: check
    strategy:
    runs-on: ${{ matrix.runner }}
    timeout-minutes: 15
    steps:
  smoke:
    needs: [check, build]
    strategy:
    runs-on: ${{ matrix.runner }}
    timeout-minutes: 5
    steps:
  assets:
    needs: [check, smoke]
    runs-on: ubuntu-24.04
    timeout-minutes: 5
    steps:
  clean-machine:
    needs: [check, assets]
    if: github.event_name == 'workflow_dispatch' && inputs.baseline_run != ''
    runs-on: ubuntu-24.04-arm
    timeout-minutes: 30
    permissions:
    steps:
  draft:
    needs: [check, assets]
    if: github.event_name == 'push' && github.ref_type == 'tag'
    runs-on: ubuntu-24.04
    timeout-minutes: 10
    permissions:
    steps:
KEYS
)"
same 'no step but the reviewed ones' "$(awk '
  /^ *(#|$)/ { next }
  match($0, /[^ ]/) <= 5 { inside = /^    steps:/ }
  inside
' "$file")" "$(cat <<'STEPS'
    steps:
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1
        with:
          fetch-depth: 0
          persist-credentials: false
      - id: version
        env:
          REF_TYPE: ${{ github.ref_type }}
          TAG: ${{ github.ref_name }}
        run: |
          if [ "$REF_TYPE" = tag ]; then
            sh .github/scripts/release.sh check "$TAG" >>"$GITHUB_OUTPUT"
          else
            version=$(sed -n '/^\[workspace\.package\]/,/^\[/s/^version = "\(.*\)"/\1/p' Cargo.toml)
            echo "version=$version" >>"$GITHUB_OUTPUT"
          fi
          echo "commit=$(git rev-parse HEAD)" >>"$GITHUB_OUTPUT"
    steps:
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1
        with:
          persist-credentials: false
      - uses: taiki-e/install-action@501bf3595e5fdb7b77ce4ef5d2296dfecfe6602c
        with:
          tool: cargo-about@0.9.3
      - name: Install stable toolchain
        run: rustup toolchain install stable --profile minimal
      - env:
          TARGET: ${{ matrix.target }}
        run: sh .github/scripts/release.sh archive "$TARGET" dist
      - uses: actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9
        with:
          name: archive-${{ matrix.target }}
          path: dist/*.tar.gz
          if-no-files-found: error
          overwrite: true
    steps:
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1
        with:
          persist-credentials: false
      - uses: actions/download-artifact@9000827ccba6bdab643e8b6fd33ac0654aef8333
        with:
          name: archive-${{ matrix.target }}
          path: dist
      - env:
          TARGET: ${{ matrix.target }}
          VERSION: ${{ needs.check.outputs.version }}
          COMMIT: ${{ needs.check.outputs.commit }}
        run: sh .github/scripts/release.sh smoke "dist/airspace-$VERSION-$TARGET.tar.gz" "$VERSION" "$COMMIT"
    steps:
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1
        with:
          persist-credentials: false
      - uses: actions/download-artifact@9000827ccba6bdab643e8b6fd33ac0654aef8333
        with:
          pattern: archive-*
          path: archives
          merge-multiple: true
      - env:
          VERSION: ${{ needs.check.outputs.version }}
        run: sh .github/scripts/release.sh assets "$VERSION" archives release-assets
      - uses: actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9
        with:
          name: release-assets
          path: release-assets
          if-no-files-found: error
          overwrite: true
    steps:
      - env:
          BASELINE_RUN: ${{ inputs.baseline_run }}
        run: |
          case $BASELINE_RUN in
            *[!0-9]*)
              echo "baseline_run must be a run id, which is digits only" >&2
              exit 1
              ;;
          esac
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1
        with:
          persist-credentials: false
      - uses: actions/download-artifact@9000827ccba6bdab643e8b6fd33ac0654aef8333
        with:
          name: release-assets
          path: new
      - uses: actions/download-artifact@9000827ccba6bdab643e8b6fd33ac0654aef8333
        with:
          name: release-assets
          path: old
          run-id: ${{ inputs.baseline_run }}
          github-token: ${{ github.token }}
      - run: bash packaging/tests/clean-machine.sh docker.io/library/ubuntu:24.04 old new
    steps:
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1
        with:
          persist-credentials: false
      - uses: actions/download-artifact@9000827ccba6bdab643e8b6fd33ac0654aef8333
        with:
          name: release-assets
          path: release-assets
      - env:
          GH_TOKEN: ${{ github.token }}
          TAG: ${{ github.ref_name }}
          COMMIT: ${{ needs.check.outputs.commit }}
        run: sh .github/scripts/release.sh draft "$TAG" "$COMMIT" release-assets
STEPS
)"

injected=$(awk '
  /^ *(#|$)/ { next }
  { depth = match($0, /[^ ]/) - 1 }
  script && depth <= column { script = 0 }
  /^ *(- )?run:/ { script = 1; column = index($0, "run:") - 1 }
  script && index($0, "${{")
' "$file")
same 'event values reach scripts through env' "$injected" ''

has 'build archives its target' "$(block 2 build)" \
  '        run: sh .github/scripts/release.sh archive "$TARGET" dist'
smoke=$(block 2 smoke)
has 'smoke runs release.sh smoke' "$smoke" \
  '        run: sh .github/scripts/release.sh smoke "dist/airspace-$VERSION-$TARGET.tar.gz" "$VERSION" "$COMMIT"'
has 'smoke gets the version' "$smoke" '          VERSION: ${{ needs.check.outputs.version }}'
has 'smoke gets the commit' "$smoke" '          COMMIT: ${{ needs.check.outputs.commit }}'

assets=$(block 2 assets)
has 'assets takes both archives' "$assets" '          pattern: archive-*'
has 'assets takes both archives into one folder' "$assets" '          merge-multiple: true'
has 'assets runs release.sh assets' "$assets" \
  '        run: sh .github/scripts/release.sh assets "$VERSION" archives release-assets'
has 'the rehearsal result is the artifact release-assets' "$assets" '          name: release-assets'
has 'the artifact holds the assets folder' "$assets" '          path: release-assets'

has 'draft downloads release-assets' "$draft" '          name: release-assets'
has 'draft uploads what it downloaded' "$draft" \
  '        run: sh .github/scripts/release.sh draft "$TAG" "$COMMIT" release-assets'
has 'draft gets the tested commit' "$draft" '          COMMIT: ${{ needs.check.outputs.commit }}'
has 'draft passes the tag name' "$draft" '          TAG: ${{ github.ref_name }}'
has 'draft has a token for gh' "$draft" '          GH_TOKEN: ${{ github.token }}'

check=$(block 2 check)
has 'check sees all history, to know what is on main' "$check" '          fetch-depth: 0'
has 'check reads the ref type' "$check" '          REF_TYPE: ${{ github.ref_type }}'
has 'check reads the tag name' "$check" '          TAG: ${{ github.ref_name }}'
has 'check outputs the version' "$check" '      version: ${{ steps.version.outputs.version }}'
has 'check outputs the commit' "$check" '      commit: ${{ steps.version.outputs.commit }}'

printf '%s\n' "$check" |
  awk 'inside { print substr($0, 11) } /^        run: \|$/ { inside = 1 }' >"$tmp/step.sh"
repo=$tmp/repo
mkdir -p "$repo/.github/scripts"
printf '[other]\nversion = "9.9.9"\n[workspace.package]\nversion = "1.2.3"\n' >"$repo/Cargo.toml"
cat >"$repo/.github/scripts/release.sh" <<'STUB'
echo "$*" >>calls
[ "$*" = 'check v1.2.3' ] || exit 1
printf 'version=1.2.3\nprerelease=false\n'
STUB
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@example.invalid
export GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@example.invalid
git -C "$repo" init -q
git -C "$repo" commit -q --allow-empty -m one
head=$(git -C "$repo" rev-parse HEAD)

# Runs the check job's script as Actions does, and sets status, calls and output.
step() {
  : >"$repo/calls"
  : >"$tmp/output"
  status=0
  (cd "$repo" && REF_TYPE=$1 TAG=$2 GITHUB_OUTPUT=$tmp/output bash -e "$tmp/step.sh") \
    >"$tmp/log" 2>&1 || status=$?
  calls=$(cat "$repo/calls")
  output=$(grep -E '^(version|commit)=' "$tmp/output" || true)
}

step tag v1.2.3
same 'a tag run checks the tag' "$status/$calls" '0/check v1.2.3'
same 'a tag run outputs version and commit' "$output" "version=1.2.3
commit=$head"
step tag v2.0.0
[ "$status" -ne 0 ] || fail 'a refused tag fails the check job'
step branch main
same 'any other run does not check a tag' "$status/$calls" '0/'
same 'any other run outputs the workspace version and commit' "$output" "version=1.2.3
commit=$head"

printf '%s\n' "$clean" | awk 'inside && /^      - / { exit }
  inside { print substr($0, 11) }
  /^        run: \|$/ { inside = 1 }' >"$tmp/baseline.sh"

# baseline VALUE: the exit status of the clean-machine job's first script for that baseline_run.
baseline() {
  status=0
  BASELINE_RUN=$1 bash -e "$tmp/baseline.sh" >"$tmp/log" 2>&1 || status=$?
  printf '%s' "$status"
}

same 'clean-machine goes on with a run id' "$(baseline 17423086519)" 0
newline='
'
for value in abc 12a a12 -1 1.5 '1 2' '1;true' "12${newline}13"; do
  same "clean-machine refuses a baseline that is not a number: $value" "$(baseline "$value")" 1
done

[ "$#" -eq 0 ] || exit "$failed"

# broken NAME FAILURE PROGRAM: the awk program's copy of release.yml must be refused for FAILURE.
broken() {
  copy=$(mktemp -d "$tmp/broken.XXXXXX")
  awk '/^  [a-z-]+:$/ { job = substr($1, 1, length($1) - 1) }'"$3" \
    "$file" >"$copy/release.yml"
  if cmp -s "$file" "$copy/release.yml"; then
    fail "broken copy '$1' changes nothing"
    return
  fi
  status=0
  said=$(sh "$self" "$copy") || status=$?
  if [ "$status" -ne 1 ] || ! printf '%s\n' "$said" | grep -qF -e "FAIL $2"; then
    fail "broken copy '$1' is not refused for: $2"
    printf 'exit %s\n%s\n' "$status" "$said"
  fi
}

broken 'write by default' 'only draft has contents write: the default' \
  '/^  contents: read$/ { sub(/read/, "write") } { print }'
broken 'write on build' 'only draft has contents write: build' \
  '{ print } /^  build:$/ { print "    permissions:\n      contents: write" }'
broken 'draft without write' 'only draft has contents write: draft' \
  '/^      contents: write$/ { sub(/write/, "read") } { print }'
broken 'a step that publishes' 'the workflow never publishes' \
  '{ print } job == "draft" && /release.sh draft/ { print "      - run: gh release edit \"$TAG\" --draft=false" }'
broken 'a step that releases without the script' 'no step but the reviewed ones' \
  '{ print } job == "draft" && /release.sh draft/ { print "      - run: gh release create \"$TAG\" release-assets/*" }'
broken 'a second command in a reviewed step' 'no step but the reviewed ones' \
  '/release.sh draft/ { $0 = $0 " && gh release create \"$TAG\"" } { print }'
broken 'an action that releases' 'no step but the reviewed ones' \
  '{ print } job == "draft" && /release.sh draft/ { print "      - uses: softprops/action-gh-release@x" }'
broken 'a shell of its own for every step' 'no key but the reviewed ones' \
  '{ print } /^  draft:$/ { print "    defaults:\n      run:\n        shell: gh release create {0}" }'
broken 'a job under a quoted name' 'no key but the reviewed ones' \
  '{ print } END { print "  \"publish\":\n    uses: ./.github/workflows/publish.yml" }'
broken 'clean machine without a baseline' \
  'clean-machine runs only when started by hand with a baseline' \
  'job == "clean-machine" && /^    if:/ { sub(/ && inputs.*/, "") } { print }'
broken 'clean machine that may write' 'clean-machine has no write permission' \
  'job == "clean-machine" && /actions: read/ { sub(/read/, "write") } { print }'
broken 'clean machine on x86' 'clean-machine runs on the ARM runner' \
  'job == "clean-machine" { sub(/ubuntu-24.04-arm/, "ubuntu-24.04") } { print }'
broken 'draft after the clean machine' 'draft does not wait for clean-machine' \
  'job == "draft" && /needs:/ { sub(/assets/, "assets, clean-machine") } { print }'
broken 'a baseline that is not refused' 'clean-machine refuses a baseline that is not a number' \
  'job == "clean-machine" { sub(/exit 1/, "exit 0") } { print }'
broken 'no guard' 'draft has exactly the tag push guard' \
  '!/^    if:/ { print }'
broken 'guard that lets a manual run on a tag make a draft' 'draft has exactly the tag push guard' \
  '/^    if:/ { $0 = "    if: github.ref_type == \047tag\047" } { print }'
broken 'guard that ignores failures' 'draft has exactly the tag push guard' \
  '/^    if:/ { sub(/if: /, "if: always() \\&\\& ") } { print }'
broken 'smoke that may fail' 'a failed job stops the release' \
  '{ print } /^  smoke:$/ { print "    continue-on-error: true" }'
broken 'rust cache' 'no cache' \
  '{ print } job == "build" && /^    steps:$/ { print "      - uses: Swatinem/rust-cache@x" }'
broken 'draft without assets' 'draft needs assets' \
  'job == "draft" && /needs:/ { sub(/assets/, "smoke") } { print }'
broken 'draft of whatever is checked out' 'draft gets the tested commit' \
  'job == "draft" && /COMMIT:/ { sub(/needs.check.outputs.commit/, "github.sha") } { print }'
broken 'assets without smoke' 'assets needs smoke' \
  'job == "assets" && /needs:/ { sub(/smoke/, "build") } { print }'
broken 'smoke without build' 'smoke needs build' \
  'job == "smoke" && /needs:/ { sub(/, build/, "") } { print }'
broken 'build without check' 'build needs check' \
  '!(job == "build" && /needs:/) { print }'
broken 'old arm runner' 'build runs both targets on 24.04' \
  'job == "build" { sub(/ubuntu-24.04-arm/, "ubuntu-22.04-arm") } { print }'
broken 'moving x86 runner' 'smoke runs both targets on 24.04' \
  'job == "smoke" && /runner: ubuntu-24.04$/ { sub(/ubuntu-24.04/, "ubuntu-latest") } { print }'
broken 'shallow check' 'check sees all history' \
  '!/fetch-depth/ { print }'
broken 'swallowed refusal' 'a refused tag fails the check job' \
  '/release.sh check/ { $0 = $0 " || true" } { print }'
broken 'expression in a script' 'event values reach scripts through env' \
  '/release.sh draft/ { sub(/"\$TAG"/, "${{ github.ref_name }}") } { print }'

exit "$failed"
