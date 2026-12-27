# Releasing

Pushing a `v*` tag runs `.github/workflows/release.yml`. It checks the tag, builds the `x86_64` and
`aarch64` Linux archives, smoke-tests each on a fresh runner, and uploads them with `SHA256SUMS` to a
draft release. A maintainer then publishes the draft with `.github/scripts/publish-release.sh`.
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

A run started by hand builds everything and makes no draft, even on a tag:

```sh
gh workflow run release.yml
gh run list --workflow release.yml --limit 1
downloads=$(mktemp -d)
gh run download RUN_ID -n release-assets -D "$downloads"
```

A pull request that changes the workflow, `.github/scripts/release.sh`, `.config/about.*`,
`packaging/bundle.sh` or `packaging/make-bootstrap.sh` rehearses by itself.

## The install script

The `install.sh` asset is `packaging/bootstrap.sh`, with the version and the checksums of both
archives filled in by `packaging/make-bootstrap.sh`. `SHA256SUMS` lists it too. It downloads from
the release of its own version, so it works only once that release is published.

## Try it on a clean machine

`packaging/tests/clean-machine.sh` installs, upgrades, rolls back and uninstalls in one disposable
podman container. No push or pull request runs it. It needs `podman`, and the container downloads
packages. `IMAGE` is a distribution image with `apt-get` or `dnf`. `OLD_ASSETS` and `NEW_ASSETS` are
the downloads of [two rehearsals](#rehearse) of different commits.

```sh
bash packaging/tests/clean-machine.sh IMAGE OLD_ASSETS NEW_ASSETS
```

With an image whose systemd is older than 254, this checks that the install is refused and writes
nothing:

```sh
bash packaging/tests/clean-machine.sh --expect-refusal IMAGE OLD_ASSETS NEW_ASSETS
```

The release workflow can also run the script, with Ubuntu 24.04 on an ARM64 runner. Start it by hand
with `RUN_ID`, the id of an earlier run of the workflow for a different commit. That run's downloads
are the old version, and the new run's are the new one. Add `--ref BRANCH` to check a branch.

```sh
gh workflow run release.yml -f baseline_run=RUN_ID
```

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
4. When the run has passed, [publish the draft](#publish).

## Publish

Publishing cannot be undone, so it is the maintainer's own decision: no agent ever runs this script
with `--apply`. It needs `gh` signed in as a repository admin, because only an admin can read the
immutable releases setting and who may bypass a tag ruleset. A release whose commit changes files
under `.github/workflows/` also needs the `workflow` scope (`gh auth refresh -s workflow`). Without
`--apply` it makes every check and prints its plan:

```sh
git fetch --tags origin
sh .github/scripts/publish-release.sh vX.Y.Z
sh .github/scripts/publish-release.sh --apply vX.Y.Z
```

It publishes nothing unless immutable releases are on, an active tag ruleset with no exclusions or
bypass actors forbids updating and deleting the tag, the release is still a draft, the tag names the
commit that CI built, and the draft, downloaded again, holds exactly the expected files and matches
`SHA256SUMS`. It checks the lock and reads the tag again just before publishing. It publishes that
one release by its id, so a draft that replaced it in the meantime stays unpublished. Afterwards it
checks that the release is public and immutable, holds the files it checked, and that the tag still
names the same commit.

GitHub's publish request takes no commit condition, so do not change the tag rules or move the tag during a publish; if the script then says "its tag names", [withdraw the release](#withdraw-a-release) (say so in its notes, mark it a pre-release) and cut a new version.

On a published release, a run without `--apply` makes the same checks, except of the immutable
releases setting, and changes nothing. A public release that is not immutable is reported at once.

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

   `0.1.0-rc.1` counts as older than the baseline's `0.1.0`. So where setup asks whether to switch
   to the release candidate, answer `y`: Enter declines.

   `"$old/bundle/bin/aspc" setup` installs the baseline too, with its questions. Once the release
   candidate is published, its `install.sh` asset may do the upgrade step: `sh install.sh` adds the
   new version and asks whether to switch. The baseline is not published, so its `install.sh` has
   nothing to download.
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

Nothing is public yet.

- Rerun it with `gh run rerun RUN_ID --failed`.
- "already has a draft release": CI never deletes a release. Delete the draft with
  `gh release delete TAG`, then rerun.
- "is already published": leave it, and cut a new version.
- "names ..., not the tested commit": the tag moved during the run. Pushing the moved tag started a
  run of its own, which makes the draft. If nobody meant to move the tag, cancel that run, delete any
  draft with `gh release delete TAG`, and cut a new version.

## When publishing fails

A refusal before publishing names the check that failed, and changes nothing.

- "404 to publishing ... and to reading it back": the checked draft was deleted or replaced, or `gh`
  lost access to it. Check `gh auth status`, then run the script again.
- "lacks the workflow permission": run `gh auth refresh -s workflow`, then publish again.

After publishing:

- "is still a draft": GitHub refused or did not answer. Publish again.
- "is public but not immutable": run `gh release edit TAG --draft=true` at once. Then turn on immutable
  releases as in [Before the first release](#before-the-first-release), and publish again.
- "its files are not the ones checked", or "its tag names": [withdraw it](#withdraw-a-release) and
  cut a new version.
- "is public and immutable under the tag": the release got another tag during the publish. Run the
  command it prints, which marks it a pre-release by its id. Then say in its notes that it is
  withdrawn, and cut a new version.
- "is public under the tag ..., and is not immutable": run the command it prints at once, which makes
  it a draft again. Then find out who changed it, delete it as below, and rerun the release run.
- "is still a draft, but its tag is now": nothing was published. Delete the draft by the id it names,
  with `gh api -X DELETE repos/{owner}/{repo}/releases/ID`, then rerun the release run of your tag
  with `gh run rerun RUN_ID`.
- "may be public", or "its tag could not be read back": run the script again without `--apply`.
  - "is published and immutable": the release is good if the `SHA256SUMS` digest it prints is the one
    the publishing run printed. If not, [withdraw it](#withdraw-a-release).
  - "is a draft": publish again.
  - "public but not immutable": run `gh release edit TAG --draft=true`, as above.
  - Any other refusal after the release is public: [withdraw it](#withdraw-a-release). A read that
    failed is not such a refusal, so run it again.
