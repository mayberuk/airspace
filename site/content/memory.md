## What is on by default

airspace sets per-job memory limits when the kernel allows it. A command with `--mem` is limited based on the size you give it. Jobs with no stated size get a ceiling.

For the machine as a whole, airspace records when it would make a job wait, pause new starts or stop a job because memory is short. To act on those decisions, [switch to enforce mode](#switch-to-enforce).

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

The default ceiling for a command without `--mem` or a shard whose step has no `mem` is 36 GiB. If the desktop reserve leaves a smaller positive amount, airspace uses that amount. A job limited by this ceiling can use up to 8 GiB of swap.

**The ceiling is per job, and nothing adds them up.** Two jobs under their own ceilings can together use more memory than the machine has.

To change the ceiling for jobs started afterwards:

@cmd(memory-ceiling)

Set it to `off` to remove the ceiling. In enforce mode the job still gets an estimate-based limit and zero swap. A job that hits the ceiling exits with code 71. The message gives the ceiling, the peak memory the job used and how to state a size. A shard killed this way is not run again.

A kill because the whole machine ran out of memory is different, and the message says so. A kill by systemd-oomd, the systemd service that ends processes under memory pressure, can exit with code 70 and no memory message.

## A size on a gate step

Set `mem` on a step in `airspace.toml` to give the scheduler a starting estimate and remove the ceiling. In record-only mode the step then has no per-job memory limit. In enforce mode each shard is limited by its estimate.

## Estimates

airspace keeps the peak memory of past runs and estimates the next one from them, with a margin on top. A job with no history gets a default estimate. The settings for this are under `[memory]` on [Machine settings](page:machine-config).

## Switch to enforce

Review the decisions airspace recorded on your work before you switch:

@cmd(report)

To start enforcing them:

@cmd(memory-enforce)

The running daemon picks this up without a restart. In enforce mode airspace can make jobs wait for memory, pause new starts or stop a job under pressure.

When airspace can set cgroup limits, it uses the following limits for new jobs. A limit based on a stated size or an estimate includes a margin and is bounded by machine memory minus the desktop reserve.

| Job | Memory limit | Swap |
|---|---|---|
| Command with `--mem` | Stated size plus margin | None |
| Shard whose step states `mem` | Estimate plus margin | None |
| Job with no stated size, ceiling off | Estimate plus margin | None |
| Job with no stated size, ceiling on | Lower of the estimate-based limit and the ceiling | Up to 8 GiB if the ceiling sets the limit, including a tie. Otherwise none. |

A command started with `--no-preempt` and a step without `rerunnable = true` are ineligible for pressure stops. A single command stopped for pressure exits with code 76. A stopped shard may run again.

To go back to recording only:

@cmd(memory-shadow)

In record-only mode, a job with neither a stated limit nor an applicable ceiling gets no memory or swap limit from airspace.

## What airspace does not limit

airspace limits only jobs it started. A coding agent's own memory, its helper servers, your browser and your editor are not airspace's to limit. Resource setup and teardown scripts get no ceiling, and a process that a command moves into another control group leaves the limit.

For those, use what your system offers: `systemd-run` can start a program with its own limits, and systemd-oomd can act on the machine as a whole. airspace can lower the chance that builds and tests pile up, but it cannot promise that the machine never runs out of memory.

For what to do after a job was killed, see [Troubleshooting](page:troubleshooting).
