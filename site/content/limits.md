You can limit what airspace work takes from your machine, from all of it down to one step of a test run. `cpu` means processors and `memory` means memory. One CPU is one hardware thread, and it may be a decimal, such as `1.5`.

## The levels

| Level | Set it with | What it covers |
|---|---|---|
| Machine | `keep_free.cpu`, `keep_free.memory` and `keep_cpus` in a profile | What airspace leaves for everything else |
| Profile | `cpu` and `memory` in a profile | All airspace jobs together |
| Run or gate | `--cpus` and `--memory` | Every job of that one request together |
| Step | `limit` under a step in `airspace.toml` | Each shard of that step |

A shard is one part of a step that has been split up. A lower level can only narrow a higher one.

A `limit` is the most a job may use. A step can also state a `request`: what each shard normally uses. A request guides when the shard starts and caps nothing.

## The built-in profiles

Three profiles are built in. `desk` is the default.

| Profile | CPUs | Memory | Heavy new work |
|---|---|---|---|
| `desk` | Every thread but those kept free | All memory but what is kept free | Starts |
| `gaming` | 25% of threads, at least 1 | 25% of memory, at least 1 GiB | Waits |
| `server` | Every thread | All memory but half of what `desk` keeps free | Starts |

`desk` keeps free one thread in 16, at least 1. It also keeps free 7% of memory, or 2 GiB if that is more; on a machine under 16 GiB that 2 GiB becomes an eighth of memory. `gaming` keeps the same free. A job is heavy when its memory is at least a 64th of the machine's, or when it needs at least a quarter of the threads, and at least 2.

The rules give these figures on three machine sizes. A real machine reports a little less memory than is installed, so its figures are a little lower.

| Profile and limit | 8 threads, 16 GiB | 16 threads, 32 GiB | 32 threads, 64 GiB |
|---|---|---|---|
| `desk` CPUs | 7 | 15 | 30 |
| `desk` memory | 14 GiB | 29.8 GiB | 59.5 GiB |
| `gaming` CPUs | 2 | 4 | 8 |
| `gaming` memory | 4 GiB | 8 GiB | 16 GiB |
| `server` CPUs | 8 | 16 | 32 |
| `server` memory | 15 GiB | 30.9 GiB | 61.8 GiB |

Switch profiles with one command:

@cmd(profile-gaming)

To switch for a set time and then return to the default:

@cmd(profile-for)

To switch while a game runs, let [GameMode](https://github.com/FeralInteractive/gamemode) do it. In `~/.config/gamemode.ini`, under `[custom]`, set `start` to the first command above and `end` to the same command with your default profile in place of `gaming`. Write the full path of `aspc` in both, because GameMode's service may not have it on its `PATH`.

## Custom values

To set your own limits without editing a file:

@cmd(profile-custom)

This starts from the active profile, changes the values you give and names the result `custom`. A value is a number of CPUs or a size, a percentage, or `auto`.

To keep a profile under a name of your own, add it to `machine.toml`. It takes from `desk` each value you leave out.

```toml
[profiles.recording]
cpu = "50%"
memory = "8GiB"
new_work = "hold-heavy"
```

## One run or gate

@cmd(run-limits)

@cmd(gate-limits)

These take exact values only: a number of CPUs and a size. A run that needs more threads than its limit is refused. A run's kernel limit is its size plus a margin of 25%, at least 512 MiB. A gate's total has no margin.

## One step

```toml
version = 1

[steps.unit]
run = "pytest -n {threads} {units}"
units = ["tests/**/test_*.py"]
threads = "1..4"
request = { cpu = 1, memory = "1GiB" }
limit = { cpu = 4, memory = "4GiB" }
```

`pytest -n` needs the pytest-xdist plugin. The limit applies to each shard. The kernel slows a shard that reaches its CPU limit, and kills one that reaches its memory limit.

## What is enforced

| Limit | With cgroup enforcement | Without it |
|---|---|---|
| Profile `cpu` | Set in the kernel on all jobs together, and checked before each start | Checked before each start |
| Profile `memory` | Checked before each start | Checked before each start |
| `--cpus`, `--memory`, step `limit` | Set in the kernel | Refused, or the job waits and says why |

A cgroup (control group) is the Linux feature that caps a group of processes. The status command says `limits starts only` when the active profile's CPU limit is not in the kernel. `desk` puts no CPU limit in the kernel until you set `cpu` for it.

A profile's `memory` limit holds starts only in `hold`, the default memory mode. This version does not apply it in `shadow` or [enforce mode](page:memory#switch-to-enforce).

A job that waits on a limit names the level that set it, for example `the gaming profile allows 8 CPUs`.

## What happens to running work when you switch

A switch never stops, pauses or kills a job.

- With cgroup enforcement, a lower CPU limit applies to running jobs at once: they get less processor time and carry on.
- A lower memory limit takes nothing back. New jobs wait until use is under the limit again.
- Threads already granted to a job stay granted.
- A changed `keep_cpus` list applies to jobs started afterwards.

## Old names

Old names still work. A file that states both names of one setting is refused.

| Old name | New name |
|---|---|
| `max_threads` in a profile | `cpu` |
| `margin` in a profile | `keep_free.memory` |
| `headroom_threads` under `[cpu]` | `keep_free.cpu` in a profile |
| `mem` on a step | `request.memory` |
| `--mem` on a run | `--memory` |

Every key and its default is on [Machine settings](page:machine-config).

## What these limits do not reach

The limits cover jobs that airspace starts. A container that a test starts through a Docker daemon runs under that daemon, outside every airspace limit. So do your editor, your browser and your coding agent.
