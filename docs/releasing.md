# Releasing

Pushing a `v*` tag runs `.github/workflows/release.yml`. It checks the tag, builds the `x86_64` and
`aarch64` Linux archives, smoke-tests each on a fresh runner, and publishes them with `SHA256SUMS`.
Before it publishes, it checks the uploaded files and that the tag still names the tested commit.
A release needs glibc 2.39 or later and systemd 254 or later.

## Before the first release

- Turn on immutable releases, which locks a published release's tag and assets, and protect
  `v*` tags so that only an admin creates one and nobody moves or deletes one. This needs `gh`
  signed in as a repository admin:

  ```sh
  sh .github/scripts/apply-settings.sh --apply immutable
  sh .github/scripts/apply-settings.sh --apply tags
  ```

- `NOTICE` must have no line starting `Not yet covered:`. The tag check refuses every tag until then.

## Rehearse

A run started by hand builds everything and publishes nothing, even on a tag:

```sh
gh workflow run release.yml
gh run list --workflow release.yml --limit 1
downloads=$(mktemp -d)
gh run download RUN_ID -n release-assets -D "$downloads"
```

A pull request that changes the workflow, `.github/scripts/release.sh`, `.config/about.*`,
`packaging/bundle.sh` or `packaging/make-bootstrap.sh` rehearses by itself.

## Cut a release

1. Open a pull request that sets `version` under `[workspace.package]` in `Cargo.toml`, updates
   `Cargo.lock` with `cargo update --workspace`, and adds a `## [X.Y.Z]` section to `CHANGELOG.md`.
   A pre-release such as `X.Y.Z-rc.1` may use the `Unreleased` section instead.
2. Merge it, and wait for CI to pass on `main`. The release workflow does not check this.
3. Tag that commit and push the tag:

   ```sh
   git switch main
   git pull --ff-only
   git tag vX.Y.Z
   git push origin vX.Y.Z
   ```

## v0.1.0

v0.1.0 is the first release, so upgrade and roll back are tried on a release candidate first. Each
step uses a different commit, because `aspc import` refuses a second build of one commit.

1. Rehearse from `main` before merging the release candidate's version commit, and keep the
   download. This is the baseline.
2. Cut `v0.1.0-rc.1` from a commit that carries the version `0.1.0-rc.1`.
3. Install the baseline, upgrade to the release candidate, and roll back. `BASELINE` and `RC` stand
   for the two archives of your machine's architecture:

   ```sh
   old=$(mktemp -d)
   new=$(mktemp -d)
   tar -xzf BASELINE -C "$old"
   tar -xzf RC -C "$new"
   "$old/bundle/install.sh" --bundle "$old/bundle" --enable
   "$new/bundle/bin/aspc" import "$new/bundle"
   "$new/bundle/bin/aspc" upgrade --when-safe
   aspc upgrade --when-safe --to "$(basename "$(readlink ~/.local/lib/airspace/previous)")"
   ```

   On a machine that already has airspace, `install.sh` only imports, so switch to the baseline with
   `"$old/bundle/bin/aspc" upgrade --when-safe` before going on. A machine that runs no CI jobs
   needs `--no-ci-fence` on each `upgrade`.
4. Commit the version `0.1.0` with its changelog section, and cut `v0.1.0` from it.

## Check a download

```sh
gh release verify TAG
gh release verify-asset TAG FILE
```

Outside a checkout, add `--repo mayberuk/airspace`. Without `gh`, download `SHA256SUMS` next to the
archive and run `sha256sum --check --ignore-missing SHA256SUMS`.

## Withdraw a release

The assets and tag of a published release cannot change. Edit its notes to say that it is withdrawn,
and mark it as a pre-release so that it is no longer "latest":

```sh
gh release edit TAG --prerelease --notes-file NOTES.md
```

## Replace a release

Always cut a new version. A deleted release's tag name can never be used again.

## When a run fails

- Before publishing: rerun it with `gh run rerun RUN_ID --failed`. A leftover draft is replaced.
- "names ..., not the tested commit": the tag moved during the run, and the release is still a draft.
  Pushing the moved tag started a run of its own, which replaces the draft. If nobody meant to move
  the tag, cancel that run, delete the draft with `gh release delete TAG`, and cut a new version.
- "was not immutable; it is a draft again": the release was public for a moment. Turn on immutable
  releases as in [Before the first release](#before-the-first-release), then rerun the failed job as
  above. It publishes the same files under the same tag. The workflow cannot check the setting
  beforehand, because only a repository admin can read it.
- "could not be confirmed as immutable; it is a draft again" or "could not be published; it is a
  draft again": GitHub did not answer, or refused. Rerun the failed job as above.
- "may still be public and changeable" or "was last seen as a draft", or the publish job was cancelled
  or cut off: see what `gh release view TAG --json isDraft,isImmutable` says. If `isImmutable` is
  true, the release is good. If both are false, run `gh release edit TAG --draft=true` at once. Then
  rerun the failed job as above.
