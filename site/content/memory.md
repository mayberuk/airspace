airspace has two kinds of memory control: limits on a single job, and decisions about the whole machine. They are switched on differently.

## What is on by default

**Decisions about the whole machine are recorded and not acted on by default.** airspace notes when it would have made a job wait, paused new starts or stopped a job because memory was short. It does none of that until you switch the mode to enforce.

Limits on a single job do apply by default, where airspace can set them:

| Control | Default |
|---|---|
| A size you state for one command | Limits that command |
| A ceiling on each job with no stated size | On |
| Waiting, pausing and stopping under memory pressure | Recorded only |

Do not count on the default settings to stop your machine running short of memory.

## Limits need cgroup enforcement

A limit is set on a Linux control group (cgroup). When airspace cannot set limits, it runs in advisory mode, and **advisory mode limits nothing**. A command you submit with `--mem` then does not start. It waits, and the recorded reason says that no limit can be set.

Check which mode you are in:

@cmd(status)

The first line says `advisory` when it is. The doctor command gives the state and the reason:

@cmd(doctor)

Besides a system that does not allow it, airspace stays advisory when configured to, or while another scheduler it is set to yield to is running.

## State a size for one command

@cmd(run-mem)

The limit is the size you state plus a margin, and never more than the machine's memory less the margin your profile keeps for the desktop. The job gets no swap. If it reaches the limit, the kernel kills all of its processes together, the command exits with code 71, and it is not started again. The message names the limit and, when a larger size would help, says so.

A size does not limit a command that runs with no daemon, or one nested inside another airspace job. Both print a warning.

## Jobs with no stated size

A command without `--mem`, and a shard whose step has no `mem`, gets a ceiling. It is 36 GiB by default, cut down on a smaller machine to its memory less the profile's margin. The job may also use up to 8 GiB of swap.

**The ceiling is per job, and nothing adds them up.** Two jobs under their own ceilings can together use more memory than the machine has.

To change the ceiling for jobs started afterwards:

@cmd(memory-ceiling)

Set it to `off` to remove it. A job that hits the ceiling exits with code 71. The message gives the ceiling, the peak memory the job used and how to state a size. A shard killed this way is not run again.

A kill because the whole machine ran out of memory is different, and the message says so. A kill by systemd-oomd, the systemd service that ends processes under memory pressure, can exit with code 70 and no memory message.

## A size on a gate step

A step in `airspace.toml` can state `mem`. Read this before you add it. It is a starting guess for how much memory the step needs, not a limit in the default mode. A step that states `mem` also loses the ceiling. So in the default mode its shards have no memory limit at all. In enforce mode each shard gets a limit worked out from its estimate.

## Estimates

airspace keeps the peak memory of past runs and estimates the next one from them, with a margin on top. A job with no history gets a default estimate. The settings for this are under `[memory]` on [Machine settings](page:machine-config).

## Switch to enforce

@cmd(memory-enforce)

The running daemon picks this up without a restart. In enforce mode airspace also:

- makes a job wait when its estimated memory does not fit
- pauses new starts when memory pressure rises
- stops a job when pressure stays high
- adds a limit worked out from the estimate to each job

A single command stopped for pressure exits with code 76 and is not run again. A step marked `rerunnable = true` may be stopped and run again.

**The pressure thresholds are still being tested.** Look at what the recorded decisions would have done on your own work before you switch:

@cmd(report)

To go back to recording only:

@cmd(memory-shadow)

Stated sizes and ceilings stay in force in both modes.

## Swap

| Job | Swap |
|---|---|
| Stated size | None |
| Ceiling | Up to 8 GiB |
| Limit from an estimate, in enforce mode | None |
| Ceiling switched off | Left as it was |

## What airspace does not limit

airspace limits only jobs it started. A coding agent's own memory, its helper servers, your browser and your editor are not airspace's to limit. Resource setup and teardown scripts get no ceiling, and a process that a command moves into another control group leaves the limit.

For those, use what your system offers: `systemd-run` can start a program with its own limits, and systemd-oomd can act on the machine as a whole. airspace can lower the chance that builds and tests pile up, but it cannot promise that the machine never runs out of memory.

For what to do after a job was killed, see [Troubleshooting](page:troubleshooting).
