#!/bin/sh
# Picks the CI job groups a change needs.
set -eu

rust=false
packaging=false
docs=false
plugin=false
site=false

note() {
  printf 'changes: %s\n' "$1" >&2
}

everything() {
  rust=true
  packaging=true
  plugin=true
  site=true
}

widened=false
everything_because() {
  everything
  widened=true
  note "everything, because $1"
}

# First match wins. In a case pattern `*` also matches `/`.
select_path() {
  case $1 in
    crates/*/AGENTS.md | crates/*/CLAUDE.md)
      docs=true ;;
    crates/airspace-web/assets/fonts/*)
      rust=true packaging=true site=true ;;
    crates/* | Cargo.toml | Cargo.lock | rust-toolchain.toml | rustfmt.toml)
      rust=true packaging=true site=true ;;
    # The site copies these fonts and icons.
    packaging/icons/*.svg | packaging/icons/*.png)
      rust=true packaging=true site=true ;;
    # The web crate embeds the icons, and aspc's import test reads the packaging files.
    packaging/*)
      rust=true packaging=true ;;
    # docs-check reads a skill file.
    plugin/*)
      plugin=true docs=true ;;
    .claude-plugin/*)
      plugin=true ;;
    site/*)
      site=true ;;
    docs/* | README.md)
      docs=true site=true ;;
    # docs-check reads the crate table.
    AGENTS.md)
      docs=true ;;
    # The site job compares this copy with the one it builds.
    llms.txt)
      site=true ;;
    CLAUDE.md | DESIGN.md | PRODUCT.md | CHANGELOG.md | CONTRIBUTING.md | \
      SECURITY.md | CODE_OF_CONDUCT.md | LICENSE | NOTICE) ;;
    # The jobs that always run cover these.
    tests/identity/* | .github/ISSUE_TEMPLATE/* | .github/PULL_REQUEST_TEMPLATE.md | \
      .github/CODEOWNERS | .github/rulesets/* | .github/scripts/apply-settings.sh) ;;
    *)
      everything_because "$1 has no rule" ;;
  esac
}

# A narrower choice is safe only against the default branch: retargeting a pull request
# must not carry over a verdict computed for another base.
select_groups() {
  if [ "${EVENT_NAME-}" != pull_request ] || [ "${BASE_REF-}" != "${DEFAULT_BRANCH-}" ]; then
    everything_because 'this is not a pull request against the default branch'
    return
  fi
  if ! merge_base=$(git merge-base "${BASE_SHA-}" "${HEAD_SHA-}"); then
    everything_because 'no merge base was found'
    return
  fi
  # Without --no-renames a rename out of a directory would hide the old path. Quoting stays
  # on so that an odd name matches no rule.
  if ! paths=$(git -c core.quotePath=true diff --name-only --no-renames "$merge_base" "${HEAD_SHA-}"); then
    everything_because 'git diff failed'
    return
  fi
  if [ -z "$paths" ]; then
    everything_because 'the diff is empty'
    return
  fi
  while IFS= read -r path; do
    select_path "$path"
  done <<EOF
$paths
EOF
  [ "$widened" = true ] || note 'chosen from the changed paths'
}

select_groups

# packaging-test already runs the document check.
if [ "$packaging" = true ]; then
  docs=false
fi

root=$(git rev-parse --show-toplevel) || root=.
# Not the build script: deleting it while the site remains must fail the site job, not skip it.
if [ ! -d "$root/site" ]; then
  site=false
fi

# True when every job of the group is among those that passed.
covered() {
  members=$(printf '%s\n' "$table" | awk -v group="$1" '$2 == group { print $1 }')
  [ -n "$members" ] || return 1
  for job in $members; do
    printf '%s\n' "$passed" | grep -qxF -- "$job" || return 1
  done
}

if [ "${EVENT_NAME-}" = push ] && [ "${REF_NAME-}" = "${DEFAULT_BRANCH-}" ]; then
  scripts=$(dirname "$0")
  passed=$(sh "$scripts/tested-tree.sh" passed) || passed=''
  table=$(sh "$scripts/ci-ok.sh" --jobs) || table=''
  ! covered rust || rust=false
  ! covered packaging || packaging=false
  ! covered docs || docs=false
  ! covered plugin || plugin=false
  ! covered site || site=false
fi

contribution=false
# A deleted fork leaves HEAD_REPO empty, which also differs from REPO.
if [ "${EVENT_NAME-}" = pull_request ] && [ "${HEAD_REPO-}" != "${REPO-}" ]; then
  contribution=true
fi

printf '%s=%s\n' rust "$rust" packaging "$packaging" docs "$docs" \
  plugin "$plugin" site "$site" contribution "$contribution"
