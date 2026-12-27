#!/bin/sh
# Usage: sh site/build.sh OUT_DIR
set -eu

if [ "$#" -ne 1 ] || [ -z "$1" ]; then
    echo "usage: sh site/build.sh OUT_DIR" >&2
    exit 2
fi

site=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P)
repo=$(dirname -- "$site")
out=$(realpath -m -- "$1")

# Zola's --force deletes the output folder, so every refusal has to come before it runs.
case "$repo/" in
    "${out%/}/"*)
        echo "site: OUT_DIR is the repository root or above it: $1" >&2
        exit 2
        ;;
esac
if [ -e "$out" ] && [ ! -d "$out" ]; then
    echo "site: OUT_DIR is not a folder: $1" >&2
    exit 2
fi
if [ -d "$out" ] && [ ! -f "$out/.airspace-site" ] && [ -n "$(ls -A -- "$out")" ]; then
    echo "site: OUT_DIR is not empty and was not built by this script: $1" >&2
    exit 2
fi

url=${AIRSPACE_SITE_URL:-$(python3 -I -B -c \
    'import sys, tomllib; print(tomllib.load(open(sys.argv[1], "rb"))["base_url"])' \
    "$site/zola.toml")}
url=${url%/}/

zola=$(sh "$site/tools/zola.sh")

stage=$(mktemp -d)
mark=
# Set for a failed build too: an output folder without the marker is refused by the next run.
# The marker is removed first because writing through a link would truncate a file outside OUT_DIR.
trap '[ -z "$mark" ] || [ ! -d "$out" ] || { rm -f -- "$out/.airspace-site"; : >"$out/.airspace-site"; }; rm -rf "$stage"' EXIT
trap 'exit 1' HUP INT TERM

python3 -B "$site/tools/stage.py" --site "$site" --repo "$repo" --out "$stage" --base-url "$url"
mark=1
"$zola" --root "$stage" build --base-url "$url" --output-dir "$out" --force || exit 1
python3 -B "$site/tools/finish.py" --stage "$stage" --out "$out"
