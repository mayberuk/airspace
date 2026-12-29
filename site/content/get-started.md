## Requirements

- Linux on x86-64 or ARM64.
- systemd 254 or later, with a working user manager (the part of systemd that runs services for your own account). Ubuntu 22.04 and Debian 12 ship an older systemd.
- cgroup (control group) v2, the kernel's process groups with limits, delegated to your user so that airspace can create its own groups.
- `~/.local/bin` on your `PATH`.
- For a source build, Git, Rust 1.88 or newer with Cargo, and a C compiler and linker (the `build-essential` package on Debian and Ubuntu, `gcc` on Fedora).

There is no fixed CPU or memory minimum in airspace; the machine must have enough resources for airspace and its jobs. On one or two CPUs, a job starts only while the machine is otherwise idle, so steady background work can keep it waiting. Without cgroup delegation, doctor reports the missing support; the daemon can still run jobs in advisory mode, but cannot run jobs that require enforced CPU or memory limits.

macOS and Windows are not supported.

These commands only read. The first prints your processor type, `x86_64` or `aarch64`, and the second your systemd version, which must be 254 or later:

```sh
uname -m
systemctl --version
```

This checks that your shell can reach the systemd user manager. It prints nothing on success:

```sh
systemctl --user show-environment >/dev/null
```

The first of these prints `cgroup2fs` on a cgroup v2 system. The second prints the line for `~/.local/bin` if it is on your `PATH`, and nothing if it is not:

```sh
stat -fc %T /sys/fs/cgroup
printf '%s\n' "$PATH" | tr ':' '\n' | grep -Fx "$HOME/.local/bin"
```

Delegation lets the user manager create control groups and set limits on them. After installation, the doctor command reports problems under its `delegation` check.

## Install

Start with the [requirements](#requirements). For a first install, follow these steps in order.

@if-available(install-download install-read install-run)

### Download the installer

@cmd(install-download)

### Inspect the script

Read the downloaded script before running it:

@cmd(install-read)

@if-available(install-verify)

### Verify the download (optional)

This step needs a signed-in GitHub CLI (`gh`). It checks that the file matches a GitHub release attestation.

@cmd(install-verify)

@endif

### Run the installer

@cmd(install-run)

@else

### Download the source

Start with a fresh checkout:

@cmd(source-download)

### Inspect the scripts

Read the installer and the build script it runs:

@cmd(source-read)

### Verify the source (optional)

If you have a trusted commit ID, compare it with the checked-out revision:

@cmd(source-revision)

### Build and install

From the checkout, run:

@cmd(source-install)

This installs the scheduler (`airspaced`) and the command-line client (`aspc`) under `~/.local/bin`, then starts the user service and enables it at login.

@endif

@if-available(install)

### One-line install

Use the steps above to inspect the code first. Piping a download to a shell runs whatever the site sends as your user.

@cmd(install)

@endif

## Check the installation

Use the doctor command to check the installed programs and service:

@cmd(doctor)

## Run a first job

Run a small job to check that the queue works:

@cmd(first-run)

When the job starts, it prints `Hello from airspace`. You can put a build or test command in place of `printf` when you're ready.

## Read the status

To see what the machine is doing, ask for the status:

@cmd(status)

@capture(status)

The first line names the host, the active profile (how much of the machine airspace may use) and the enforcement: `cgroup` means kernel limits can apply, `advisory` means they do not. The `cpu` and `memory` lines show the total, the profile's limit, what is in use and what is free to start. Then come the memory rule, holds, running jobs and the queue, each queued entry with its reason.

## Your first wait

When the machine is full, your command prints its place in the queue and the reason it is waiting. [Look up a wait and its history](page:troubleshooting#a-job-waits-and-nothing-seems-to-run).

## Run a first gate

A gate is a named set of checks that runs as a unit. To try one, go to a Python project that uses pytest, then run:

@cmd(gate-fallback)

In a project that declares no gate named `tests`, this runs as a single step, with no shared resources. To declare a gate in `airspace.toml` and split a slow suite into parallel parts, read [test gates](page:gates).

## Memory limits

@include(memory-limits)

## Next steps

- [Connect your agents](page:agents), so their builds and tests join the same queue.
- [See how scheduling works](page:how-it-works).
- [Limit what builds and tests may take](page:limits).

## Update

Follow the repository's [import and upgrade steps](https://github.com/mayberuk/airspace#import). Import copies a new version into place. The upgrade switches to it when the running and queued work can be preserved.

On a machine that runs no CI (continuous integration) jobs, pass:

@cmd(upgrade-no-ci)

## Remove

Removal, including what is kept and what happens to running jobs, is described in [names, paths and environment](page:contract#names-paths-and-environment) in the reference.
