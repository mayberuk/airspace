# airspace

<img src="packaging/icons/airspace-128.png" alt="airspace mark" width="128" height="128" align="right">

airspace is a Linux scheduler that runs builds and tests on the capacity your machine has to spare,
and records why each one waits.

[![CI](https://github.com/mayberuk/airspace/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/mayberuk/airspace/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/mayberuk/airspace)](https://github.com/mayberuk/airspace/releases/latest)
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

Run this as your own user, without `sudo`:

```sh
curl -fsSL https://github.com/mayberuk/airspace/releases/latest/download/install.sh | sh
```

The script downloads the latest release, checks its checksum and starts `aspc setup`, which shows
every step and changes nothing until you answer `y`. [docs/install.md](docs/install.md) covers
checking the script first, updating and removing.

To install from source instead:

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

A profile sets how much of the machine airspace may use. Define your own under `[profiles.NAME]` in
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
was slower than `pytest -n auto` (a median of 72.1 s against 55.0 s) and had no load-only failures,
against 3 in 12 clone runs for `pytest -n auto`.

## Connect your agents

A Claude Code plugin sends heavy builds and tests through airspace, and an MCP server gives Codex
and Cursor airspace's tools; Cursor is not tested. [docs/agents.md](docs/agents.md) has the steps
for each agent, and [plugin/README.md](plugin/README.md) covers the plugin and how to turn routing
off.

## Limits

- By default airspace records when it would hold, pause or stop work for memory, and does not act on
  that. Under cgroup enforcement a memory cap per job still applies: the `--mem` size plus a margin
  (by default a quarter of it, at least 512 MiB), or a ceiling for a job that states none.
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
