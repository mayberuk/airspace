#!/bin/sh
# Prints the path of a Zola binary of the pinned version, downloading it on first use.
set -eu

version=0.23.6

if [ -n "${ZOLA:-}" ]; then
    found=$("$ZOLA" --version 2>/dev/null) || found=
    if [ "$found" != "zola $version" ]; then
        echo "site: ZOLA is not a $version binary: $ZOLA" >&2
        exit 2
    fi
    printf '%s\n' "$ZOLA"
    exit 0
fi

system=$(uname -s)
machine=$(uname -m)
case "$system $machine" in
    'Linux x86_64') digest=8f5132b3522412d04e395e0b25f6d68613ad272a873e54a2b3ebf664873024a4 ;;
    'Linux aarch64') digest=266448fffbf7c7004ca399d0e76dd699541771096d8a42aede98cebe2a029d02 ;;
    *)
        echo "site: no pinned Zola for $system $machine; set ZOLA to a $version binary" >&2
        exit 2
        ;;
esac

# Outside site/, because the comment check reads every file there, downloaded code included.
root=$(CDPATH='' cd -- "$(dirname -- "$0")/../.." && pwd -P)
cache=${AIRSPACE_SITE_CACHE:-$root/target/site-cache}
binary=$cache/zola-$version/zola

if [ ! -x "$binary" ]; then
    archive=zola-v$version-$machine-unknown-linux-gnu.tar.gz
    # The override exists for the tests; the digest above still applies to what it names.
    url=${AIRSPACE_SITE_ZOLA_URL:-https://github.com/getzola/zola/releases/download/v$version/$archive}
    work=$(mktemp -d)
    trap 'rm -rf "$work"' EXIT
    trap 'exit 1' HUP INT TERM
    curl -fsSL -o "$work/$archive" "$url" || {
        echo "site: cannot download $url" >&2
        exit 1
    }
    actual=$(sha256sum "$work/$archive")
    if [ "${actual%% *}" != "$digest" ]; then
        echo "site: checksum mismatch for $archive" >&2
        exit 1
    fi
    tar -xzf "$work/$archive" -C "$work" zola
    mkdir -p "$cache/zola-$version"
    # Renamed into place so that a concurrent build never runs a half-copied binary.
    mv "$work/zola" "$binary.$$"
    mv "$binary.$$" "$binary"
fi

printf '%s\n' "$binary"
