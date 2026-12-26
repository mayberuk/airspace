#!/bin/sh
# usage: with-tool.sh actionlint|gitleaks [ARGS...]
# Runs a pinned release binary, fetching and checking it on first use.
set -eu

if [ $# -eq 0 ]; then
    echo "with-tool: usage: with-tool.sh actionlint|gitleaks [ARGS...]" >&2
    exit 64
fi
name=$1
shift

case $name in
    actionlint)
        version=1.7.12
        releases=https://github.com/rhysd/actionlint/releases/download
        ;;
    gitleaks)
        version=8.30.1
        releases=https://github.com/gitleaks/gitleaks/releases/download
        ;;
    *)
        echo "with-tool: unknown tool $name" >&2
        exit 64
        ;;
esac

machine=$(uname -m)
case $name/$machine in
    actionlint/x86_64)
        file=actionlint_${version}_linux_amd64.tar.gz
        pin=8aca8db96f1b94770f1b0d72b6dddcb1ebb8123cb3712530b08cc387b349a3d8
        ;;
    actionlint/aarch64)
        file=actionlint_${version}_linux_arm64.tar.gz
        pin=325e971b6ba9bfa504672e29be93c24981eeb1c07576d730e9f7c8805afff0c6
        ;;
    gitleaks/x86_64)
        file=gitleaks_${version}_linux_x64.tar.gz
        pin=551f6fc83ea457d62a0d98237cbad105af8d557003051f41f3e7ca7b3f2470eb
        ;;
    gitleaks/aarch64)
        file=gitleaks_${version}_linux_arm64.tar.gz
        pin=e4a487ee7ccd7d3a7f7ec08657610aa3606637dab924210b3aee62570fb4b080
        ;;
    *)
        echo "with-tool: no $name build for $machine" >&2
        exit 1
        ;;
esac

cache=${XDG_CACHE_HOME:-$HOME/.cache}/airspace-tools/$name-$version
if [ ! -x "$cache/$name" ]; then
    work=$(mktemp -d)
    partial=
    cleanup() {
        rm -f "$work/$file" "$work/$name" ${partial:+"$partial"}
        rmdir "$work"
    }
    trap cleanup EXIT

    url=$releases/v$version/$file
    if ! curl --proto =https --tlsv1.2 -fsSL -o "$work/$file" "$url"; then
        echo "with-tool: cannot download $url" >&2
        exit 1
    fi
    sum=$(sha256sum "$work/$file")
    if [ "${sum%% *}" != "$pin" ]; then
        echo "with-tool: checksum mismatch for $file" >&2
        exit 1
    fi
    tar -xzf "$work/$file" -C "$work" "$name"

    # The temporary folder may be on another filesystem, where mv copies instead of renaming.
    mkdir -p "$cache"
    partial=$(mktemp "$cache/.$name.XXXXXX")
    cp "$work/$name" "$partial"
    chmod 755 "$partial"
    mv "$partial" "$cache/$name"
    partial=

    cleanup
    trap - EXIT
fi
exec "$cache/$name" "$@"
