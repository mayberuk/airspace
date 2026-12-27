# airspace

<img src="packaging/icons/airspace-128.png" alt="airspace mark" width="128" height="128" align="right">

**Nothing waits while a core sits idle.**

airspace is a standalone, unprivileged Linux scheduler. It runs agent builds and tests as graphs of
shards on the host's measured idle capacity, and it records each wait with its reason. You can see
at a glance what is running, what is waiting, and why.

## Build and test

Requires Rust 1.88 or newer. The recipes are in the `justfile`:

```sh
just build           # build the locked workspace
just test            # nextest, then doctests
just lint            # format check, clippy, cargo-deny, cargo-machete, comments gate
just packaging-test  # the packaging scripts and the documents
just check           # lint, test and packaging-test
```

`just test` needs `jq` on `PATH`.
`just packaging-test`, and so `just check`, needs `python3`, `git` and `bwrap` (package
`bubblewrap`) on `PATH`; it stands in for systemd and leaves the installed service alone.
`just lint` needs `cargo-deny` and `cargo-machete` on `PATH`.

## Binaries

- `airspaced` is the daemon. It runs the scheduler and owns the state directory.
- `aspc` is the command-line client. It submits work, changes the scheduler's state, and shows its
  status. With no daemon it runs a local fallback for some commands.

Run `aspc status` to see the host, the active profile, and the queue.

## Install, upgrade and roll back

airspace runs as two systemd user units: `airspace.service` is the daemon, and
`airspace-jobs.service` holds the jobs' process groups. It needs systemd 254 or later.

Do not stop `airspace-jobs.service` while jobs run, and never run
`systemctl --user kill airspace-jobs.service`: it signals every job. Upgrade and roll back leave
this unit alone.

### Install

See [Names, paths and environment](docs/contract.md#names-paths-and-environment) for installation
from a source checkout.

### Import

On a machine with airspace installed, import first. Importing checks a new version and copies it
into `~/.local/lib/airspace/`, and changes nothing that is running. Import while the daemon runs, so
that a state folder outside the default is recorded.

```sh
bundle=$(mktemp -d)
packaging/bundle.sh "$bundle"
"$bundle/bin/aspc" import "$bundle"
```

### Upgrade

Switch only with `aspc upgrade`. Do not restart the service or copy binaries by hand.

```sh
"$bundle/bin/aspc" upgrade --when-safe
```

It waits until no work can be lost. It needs a fence program that stops new CI jobs, in
`${XDG_CONFIG_HOME:-$HOME/.config}/airspace/upgrade.d/`. On a machine that runs no CI jobs,
pass `--no-ci-fence`.

### Roll back

```sh
aspc upgrade --when-safe --to "$(basename "$(readlink ~/.local/lib/airspace/previous)")"
```

The exit codes, the fence program's contract and the folder layout are in
[docs/contract.md](docs/contract.md#install-layout-and-upgrade).

## Profiles

A profile sets how much of the machine airspace may use. Each profile has five keys: `keep_cpus`
(CPUs kept free by affinity), `max_threads`, `margin` (memory kept free for the desktop),
`new_work` (`start`, `hold-heavy` or `hold-all`), and `priority`. The built-in `desk` profile is the
default. You can define your own in `machine.toml`. This one leaves CPUs 0 to 7 to the desktop while
games run:

```toml
[profiles.gaming]
keep_cpus = "0-7"
max_threads = 12
margin = "auto"
new_work = "hold-heavy"

[profiles.gaming.priority]
```

Switch with `aspc profile use gaming`, or for a set time with `aspc profile use gaming --for 2h`. A
timed switch returns to the default profile when it ends. The config reference is in
[docs/machine-config.md](docs/machine-config.md).

## Claude Code plugin

`plugin/` routes heavy build and test commands through `aspc`, so they run on idle capacity. It does
nothing when `aspc` is not on `PATH`. See [plugin/README.md](plugin/README.md).

## Docs

- [docs/contract.md](docs/contract.md): the verbs, exit codes, protocol messages, and file schemas.
- [docs/machine-config.md](docs/machine-config.md): every machine config key, with its default on the example host.
- [docs/checklist.md](docs/checklist.md): each design rule and carried feature, mapped to its module and test.
- [docs/identity.md](docs/identity.md): palette, terminal colours, and icon files.
- [DESIGN.md](DESIGN.md): the design system of record for colours, glyphs and copy.
- [AGENTS.md](AGENTS.md): crate layout, testing rules, and safety rules for contributors.
