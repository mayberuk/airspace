#!/bin/sh
# Usage: sh site/check-commands.sh ASPC [--released]. Exit codes match check.sh.
here=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd) || exit 2
exec python3 -B "$here/tools/check_commands.py" "$@"
