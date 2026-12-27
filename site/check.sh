#!/bin/sh
# Usage: sh site/check.sh OUT_DIR. Exit 0 clean, 1 problems, 2 wrong usage or a missing tool.
set -u

here=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd) || exit 2

if [ "$#" -ne 1 ]; then
    echo "usage: check.sh OUT_DIR" >&2
    exit 2
fi
if ! command -v npm >/dev/null 2>&1 || ! node -e '
    const [major, minor] = process.versions.node.split(".").map(Number);
    process.exit(major > 22 || (major === 22 && minor >= 22) ? 0 : 1);
' >/dev/null 2>&1; then
    echo "check: needs node 22.22 or later and npm" >&2
    exit 2
fi
if [ ! -f "$1/index.html" ]; then
    echo "check: no built site at $1" >&2
    exit 2
fi
out=$(CDPATH='' cd -- "$1" && pwd) || exit 2

status=0
worst() {
    if [ "$1" -gt "$status" ]; then
        status=$1
    fi
}

# The unit tests run this script, so the variable stops them from starting the tests again.
if [ -z "${AIRSPACE_SITE_SKIP_UNIT:-}" ]; then
    (cd "$here" && AIRSPACE_SITE_SKIP_UNIT=1 python3 -B -m unittest discover -s tests) || worst 1
fi

python3 -B "$here/tools/check_site.py" "$out" || worst $?

validator=$here/tools/htmlvalidate
cache=${AIRSPACE_SITE_CACHE:-$here/../target/site-cache}
mkdir -p "$cache" && cache=$(CDPATH='' cd -- "$cache" && pwd) || exit 2
key=$(sha256sum "$validator/package-lock.json") || exit 2
installed=$cache/htmlvalidate-${key%% *}

if [ ! -x "$installed/node_modules/.bin/html-validate" ]; then
    staging=$(mktemp -d "$cache/install.XXXXXX") || exit 2
    if cp "$validator/package.json" "$validator/package-lock.json" "$staging" &&
        (cd "$staging" && npm ci --ignore-scripts --no-audit --no-fund >&2); then
        # Losing the rename to a concurrent run is fine: its install is the same lockfile.
        mv -T "$staging" "$installed" 2>/dev/null || rm -rf "$staging"
    else
        rm -rf "$staging"
    fi
fi

if [ -x "$installed/node_modules/.bin/html-validate" ]; then
    (cd "$out" && "$installed/node_modules/.bin/html-validate" \
        --config "$validator/htmlvalidate.json" --ext html .) || worst 1
else
    echo "check: cannot install html-validate" >&2
    worst 2
fi

exit "$status"
