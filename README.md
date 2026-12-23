# airspace

<img src="packaging/icons/airspace-128.png" alt="airspace mark" width="128" height="128" align="right">

**Nothing waits while a core sits idle.**

airspace is a standalone, unprivileged Linux scheduler. It runs agent builds and tests as graphs of
shards on the host's measured idle capacity, and it records each wait with its reason. You can see
at a glance what is running, what is waiting, and why.

## Build and test

Requires Rust 1.88 or newer. The recipes are in the `justfile`:

```sh
just build    # build the locked workspace
just test     # nextest, then doctests
just lint     # format check, clippy, cargo-deny, cargo-machete, comments gate
just check    # lint and test
```

`just test` needs `jq` on `PATH`.
`just lint` needs `cargo-deny` and `cargo-machete` on `PATH`.

## Binaries

- `airspaced` is the daemon. It runs the scheduler and owns the state directory.
- `aspc` is the command-line client. It submits work, changes the scheduler's state, and shows its
  status. With no daemon it runs a local fallback for some commands.

Run `aspc status` to see the host, the active profile, and the queue.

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
