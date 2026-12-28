---
name: airspace-status
description: Explains what the airspace scheduler is doing, why work is waiting and why a job failed — reads aspc status, queue and why output, explains each wait reason, and names the active profile, holds and gate limits. Use when a routed command seems stuck or when asked why a build or test is queued or slow, what airspace is running, or how busy the machine is.
---

# Read airspace status and explain waits and failures

airspace runs agent builds and tests on the host's measured idle capacity and records every wait
with its reason. This skill is for reading and explaining. It does not steer the scheduler.

## Read

| Command | Shows |
|---|---|
| `aspc status` | Host use, active profile, holds, enforcement, running jobs, queue summary, the serial lane of the repo at cwd, versions |
| `aspc status --json` | The short status as one object: each list cut to 20 rows, `facts.totals` has the full lengths |
| `aspc status --section queued` | Every row of one list: `running`, `queued`, `gates` or `serial` |
| `aspc status --json --full` | The whole status object. It can be large; prefer `--section` |
| `aspc queue` | Ordered queue: position, id, kind, repo, step, shard, waiting since, reason |
| `aspc why ID` | How a finished request ended, then every wait record, with reason, queue depth and utilisation |
| `aspc status --line` | One short line, safe to call anywhere; `airspace off` means no daemon |
| `aspc top` | Live board; `aspc top --once` prints one frame |
| `aspc report` | The last week: gates, hourly use, held windows, waiting added per day, slowest units |

`aspc report` reads the state directory directly and works with no daemon. For a request id you
do not have, take it from `aspc queue`, or from the `aspc: <id> queued` line the caller printed.
Use `--json` when you need to quote a number.

## A long wait

A routed command prints a line starting with `aspc: ID queued` to standard error and produces no
output on stdout while it waits.

Waiting is normal. airspace starts a job when the machine has room, and records why it waits.
Do not start the work again and do not cancel it because it is waiting. Ask why with its id,
tell the person the reason, and go on with other work.

A tool timeout does not mean the job failed. Use `aspc why ID` to check what happened and
`aspc attach ID` to reconnect promptly and follow the same request. For long work, use the
client's option to run the tool in the background when available.

## Wait reasons

| Reason | Meaning |
|---|---|
| `cpu` | Fewer CPUs are free than the job's minimum, the profile's CPU limit is in use, processor pressure counts as crowded so jobs start one at a time, or the most jobs allowed at once already run |
| `memory` | The memory rule (`hold`, the default, or `enforce`) or the profile's memory limit has no room for the job, or a stated memory limit cannot be set |
| `resource:<name>` | A pool, a capacity or a port block is full |
| `profile` | The active profile's CPU limit, kept CPUs or `new_work` policy holds it |
| `hold` | New starts are held |
| `held` | It would fit without the threads held for a named purpose |
| `gate_limit` | A limit of its gate or request is reached: `aspc limit`, or the `--cpus` or `--memory` it was submitted with |
| `pressure` | Memory pressure paused new starts, or the disk is stalled. Running work goes on |
| `start_burst` | A large or unknown start is still unobserved, so the next start waits for its measured use |
| `age_limit` | An older entry past the backfill age limit gets first claim, so narrower jobs wait too |
| `reconciling` | The daemon is restarting and re-adopting work |
| `engine_busy` | Another in-process engine holds the state directory lock |
| `not_attached` | A `run` job was admitted and no caller supplied its stdio in time |

The wait's `detail` line names the figures and the level that set them, such as the profile. Quote it.

A step waiting for the steps it `needs` is not queued and has no wait record.

In `aspc status --json`, each queued entry has a `need` object: `kind`, `name`, `need`, `free`,
`total`, and when known `holder` (the request holding the resource) and `eta_ms`. Quote it to say
what is short, by how much, and who holds it.

## Profile, holds and gate limits

Name these whenever you explain a wait; they are the usual cause of a wait with idle CPU.

- Profile: `profile.name` in `aspc status --json` (`mode` carries the same name), or the
  `· <profile>` segment of `status --line`. `aspc profile show` lists its settings: `cpu`,
  `memory`, `keep_free`, `keep_cpus`, `new_work` and `priority`. `source` is `default` or `set`; a set profile
  with an `until` returns to the default at that time. `desk` is built in and is the default.
- Holds: `holds.starts` (every new start waits until released or its `until`) and `holds.threads`
  (each has a `purpose`, a thread count and an `until`; those threads are kept out of use). Running
  work is never stopped by a hold.
- Gate limits: each entry of `gates` carries `limit`, the most threads its running shards may hold
  together, null when none. Shards over the limit wait with `gate_limit`.

Say who set it when you know it, and when it ends.

None of these limits reaches a container that a job starts through a Docker daemon. Say so when a
test's container uses more than the limit.

## Explain

1. Get the request's wait reason from `aspc why ID` or `aspc queue`.
2. Name the cause using the table and, for `cpu`, `resource` and `memory`, the `need` figures.
3. Say when it should clear: `eta_ms`, a hold's or profile's `until`, or the holder finishing.
4. Offer the commands that would change it, and stop there.

## A failed or lost job

Run `aspc why ID` before reading logs. For a finished request it starts with the cause in one
sentence, then the exit code, the run folder, a gate's failed shards and the log path. `--json` puts
this in `finish`.

Exit 72 (`outcome_unknown`) means the caller lost contact and the outcome is not known. It does not
mean the job failed. Attach again with the same token,
`aspc attach --submission-token TOKEN`, or with the id, `aspc attach ID`. Do not start the work
again.

## Do not steer unless asked

Never run `aspc profile use`, `aspc hold`, `aspc release`, `aspc limit`, `aspc config set` or
`aspc cancel` on your own to make work go faster. Each changes what the person's machine does for
everyone. Run one only when the person asked for that change; name the exact command, then run it.
A wait is information to report, not a fault to clear.
