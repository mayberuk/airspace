airspace is a Linux scheduler for builds and tests. You hand it a command, it queues the command until the machine has room, and it records why anything waited. It has two programs: `airspaced`, the daemon that schedules, and `aspc`, the command-line client you type.

## Requirements

Check these before you install:

- Linux on x86-64 or ARM64.
- systemd 254 or later, with a working user manager (the part of systemd that runs services for your own account). Ubuntu 22.04 and Debian 12 ship an older systemd.
- cgroup (control group) v2, the kernel's process groups with limits, delegated to your user so that airspace can create its own groups.
- `~/.local/bin` on your `PATH`.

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

Delegation means your account's service manager may create control groups and set resource limits on them, which lets airspace limit its own jobs. Setup checks it for you, and reports a failed check with its fix before it changes anything. After install, the doctor command reports a delegation problem under its `delegation` check.

## Install

The install script is small. It finds your processor type, downloads the version it names into a private temporary folder, checks it against a SHA-256 (Secure Hash Algorithm) checksum written in the script, unpacks it and hands over to setup. It stops on any mismatch. If GitHub's `gh` tool is present and signed in, it also verifies the release's signed record.

To verify and read the script before it runs, download it:

@cmd(install-download)

Check that it came from the release. This needs `gh`, signed in:

@cmd(install-verify)

Read it:

@cmd(install-read)

Then run it:

@cmd(install-run)

The one-line form does the download and the run in a single step:

@cmd(install)

Piping to a shell trusts the site. Whatever it sends at that moment runs as your user, before you have seen it. The checksum is inside the script, so it cannot protect you from a script that was replaced.

## What setup asks

Setup first checks the requirements above and looks for an existing install. Each failed check is explained with its fix.

It then asks one question at a time, each with a default:

1. How much of the machine airspace may use.
2. Whether to start it now and at each login.
3. Whether it keeps running after you log out.
4. Whether to connect Claude Code and other agents.

It shows every change before making it. Without a terminal it prints the plan and changes nothing unless you tell it yes:

@cmd(setup-yes)

It ends with a health check, a first job and the next commands to try. You can run the health check again at any time:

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

To update, run the install script again. An existing install is upgraded when no work can be lost, and is never overwritten.

Setup asks whether CI (continuous integration) runners on this machine depend on airspace. Only a clear no, or this option, upgrades without a program that holds CI jobs back:

@cmd(setup-no-ci)

## Remove

Removal, including what is kept and what happens to running jobs, is described in [names, paths and environment](page:contract#names-paths-and-environment) in the reference.
