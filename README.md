# airspace

<img src="packaging/icons/airspace-128.png" alt="airspace mark" width="128" height="128" align="right">

airspace is a Linux scheduler that runs builds and tests on the capacity your machine has to spare,
and records why each one waits.

[![CI](https://github.com/mayberuk/airspace/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/mayberuk/airspace/actions/workflows/ci.yml)
[![License: AGPL-3.0-only](https://img.shields.io/badge/license-AGPL--3.0--only-blue)](LICENSE)

## The problem

- Tests pass alone and fail only when something else runs.
- The machine freezes while two agents build.
- Jobs are killed for memory.
- Commands wait, and nobody can explain why.

## What it needs

- Linux on x86-64 or ARM64. There is no macOS or Windows support.
- systemd 254 or later, with a working user manager.
- cgroup v2.

To install from source you also need Git, Rust 1.88 or newer with Cargo, a C compiler and linker,
and `~/.local/bin` on your `PATH`.

## Quickstart

There is no release yet, so install from source. Run this as your own user, without `sudo`:

```sh
git clone https://github.com/mayberuk/airspace
cd airspace
packaging/install.sh --enable
```

This builds `airspaced`, the daemon, and `aspc`, its command-line client. It installs two systemd
user units, `airspace.service` and `airspace-jobs.service`, starts the daemon and enables it at
login.

Do not stop `airspace-jobs.service` while jobs run, and never run
`systemctl --user kill airspace-jobs.service`: it signals every job.

Your project needs no `airspace.toml` for any of the commands below.

### Run one command

In a Rust project:

```sh
aspc run -- cargo test
```

This queues `cargo test` as one job and starts it when the machine has room. You see the command's
own output and get its exit status. The last line on stderr, `aspc: ID exited CODE`, gives the job's
ID.

### Run a gate

In a Python project that uses pytest:

```sh
aspc gate tests -- pytest
```

This runs the gate named `tests`. Where no `airspace.toml` declares it, `pytest` runs as a single
step. You see the gate's ID, its progress and whether it passed.

### See what is happening

```sh
aspc status
```

This shows how busy the machine is, the active profile, what is running and what is queued.

```sh
aspc why ID
```

Put a job's or gate's ID in place of `ID`. This shows each time it waited, with the reason, and for a
finished one how it ended.

A profile sets how many CPUs and how much memory airspace may use. Define your own under `[profiles.NAME]` in
[`machine.toml`](docs/machine-config.md) and switch with `aspc profile use NAME`, or for a set time
with `aspc profile use NAME --for 2h`. [Profiles](docs/contract.md#profiles) has the settings.

### Import

To upgrade a source install, update the checkout and run `packaging/install.sh` again. It imports
the new build, changes nothing that is running and prints the command that switches to it: the new
build's `aspc upgrade --when-safe`. Run it as printed; on a machine that runs no CI jobs, add
`--no-ci-fence`. Switch only that way: do not restart the service or copy binaries by hand. To go back, see
[Roll back](docs/install.md#roll-back).

## Measured

In [one measurement](docs/measurement.md), with 4 clones of one project testing at once, airspace
was 6% slower than `pytest -n auto` (a median of 57.6 s against 54.5 s; the goal was no slower) and
had no load-only failures, against 6 in 32 clone runs for `pytest -n auto`. Processors also sat idle
while work waited: the missed-start share was 20.1%, against a limit of under 5%.

In [another](docs/measurement-missed-starts.md), 20.06% of the machine's thread time was idle while a
job waited for a thread, against a limit of 5%. In a separate run it was 18.5% by that count and about
14 to 18% by a corrected one. The count changed because the old one, an average over 2 seconds, shows
a job that has just started as idle threads and a job that has just ended as busy ones.

## Connect your agents

A Claude Code plugin sends heavy builds and tests through airspace, and an MCP server gives Codex
and Cursor airspace's tools; Cursor is not tested. [docs/agents.md](docs/agents.md) has the steps
for each agent, and [plugin/README.md](plugin/README.md) covers the plugin and how to turn routing
off.

## Limits

- By default airspace holds new jobs while memory is short, and never stops running work for it.
  Under cgroup enforcement a memory cap per job still applies: the `--memory` size plus a margin
  (by default a quarter of it, at least 512 MiB), or a ceiling for a job that states none.
- A container that a job starts through a Docker daemon is outside every airspace limit.
- It schedules one machine.
- This is a first version.

## Links

- [Website](https://mayberuk.github.io/airspace/)
- [Install](docs/install.md): setup, rolling back and uninstalling.
- [Contract](docs/contract.md): the commands, exit codes, protocol and file formats.
- [Machine config](docs/machine-config.md): every key, with its default.
- [Contributing](CONTRIBUTING.md): how to set up, build and test a checkout. [AGENTS.md](AGENTS.md)
  lists the `just` recipes. `just check` stands in for systemd and leaves an installed service alone.
- [Security](SECURITY.md): how to report a vulnerability.
- License: [AGPL-3.0-only](LICENSE).
