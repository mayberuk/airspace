## What is on by default

airspace sets per-job memory limits when the kernel allows it. A command with `--memory` is limited based on the size you give it. Jobs with no stated size get a ceiling.

By default, `memory.mode` is `hold`: when memory is short, new jobs wait. airspace never stops or pauses running work for this. When no job runs, the first one starts. [Enforce mode](#switch-to-enforce) can also stop jobs. Limits on all airspace work together are on [Machine limits](page:limits).

## Limits need cgroup enforcement

Per-job limits require Linux control groups (cgroups). In advisory mode, a queued command with `--memory` waits until airspace can set its limit.

Check which mode you are in:

@cmd(status)

The first line says `advisory` when it is. The doctor command gives the state and the reason:

@cmd(doctor)

Besides a system that does not allow it, airspace stays advisory when configured to, or while another scheduler it is set to yield to is running.

## State a size for one command

@cmd(run-mem)

The limit is the size you state plus a margin, and never more than the machine's memory less what your profile keeps free. The job gets no swap. If the kernel kills the job at its limit, it kills the group together. The command exits with code 71 and airspace does not retry it. The message names the limit and, when a larger size would help, says so.

`--mem` states the same size. With no daemon, or inside another airspace job, airspace cannot set the limit: it refuses `--memory` there, while `--mem` prints a warning and runs the command without a limit.

## Jobs with no stated size

The default ceiling for a command without `--memory` or a shard whose step states no memory is 60% of RAM. If the memory kept free leaves a smaller positive amount, airspace uses that amount. A job limited by this ceiling can use up to 8 GiB of swap.

**The ceiling is per job, and nothing adds them up.** Two jobs under their own ceilings can together use more memory than the machine has.

To change the ceiling for jobs started afterwards:

@cmd(memory-ceiling)

To remove the ceiling for new jobs:

@cmd(memory-ceiling-off)

The [limits for enforce mode](#switch-to-enforce) still apply. If the kernel kills a job at the ceiling, it exits with code 71. The message gives the ceiling, the peak memory and how to state a size. airspace does not retry a shard killed at the ceiling.

A kill because the whole machine ran out of memory is different, and the message says so. A kill by systemd-oomd, the systemd service that ends processes under memory pressure, can exit with code 70 and no memory message.

## A size on a gate step

A step in `airspace.toml` can state two sizes:

```toml
request = { memory = "2GiB" }
limit = { memory = "4GiB" }
```

`request` is what a shard normally uses. The scheduler takes it as the lowest estimate. `mem` is another name for it. `limit` is the most a shard may use: the kernel kills a shard that reaches it. After you add them, run the gate again. For a gate named `unit`:

@cmd(gate-unit)

A shard with a `request` and no `limit` has no per-job limit outside enforce mode.

## Estimates

airspace keeps the peak memory of past runs and estimates the next one from them, with a margin on top. A job with no history gets a default estimate. History belongs to the repository, so a second clone uses what the first learned. The settings for this are under `[memory]` on [Machine settings](page:machine-config).

The history report suggests a `request` and a memory `limit` for each step that has run at least 10 times:

@cmd(report-json)

## Switch to enforce

Review the decisions airspace recorded on your work before you switch:

@cmd(report)

To start enforcing:

@cmd(memory-enforce)

The change takes effect without a restart. airspace can now also stop a job under memory pressure. Its decisions also apply in advisory mode. In this version, enforce mode does not apply a profile's `memory` limit to starts.

When airspace can set cgroup limits, it uses the following limits for new jobs. A limit based on a stated size or an estimate includes a margin and is bounded by machine memory minus the memory kept free.

| Job | Memory limit | Swap |
|---|---|---|
| Command with `--memory` | Stated size plus margin | None |
| Shard whose step states a memory request and no limit | Estimate plus margin | None |
| Shard whose step states a memory limit | That limit | None |
| Job with no stated size, ceiling off | Estimate plus margin | None |
| Job with no stated size, ceiling on | Lower of the estimate-based limit and the ceiling | Up to 8 GiB if the ceiling sets the limit, including a tie. Otherwise none. |

Commands with `--no-preempt` and steps without `rerunnable = true` are exempt from pressure stops. A single command stopped this way exits with code 76. A confirmed stop can return a shard to the queue, up to the configured retry limit.

To go back to the default:

@cmd(memory-hold)

To record decisions and act on none:

@cmd(memory-shadow)

Outside enforce mode, a job with neither a stated limit nor an applicable ceiling gets no memory or swap limit from airspace.

## What airspace does not limit

airspace limits only jobs it started. A coding agent's own memory, its helper servers, your browser and your editor are not airspace's to limit. Resource setup and teardown scripts get no ceiling, and a process that a command moves into another control group leaves the limit.

For those, use what your system offers: `systemd-run` can start a program with its own limits, and systemd-oomd can act on the machine as a whole. airspace can lower the chance that builds and tests pile up, but it cannot promise that the machine never runs out of memory.

For what to do after a job was killed, see [Troubleshooting](page:troubleshooting).
