#!/bin/sh
# Build a preview and serve it in the foreground: sh site/serve.sh PORT
set -eu

usage() {
  echo 'usage: sh site/serve.sh PORT' >&2
  exit 2
}

[ "$#" -eq 1 ] || usage
case $1 in
  '' | *[!0-9]*) usage ;;
esac
# Port 0 is refused because the built pages have to name the port before the server picks one.
[ "$1" -ge 1 ] && [ "$1" -le 65535 ] || usage

site=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
out=$(mktemp -d)
AIRSPACE_SITE_URL="http://127.0.0.1:$1/airspace/" sh "$site/build.sh" "$out"
exec python3 -B "$site/tools/serve.py" "$out" --port "$1" --prefix /airspace/
