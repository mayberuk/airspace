#!/usr/bin/env bash
set -euo pipefail

usage() {
  echo "usage: bundle.sh [--allow-dirty] OUT" >&2
}

allow_dirty=0
out=
for arg in "$@"; do
  case "$arg" in
    --allow-dirty) allow_dirty=1 ;;
    -h | --help)
      usage
      exit 0
      ;;
    -*)
      echo "bundle.sh: unknown argument '$arg'" >&2
      usage
      exit 64
      ;;
    *)
      if [ -n "$out" ]; then
        usage
        exit 64
      fi
      out=$arg
      ;;
  esac
done
if [ -z "$out" ]; then
  usage
  exit 64
fi

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)

commit=$(git -C "$root" rev-parse HEAD)
changes=$(git -C "$root" status --porcelain)
if [ -n "$changes" ]; then
  if [ "$allow_dirty" -ne 1 ]; then
    echo "bundle.sh: the tree has uncommitted changes; commit them, or pass --allow-dirty" >&2
    exit 1
  fi
  commit=$commit-dirty
fi
# An import refuses a bundle that holds anything it does not list.
if [ -e "$out" ] && [ -n "$(ls -A -- "$out")" ]; then
  echo "bundle.sh: $out is not empty" >&2
  exit 1
fi

target=${CARGO_TARGET_DIR:-}
if [ -z "$target" ]; then
  # A package or the workspace may hold a target_directory in its own metadata, so only the outermost
  # object counts. No jq, because installing must not need it.
  # printf decodes the JSON escapes that remain. \u005c keeps an escaped backslash from joining the
  # character after it.
  target=$(cargo metadata --format-version 1 --no-deps --manifest-path "$root/Cargo.toml" |
    grep -oE '"([^"\]|\\.)*"|[][{}]' |
    awk '
      /^[[{]$/ { depth++ }
      /^[]}]$/ { depth-- }
      /^"/ && depth == 1 && last == "\"target_directory\"" { print substr($0, 2, length($0) - 2) }
      { last = $0 }
    ' | sed -E 's/\\\\/\\u005c/g; s/\\(["/])/\1/g') || true
  printf -v target %b "$target"
  if [ -z "$target" ]; then
    echo "bundle.sh: cargo did not name its target folder" >&2
    exit 1
  fi
fi
release=$target/release

AIRSPACE_BUILD_COMMIT=$commit cargo build --release --locked \
  --manifest-path "$root/Cargo.toml" -p aspc -p airspaced

install -D -m 0755 "$release/aspc" "$out/bin/aspc"
install -D -m 0755 "$release/airspaced" "$out/bin/airspaced"
install -D -m 0644 "$root/packaging/airspace.service" "$out/units/airspace.service"
install -D -m 0644 "$root/packaging/airspace-jobs.service" "$out/units/airspace-jobs.service"
install -m 0755 "$root/packaging/install.sh" "$out/install.sh"
install -m 0755 "$root/packaging/uninstall.sh" "$out/uninstall.sh"

version=$("$out/bin/aspc" --version)
files=
for name in bin/aspc bin/airspaced units/airspace.service units/airspace-jobs.service \
  install.sh uninstall.sh; do
  sum=$(sha256sum <"$out/$name")
  files+=${files:+,}"\"$name\":\"${sum%% *}\""
done
printf '{"format":1,"commit":"%s","version":"%s","files":{%s},"restart_safe":true,"state_epoch":1,"shim_proto":1,"inputs_format":1}\n' \
  "$commit" "${version##* }" "$files" >"$out/MANIFEST.json"
