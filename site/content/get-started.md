airspace is a Linux scheduler for builds and tests. You hand it a command, it queues the command until the machine has room, and it records why anything waited. It has two programs: `airspaced`, the daemon that schedules, and `aspc`, the command-line client you type.

## Requirements

Check these before you install:

- Linux on x86-64 or ARM64.
- systemd 254 or later, with a working user manager (the part of systemd that runs services for your own account). Ubuntu 22.04 and Debian 12 ship an older systemd.
- cgroup (control group) v2, the kernel's process groups with limits, delegated to your user so that airspace can create its own groups.
- `~/.local/bin` on your `PATH`.
- For a source build, Git and Rust 1.88 or newer, including Cargo.

macOS and Windows are not supported.

These commands only read. The first prints your processor type, `x86_64` or `aarch64`, and the second your systemd version, which must be 254 or later:

```sh
uname -m
systemctl --version
```

This lists the environment of your user manager. An error means no user manager is answering, or your shell could not connect to it:

```sh
systemctl --user show-environment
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

### Verify the download (optional)

This step needs a signed-in GitHub CLI (`gh`). It checks that the file matches a GitHub release attestation.

@if-available(install-verify)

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

If you install from a GitHub release asset, verification is optional and needs a signed-in GitHub CLI (`gh`).

### Build and install

From the checkout, run:

@cmd(source-install)

This builds both programs, installs them under `~/.local/bin`, starts the user service and enables it at login.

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

Put airspace in front of any build or test command. In a Rust project:

@cmd(run-test)

In a Python project:

@cmd(run-pytest)

The command runs in your current folder with your environment, prints its output as usual and returns its own exit status.

## Read the status

To see what the machine is doing, ask for the status:

@cmd(status)

@capture(status)

The first line names the host, the active profile (how much of the machine airspace may use) and the enforcement: `cgroup` means kernel limits can apply, `advisory` means they do not. The `cpu` and `mem` lines show what is in use and what is free. Under them are holds, running jobs and the queue, each queued entry with its reason.

## Your first wait

When the machine is full, your command waits and says so on the error stream, with its place in the queue and the reason. To see every wait recorded for it, use its id:

@cmd(why)

@capture(why)

In this example, the reason is `resource:database`: the job needs a database that another job holds. Waiting is normal. [Troubleshooting](page:troubleshooting) explains each reason.

## Run a first gate

A gate is a named set of checks that runs as a unit. A repository can declare gates in a file called `airspace.toml`, but you do not need one to start. Give the gate a name and a command:

@cmd(gate-fallback)

The command runs as a single step, with no shared resources. To split a slow suite into parallel parts, read [test gates](page:gates).

## Next steps

- [Connect your agents](page:agents), so their builds and tests join the same queue.
- [Set memory sizes](page:memory). By default, airspace records its memory decisions and does not act on them.
- [See how scheduling works](page:how-it-works).

## Update

Follow the repository's [import and upgrade steps](https://github.com/mayberuk/airspace#import). Import copies a new version into place. The upgrade switches to it when the running and queued work can be preserved.

On a machine that runs no CI (continuous integration) jobs, pass:

@cmd(upgrade-no-ci)

## Remove

Removal, including what is kept and what happens to running jobs, is described in [names, paths and environment](page:contract#names-paths-and-environment) in the reference.
