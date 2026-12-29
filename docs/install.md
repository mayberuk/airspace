# Install airspace

The one-line command works from the first release on.

airspace runs builds and tests on the capacity your machine has to spare, and records why each one
waits. It runs as your own user, as two systemd user units.

## What it needs

- Linux on x86-64 or 64-bit ARM.
- systemd 254 or newer, with a user manager that answers. Log in directly, at a console or over SSH.
- glibc 2.39 or newer.
- cgroup v2, with the `cpu` and `memory` controllers given to your user.
- `curl` or `wget`, and `sha256sum`, `tar` and `gzip`.

There is no fixed CPU or memory minimum in airspace; the machine must have enough resources for
airspace and the jobs you run. On one or two CPUs, a job starts only while the machine is otherwise
idle, so steady background work can keep it waiting. Ubuntu 24.04, Debian 13 and Fedora 40 have a
new enough systemd and glibc, as do their later releases.

Without cgroup v2 delegation, `aspc doctor` reports the missing support and the normal systemd setup
requirements are not met. The daemon can still run jobs in advisory mode, without cgroup enforcement;
jobs that require CPU or memory limits cannot run until those limits can be enforced.

## Install

Run this as the account that will use airspace, without `sudo`:

```sh
curl -fsSL https://github.com/mayberuk/airspace/releases/latest/download/install.sh | sh
```

The script checks the processor, systemd and glibc. It downloads the release, checks its checksum
and starts `aspc setup`. Setup checks the machine, asks its questions, shows every step with its
commands and changes nothing until you answer `y`.

## What setup asks

Enter takes the default. A question appears only when it applies.

| Question | What Enter means |
| --- | --- |
| How much of this machine may airspace use? | The recommended amount: most of the threads, or the limit you already set. |
| Start airspace now, and each time you log in? | Yes. |
| Keep airspace running after you log out? | Yes. This turns on lingering, which agents and jobs over SSH need. |
| Switch from A to B now? | Yes, or no when the new version is lower. Running jobs are not lost. It can wait up to 15 minutes. |
| Do CI runners on this machine start jobs through airspace? | Not sure. The switch then waits. |
| Connect Claude Code? | Yes. |
| Connect Codex? Connect Cursor? | Read only. See [agents](agents.md). |
| Make these changes? | No. Only `y` or `yes` goes on. |

Setup does not edit your shell files. If `~/.local/bin` is not on your `PATH`, it prints the line to
add.

## Pass options

Options go after `sh -s --`:

```sh
curl -fsSL https://github.com/mayberuk/airspace/releases/latest/download/install.sh | sh -s -- --yes
```

- `--yes` asks nothing. It takes the defaults for the amount of the machine, starting and staying on
  after logout. It connects no agent, and prints how to connect the ones it finds.
- `--dry-run` shows the checks and steps, and changes nothing.
- `--no-ci-fence` switches an existing install although no program pauses CI jobs.

Without a terminal and without `--yes`, setup prints the plan and exits 64.

## What you trust

`curl | sh` runs the script that GitHub serves for the latest release at that moment. The script
holds the checksums of the release archives, so a changed or cut-off download is refused. A changed
script could hold other checksums, and could skip the checks. So the one line trusts GitHub, and
everyone who can publish a release of airspace.

When `gh` is installed and signed in, the script also asks GitHub whether the archive belongs to the
release. That check is part of the script, so it does not protect you from a changed script.

## Check the script before you run it

Download the script of one release, check it and read it before you run it. Set `TAG` to the release
you want, such as `vX.Y.Z`. This needs `gh`, signed in.

```sh
curl -fsSLO https://github.com/mayberuk/airspace/releases/download/TAG/install.sh
curl -fsSLO https://github.com/mayberuk/airspace/releases/download/TAG/SHA256SUMS
gh release verify-asset TAG install.sh -R mayberuk/airspace
sha256sum --check --ignore-missing SHA256SUMS
less install.sh
sh install.sh
```

Go on only when both checks pass and you have read the script. Without `gh`, the `sha256sum` line
only shows that the script matches the list on the same release page.

## Upgrade

Run the install command of the newer release again. Setup adds the new version beside the old one
and asks whether to switch.

Setup asks whether CI runners on this machine start jobs through airspace; answer `No` when none
do. Otherwise the switch waits for a fence program that pauses CI jobs, as the
[contract](contract.md#install-layout-and-upgrade) describes.

With `--yes`, give `--no-ci-fence` on a machine without CI runners. Without it and without a fence
program, setup adds the new version, does not switch and exits 75. It prints the command that
switches, which runs the new version's `aspc`; `COMMIT` below stands for that version. To switch
later on a machine without CI runners:

```sh
~/.local/lib/airspace/COMMIT/bin/aspc upgrade --when-safe --no-ci-fence
```

If CI runners start jobs through airspace, install a fence program first and leave out
`--no-ci-fence`. With neither, `upgrade` exits 64.

## Roll back

`previous` names the version that was active before the last switch:

```sh
aspc upgrade --when-safe --to "$(basename "$(readlink ~/.local/lib/airspace/previous)")"
```

Add `--no-ci-fence` on a machine without CI runners and without a fence program. An unfinished gate
can stop a roll back to an old version; the
[contract](contract.md#install-layout-and-upgrade) says when.

## Uninstall

First disconnect the agents you connected. Skip the lines for the ones you did not.

```sh
claude plugin uninstall airspace@airspace
claude plugin marketplace remove airspace
claude mcp remove --scope user airspace
codex mcp remove airspace
```

For Cursor, delete the `airspace` entry from `~/.cursor/mcp.json` and from each project's
`.cursor/mcp.json`. Delete any rule or `AGENTS.md` lines you added for airspace.

Then look at what would be removed, and remove it:

```sh
bash ~/.local/lib/airspace/current/uninstall.sh --dry-run
bash ~/.local/lib/airspace/current/uninstall.sh
```

While jobs run or wait, it exits 75 and removes nothing. Wait for them, or pass `--stop-jobs`, which
kills the running jobs and drops the queued ones. It reloads your systemd user manager once, which
acts on every service of your account.

It removes the two units, the `aspc` and `airspaced` links, the version folders that no process runs
from, their license files and the jobs lock. It also removes the daemon's socket when nothing
listens on it.

These stay until you remove them:

| What stays | How to remove it |
| --- | --- |
| Lingering | `loginctl disable-linger`, if nothing else needs it |
| Connected agents | The commands above |
| The state folder `~/.local/state/airspace`, with the history and job logs | `rm -r ~/.local/state/airspace` |
| `~/.config/airspace/machine.toml`, and any fence programs beside it in `upgrade.d/` | `rm -r ~/.config/airspace` |
| Empty folders under `~/.local/lib/airspace`, and any version a process still runs from | `rm -r ~/.local/lib/airspace`, once no job is left |
| Unit drop-ins you wrote, and the `PATH` line you added | Delete them by hand |
| `airspace.toml` and `airspace.serial.toml` in your repositories | They belong to the repositories |

If you set your own state folder or machine config path, the script prints the ones it kept.

## When setup refuses

A failed check, a missing answer or a damaged release stops setup before it changes anything.

| Setup says | Fix |
| --- | --- |
| The platform is not supported | Use x86-64 or 64-bit ARM Linux. |
| `started with sudo` | Run it without `sudo`, as the account that will use airspace. |
| systemd is too old | Use a distribution release with systemd 254 or newer. |
| `the systemd user manager does not answer` | Log in directly, not with `su` or `sudo -i`. In WSL, set `systemd=true` in `/etc/wsl.conf` and restart it. |
| `cgroup v2 is not mounted` | Start the machine with `systemd.unified_cgroup_hierarchy=1`. |
| `the user manager lacks these controllers` | Add `Delegate=cpu memory pids` in a drop-in for `user@.service`, then log in again. |
| `setup does not know this file` | Move the named file away, then run setup again. |
| `airspace is not installed, but` | Something holds the service name, perhaps left by a first setup that stopped halfway. Follow the `fix` line. |
| `to make these changes without questions, add --yes` | There is no terminal. Add `--yes`. |
| `no usable answer; nothing was changed` | Run setup again and answer the questions. |
| It cannot run inside an airspace job | Run it from your own shell. |
| `the install changed while you were deciding` | Run setup again. |
| The program is `not part of a release` | Use the install command above. In a checkout, run `packaging/install.sh`. |
| A fence program is unsafe | Make it yours and not writable by others. |
| The release is damaged (exit 65) | Download it again. |

The script itself refuses an unsupported machine before it downloads, and names what is missing. If
it says that programs cannot run from the temporary folder, set `TMPDIR` to a folder that allows it.

The [contract](contract.md#exit-codes-of-setup) lists every exit code of setup.
