#!/usr/bin/env bash

fail() {
    printf 'make-bootstrap.sh: %s\n' "$1" >&2
    exit "${2:-1}"
}

[[ $# -eq 3 ]] || fail 'usage: make-bootstrap.sh VERSION SHA256SUMS OUT_FILE' 64
version=$1
sums=$2
out=$3
export LC_ALL=C

[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[a-zA-Z0-9.-]+)?$ ]] ||
    fail 'VERSION must be N.N.N with an optional -suffix of letters, digits, dots and hyphens'
[[ -f $sums && -r $sums ]] || fail 'could not read SHA256SUMS'

intel=airspace-$version-x86_64-unknown-linux-gnu.tar.gz
arm=airspace-$version-aarch64-unknown-linux-gnu.tar.gz
sha256_x86_64=
sha256_aarch64=
sum_line='^([0-9a-f]{64}) [ *](.+)$'
if IFS= read -r -d '' records 2>/dev/null <"$sums"; then
    fail 'SHA256SUMS contains a NUL byte'
fi
while IFS= read -r line; do
    [[ $line =~ $sum_line ]] || fail 'SHA256SUMS has a malformed line'
    hash=${BASH_REMATCH[1]}
    case ${BASH_REMATCH[2]} in
        "$intel")
            [[ -z $sha256_x86_64 ]] || fail "SHA256SUMS repeats $intel"
            sha256_x86_64=$hash ;;
        "$arm")
            [[ -z $sha256_aarch64 ]] || fail "SHA256SUMS repeats $arm"
            sha256_aarch64=$hash ;;
        *) fail 'SHA256SUMS names an unexpected file' ;;
    esac
done <<< "${records%$'\n'}"
[[ -n $sha256_x86_64 ]] || fail "SHA256SUMS is missing $intel"
[[ -n $sha256_aarch64 ]] || fail "SHA256SUMS is missing $arm"

template=${BASH_SOURCE[0]%/*}/bootstrap.sh
if [[ ${BASH_SOURCE[0]} != */* ]]; then template=bootstrap.sh; fi
temp=$(mktemp -- "$out.XXXXXX" 2>/dev/null) || fail 'could not create a temporary output file'
trap 'rm -f -- "$temp" 2>/dev/null' EXIT
trap 'fail "interrupted"' HUP INT TERM

# Even a one-byte truncation must leave the final invocation incomplete.
sed -z -e 's/\n$//' -e "s/@VERSION@/$version/g" \
    -e "s/@SHA256_X86_64@/$sha256_x86_64/g" \
    -e "s/@SHA256_AARCH64@/$sha256_aarch64/g" "$template" 2>/dev/null >"$temp" ||
    fail 'could not fill the bootstrap template'
grep -Eq '@[A-Z0-9_]+@' "$temp" 2>/dev/null
case $? in
    0) fail 'a placeholder remains in the generated script' ;;
    1) ;;
    *) fail 'could not check the generated script for placeholders' ;;
esac
sh -n "$temp" 2>/dev/null || fail 'the generated script has invalid shell syntax'
mv -fT -- "$temp" "$out" 2>/dev/null || fail 'could not rename the generated script'
