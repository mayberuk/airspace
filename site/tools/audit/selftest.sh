#!/bin/sh
# Starts Chrome, so it stays out of site/tests, which CI runs.
set -eu

audit=$(CDPATH='' cd -- "$(dirname -- "$0")/../.." && pwd)/audit.sh
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
trap 'exit 130' INT TERM
port=$(python3 -I -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')
base=http://127.0.0.1:$port/airspace/
log=$work/log

# page FILE URL CSS BODY
page() {
  cat >"$1" <<HTML
<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>airspace audit self-test</title>
<meta name="description" content="A page the audit measures to test itself.">
<link rel="canonical" href="$2">
<link rel="icon" href="data:,">
<style>
:root { color-scheme: light dark }
body { margin: 0; padding: 16px; background: #fff; color: #111; font: 16px/1.5 sans-serif }
a { color: #0b57d0 }
@media (prefers-color-scheme: dark) { body { background: #111; color: #eee } a { color: #9cc3ff } }
$3
</style>
</head>
<body>
<main>
$4
</main>
</body>
</html>
HTML
}

# site FOLDER HOME_CSS HOME_BODY START_CSS START_BODY
site() {
  mkdir -p "$1/get-started"
  page "$1/index.html" "$base" "$2" "<h1>Home</h1>
<p><a href=\"/airspace/get-started/\">Get started with airspace</a></p>
<script>
const button = document.createElement('button');
button.textContent = 'Copy';
button.dataset.enhanced = '';
document.querySelector('main').append(button);
</script>
$3"
  page "$1/get-started/index.html" "${base}get-started/" "$4" "<h1>Get started</h1>
<p><a href=\"/airspace/\">Back to the airspace home page</a></p>
$5"
  cp "$1/index.html" "$1/404.html"
  printf '<urlset><url><loc>%s</loc></url><url><loc>%sget-started/</loc></url></urlset>\n' "$base" "$base" >"$1/sitemap.xml"
}

failed() {
  cat "$log" >&2
  printf 'selftest: %s\n' "$1" >&2
  exit 1
}

# expect STATUS ARGUMENT...
expect() {
  wanted=$1
  shift
  status=0
  sh "$audit" "$@" >"$log" 2>&1 || status=$?
  [ "$status" -eq "$wanted" ] || failed "exit $status, expected $wanted, from: audit.sh $*"
}

says() {
  grep -q -- "$1" "$log" || failed "no line matching: $1"
}

silent() {
  ! grep -q -- "$1" "$log" || failed "unwanted line matching: $1"
}

site "$work/public" '' '' '' ''
page "$work/public/index.html" https://example.org/airspace/ '' '<h1>Home</h1>'
expect 2 "$work/public"
says '^audit: build with AIRSPACE_SITE_URL=http://127.0.0.1:PORT/airspace/ first$'

# The animation runs only where motion is allowed, so it fails unless the preference is emulated.
site "$work/clean" '@media (prefers-reduced-motion: no-preference) {
@keyframes pulse { to { opacity: 0.8 } }
[id=pulse] { animation: pulse 1s infinite } }' '<p id="pulse">Waiting</p>' '' ''
CHROME_PATH=$work/no-chrome
export CHROME_PATH
expect 2 "$work/clean"
says 'set CHROME_PATH'
unset CHROME_PATH

expect 0 "$work/clean"
says '^page .*phone perf.*laptop perf'
for route in /airspace/ /airspace/get-started/; do
  says "^$route  *[0-9][0-9]"
done
says '^screenshots: '
shots=$(sed -n 's/^screenshots: //p' "$log")
count=$(find "$shots" -name '*.png' | wc -l)
[ "$count" -eq 16 ] || failed "$count screenshots, expected 16"

# The long line is unwrapped only on wide screens, so it can overflow nothing but enlarged text.
site "$work/broken" \
  '@media (prefers-color-scheme: dark) { [id=faint] { color: rgb(51 51 51) } }
@media (min-width: 1000px) { [id=long] { white-space: nowrap; font-size: 40px } }' \
  '<p id="faint">Readable only in the light scheme.</p>
<p id="long">Run agent builds in the measured idle capacity</p>
<script>
if (innerWidth >= 1000) {
  const picture = document.createElement("img");
  picture.src = "data:image/gif;base64,R0lGODlhAQABAIAAAP///wAAACH5BAEAAAAALAAAAAABAAEAAAICRAEAOw==";
  picture.width = picture.height = 10;
  document.querySelector("main").append(picture);
}
</script>' \
  '[id=wide] { width: 500px; height: 8px; background: gray }
@media (prefers-color-scheme: light) { [id=pale] { color: rgb(204 204 204) } }
@keyframes pulse { to { opacity: 0.8 } }
[id=pulse] { animation: pulse 1s infinite }' \
  "<div id=\"wide\"></div>
<p id=\"pale\">Readable only in the dark scheme.</p>
<p id=\"pulse\">Waiting</p>
<img src=\"http://localhost:$port/airspace/missing.png\" alt=\"A missing picture\">
<script>
document.querySelector('main').append('Only with scripts');
console.error('planted console error');
</script>"
expect 1 "$work/broken" / get-started/ /airspace/nope/
says '^audit: /airspace/: dark scheme: low contrast on .*faint'
silent 'light scheme: low contrast on .*faint'
says '^audit: /airspace/get-started/: light scheme: low contrast on .*pale'
says '^audit: /airspace/: laptop accessibility [0-9]* (needs 95)'
silent '^audit: /airspace/: phone accessibility'
says '^audit: /airspace/get-started/: scrolls sideways at 390 pixels, at div#wide'
silent 'sideways at 768'
says '^audit: /airspace/: scrolls sideways at 1280 pixels with 200 percent text, at p#long'
says '^audit: /airspace/get-started/: animation runs under reduced motion: pulse on p#pulse'
says '^audit: /airspace/get-started/: text of main differs with JavaScript off'
silent '^audit: /airspace/: text of main differs'
says '^audit: /airspace/get-started/: console error: planted console error'
says '^audit: /airspace/get-started/: request to another host: http://localhost:'
says '^audit: /airspace/get-started/: failed request: .*missing.png'
says '^audit: /airspace/nope/: answered 404'
silent 'nope/: failed request'

echo 'selftest: passed'
