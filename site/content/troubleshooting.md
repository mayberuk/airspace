## Freeze: the machine stops responding when agents run tests

**Confirm.** Look at what is running through airspace:

@cmd(status)

Heavy processes that are missing from that list started outside the queue.

**Cause.** Each heavy tool sizes itself as if it had the machine to itself. By default, airspace holds new jobs when memory is short. It does not stop running work, and it does not see work that started outside it.

**Fix.** [Connect every agent](page:agents) to the queue. Lower what airspace may take with a [machine limit](page:limits), and set [memory sizes](page:memory). airspace cannot guarantee a responsive machine.

## Out of memory: a job was killed, exit 71

**Confirm.** The exit code is 71 and the reason begins `memory_cap:`, followed by text such as "the kernel killed this run for memory" and the limit that applied.

**Cause.** The kernel killed the job for memory. The reason says whether it hit its stated limit, a `limit` set in `airspace.toml` or by the request, the ceiling for jobs with no stated size or an estimate-based limit in enforce mode. It can also say the job was killed before it reached its limit.

**Fix.** If a command hit its own limit and can safely use more memory, state a larger size:

@cmd(run-mem)

For a gate, [change the step's memory request or limit](page:memory#a-size-on-a-gate-step). If the machine ran out of memory, run less at once.

## Flaky under load: tests fail in a gate and pass alone

**Confirm.** By default, when a parallel shard fails, the guard can split it into smaller groups and retry individual tests alone. Look on the error stream for a `guard` line containing `alone → passed`.

**Cause.** Tests share a port, database, temporary path or global state, or your code has a real race.

**Fix.** Give each part its own copy of the shared thing in [`airspace.toml`](page:gates). Review any [serial-lane proposals](page:gates#serial-lane) printed by the guard. To run the gate and write its proposals to the serial lane:

@cmd(gate-guard-write)

## A job waits and nothing seems to run

**Confirm.** Ask why, with the id from the queue message:

@cmd(why)

<a id="wait-record-example"></a>

@capture(why)

**Cause and fix.** Find the reason in this table.

| Reason | What it means | What to do |
| --- | --- | --- |
| `cpu` | Fewer threads are idle than the job needs at least. Also: jobs start one at a time, or the most jobs at once are running. | Wait, or ask for fewer threads. |
| `memory` | Not enough memory is free, the profile's memory limit is reached, or airspace cannot set the requested `--memory` limit. | Wait for memory, raise the [limit](page:limits), or run the doctor command to find out why limits are unavailable. |
| `resource:<name>` | A shared resource, or its block of ports, is full. | Wait, or adjust the [resource configuration](page:gates#with-a-database-and-ports). |
| `profile` | The active profile's CPU limit, kept processors or new-work rule holds it. | @cmd(profile-use) |
| `hold` | New starts are held. | @cmd(release-starts) |
| `held` | It would fit without threads held for a named purpose. | Wait, or release it with @cmd(release-hold). |
| `gate_limit` | It reached its gate's thread limit, or the limit given to its run or gate. | Wait, or raise the thread limit with @cmd(limit-gate). |
| `pressure` | The disk is stalled, or memory is short and under pressure. | Wait. |
| `start_burst` | A large or unfamiliar job just started and is not yet measured. | Wait. |
| `age_limit` | An older job has waited long and gets the free threads, ports or resource first. A narrower job can wait here while threads are idle. | Wait. |
| `reconciling` | The daemon restarted and is taking stock. | Wait. |
| `engine_busy` | With no daemon, another command holds the scheduler. | Start the daemon. |
| `not_attached` | No caller attached to an admitted job. | Attach, or submit again. |

Each record also carries one line that says what is short and which level set the limit. These are the shapes to look for. `P` is the profile, and `J` is a job.

| The line says | Meaning |
| --- | --- |
| `needs 4 CPUs; the P profile allows 2` | The job's lowest thread count is over the profile's CPU limit. It may name a profile it fits in. |
| `the P profile allows 8GiB, 7GiB in use` | The profile's memory limit leaves too little for this job. |
| `processor pressure is 31.0%, over the 25% that counts as crowded` | Jobs start one at a time until pressure falls. |
| `the processor use of job J cannot be read` | Jobs start one at a time until it can. |
| `4 jobs is the most at once here` | `cpu.max_jobs` is reached. |
| `the disk is stalled` | A second job that is heavy or of unknown size waits while one is still running. Such starts are at least 10 s apart. |

The figures above are examples of the wording, not measurements.

## The command ran without a queue

**Confirm.** A single command printed a one-line note on the error stream. This prints `airspace off` when no daemon answers:

@cmd(status-line)

**Cause.** No daemon answers. A single job then runs directly, without kernel limits. A gate runs inside the client, also without them, only if a daemon has never used the state folder. Once one has, the gate is refused with exit code 69 and `daemon_owned`.

**Fix.** Check the service, then start it:

@cmd(service-status)

@cmd(service-start)

To refuse to run without the queue:

@cmd(run-strict)

## The hook did nothing

**Confirm.** Claude Code ran the command exactly as typed.

**Cause.** `aspc` is not on `PATH`, the program is not on the heavy list, the command is in the background or uses a heredoc, or routing is switched off.

**Fix.** Check the [cases the hook leaves alone](page:agents), or put airspace in front yourself. A `heavy` list in [machine settings](page:machine-config) replaces the built-in one.

## A test's container ignores the limits

**Confirm.** A test starts a container through a Docker daemon, and the machine uses more than your [limits](page:limits) allow.

**Cause.** The container runs under the Docker daemon, not under the job that asked for it. No airspace limit reaches it.

**Fix.** Give the container its own limits where the test starts it, for example with Docker's `--cpus` and `--memory` options.

## Upgrade refuses to start

**Confirm.** Run it and read the exit code:

@cmd(upgrade)

**Cause and fix.** Code 64 can mean no program is set up to hold back CI (continuous integration) jobs. On a machine with no CI runners only:

@cmd(upgrade-no-ci)

Code 75 means it was not safe in time, or another upgrade is running; try again later. Code 65 means the new version's files are damaged. It also refuses to run inside an airspace job. See [install layout and upgrade](page:contract#install-layout-and-upgrade).

## The dashboard refuses changes

**Confirm.** The dashboard will not accept an action.

**Cause.** The browser's sign-in session may have expired, or the token was replaced. Submitting arbitrary jobs and changing dashboard settings require the local client.

**Fix.** Print the token on the machine running airspace and paste it into the dashboard:

@cmd(dashboard-token)

See [the dashboard](page:dashboard) for access from other devices.

## Timeout: a command stops before it finishes

**Confirm.** Exit code 124 means a gate's deadline passed. The deadline counts the time in which a job of the gate is running, not time spent waiting. Gate parts and your agent's tool have separate time limits.

**Fix.** For a gate deadline, allow more time on your next run:

@cmd(gate-deadline)

If the client disconnected, check the request before submitting again:

@cmd(attach)

## Exit codes worth knowing

| Code | Meaning |
| --- | --- |
| 1 | A test or build failed. |
| 69 | The daemon could not be reached. |
| 71 | Stopped for a resource such as memory. |
| 72 | The outcome is unknown; attach again, do not restart. |
| 75 | Not accepted yet or still queued; the error line says which. |
| 76 | A single job was stopped because the machine was under pressure. |

A command's own status can match these; see the [full table](page:contract#exit-codes).
