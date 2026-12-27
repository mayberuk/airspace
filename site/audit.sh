#!/bin/sh
# Measure a locally addressed build in Chrome: sh site/audit.sh OUT_DIR [ROUTE...]
set -eu

die() {
  printf '%s\n' "$1" >&2
  exit 2
}

[ "$#" -ge 1 ] || die 'usage: sh site/audit.sh OUT_DIR [ROUTE...]'
[ -f "$1/index.html" ] || die "audit: $1 is not a built site: it has no index.html"
out=$(CDPATH='' cd -- "$1" && pwd)
shift
site=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)

address=$(python3 -I - "$out/index.html" <<'PY'
import sys
from html.parser import HTMLParser
from urllib.parse import urlsplit


class Canonical(HTMLParser):
    href = ""

    def handle_starttag(self, tag, attrs):
        found = dict(attrs)
        if tag == "link" and found.get("rel") == "canonical":
            self.href = found.get("href") or ""


page = Canonical()
with open(sys.argv[1], encoding="utf-8") as home:
    page.feed(home.read())
url = urlsplit(page.href)
if url.scheme != "http" or url.hostname != "127.0.0.1" or not url.port:
    sys.exit(1)
print(url.port, url.path.rstrip("/") + "/")
PY
) || die 'audit: build with AIRSPACE_SITE_URL=http://127.0.0.1:PORT/airspace/ first'
port=${address%% *}
prefix=${address#* }

chrome=
if [ -n "${CHROME_PATH:-}" ]; then
  chrome=$(command -v "$CHROME_PATH") || chrome=
else
  for name in google-chrome-stable google-chrome chromium chromium-browser; do
    chrome=$(command -v "$name") && break
  done
fi
[ -n "$chrome" ] || die 'audit: Chrome not found; set CHROME_PATH to a Chrome or Chromium binary'

{ command -v node && command -v npm; } >/dev/null || die 'audit: node and npm are needed'

cache=${AIRSPACE_SITE_CACHE:-$site/../target/site-cache}
mkdir -p "$cache"
cache=$(CDPATH='' cd -- "$cache" && pwd)
packages=$cache/audit-$(sha256sum "$site/tools/audit/package-lock.json" | cut -c1-16)
if [ ! -d "$packages" ]; then
  fresh=$(mktemp -d "$cache/audit.XXXXXX")
  trap 'rm -rf "$fresh"' EXIT
  trap 'exit 130' INT TERM
  cp "$site/tools/audit/package.json" "$site/tools/audit/package-lock.json" "$fresh/"
  (cd "$fresh" && npm ci --ignore-scripts --no-audit --no-fund >&2) || die 'audit: npm ci failed'
  # A run that finished first leaves a full folder here, which mv -T refuses to replace.
  mv -T "$fresh" "$packages" 2>/dev/null || [ -d "$packages" ] || die "audit: cannot create $packages"
  rm -rf "$fresh"
  trap - EXIT INT TERM
fi
cp "$site/tools/audit/audit.mjs" "$packages/audit.mjs"

exec node "$packages/audit.mjs" "$chrome" "$site/tools/serve.py" "$out" "$port" "$prefix" "$@"
