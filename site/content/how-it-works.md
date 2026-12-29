airspace is a Linux scheduler for builds and tests. A daemon, `airspaced`, holds one queue for your account. The command-line client, `aspc`, sends it work.

## Why a fixed number of workers is wrong

A test runner or build tool often picks its worker count from the size of the machine. That works when it runs alone. When several agents share the machine, each one picks the same number without knowing about the others, and together they ask for far more than the machine has.

A low fixed cap can leave processor (CPU) cores unused when only one agent is working. It applies to one tool at a time, so several capped tools still add up in threads and memory.

airspace decides at the moment a job could start, from what the machine is doing then.

## What airspace measures

- **Idle threads.** How many hardware threads are busy, averaged over 2 seconds. What a job used stops counting once the job has ended and none of its processes is left. A few threads are kept free for your desktop.
- **What each job really uses.** A new job is charged the threads it was granted and does not use yet, in full for 4 seconds, falling to nothing at 6. After that only its measured use counts. A shard of a [test gate](page:gates) whose test files have all been measured before can be charged what they used then. A job that sleeps does not keep threads reserved.
- **Free memory.** How much memory is still available, less the memory kept free for the desktop.
- **Memory pressure.** The Linux measure of how long processes stall while waiting for memory, called pressure stall information.
- **A stalled disk.** Tasks blocked on the disk, time spent waiting for it, and late memory samples.

These figures only decide when work starts. airspace never stops, pauses or kills running work to make room. A job still ends if you cancel it, if it passes a memory limit or a time limit, or under the [enforce memory mode](page:memory#switch-to-enforce) if you turn it on.

While the disk is stalled, a second job that is heavy or of unknown size waits while one is still running, and such starts are at least 10 seconds apart. While processor pressure is high, jobs start one at a time, and no setting changes that number.

With the memory mode at `hold`, the default, a job of unknown memory use starts only after the one before it has been watched for a little over 2 seconds. A job's memory use stays unknown until airspace has 40 recorded runs of its kind, even when its step states a size. So the first gates of a project start their jobs one after another, although threads are free.

## A job from submission to result

A job is either one command or a shard. A shard is one part of a test or build step that has been split up.

1. You submit one command:

   @cmd(run-test)

   Or you submit a gate, a named set of steps declared in the repository:

   @cmd(gate-unit)

2. The daemon records the job and puts it in the queue. A gate becomes its steps, and a step may become several shards. A step waits for the steps it needs.
3. The job starts when enough threads are idle, the resources it uses are free, and no hold, profile rule, [limit](page:limits) or disk stall keeps it back.
4. It runs as its own process group. A single command gets your working directory, environment and input and output. A shard writes to a log file and receives a smaller environment, described on [Test gates](page:gates#what-a-shard-receives).
5. You get the result. A single command exits with its own status. A gate reports each step and shard, and prints the logs of the failed ones. A finished gate's result is kept for a while.

## How threads are shared

Each job asks for a number of threads or a range:

@cmd(run-threads)

The scheduler grants a number from what is idle. A shard is told that number. With control group (cgroup) enforcement, the grant also sets the job's processor weight. A weight decides the share under contention. It is not a hard ceiling.

The queue is ordered by taking turns between requests. airspace does not divide the machine into equal shares. A profile can put a client or a repository in a higher or lower priority class. A smaller job may start ahead of a large one that does not fit yet. That could starve the large job, so after it has waited past an age limit (10 minutes by default), it gets the first claim on the threads it needs. Until enough are free, jobs behind it wait, even narrow ones that would fit.

## Idle threads while work waits

Few threads should be idle while a job waits for one. The aim is less than 5% of the machine's thread time. By airspace's own counts, the runs measured on 29 December 2026 did not reach it:

| Run | Old count | Corrected count |
| --- | --- | --- |
| Benchmark | 20.06% | cannot be worked out: its records were deleted |
| Separate run | 18.5% | about 14 to 19%, rebuilt from saved records |

The count changed because the old one, an average over 2 seconds, shows a job that has just started as idle threads and a job that has just ended as busy ones. [How it is measured](https://github.com/mayberuk/airspace/blob/main/docs/measurement-missed-starts.md).

## Every wait has a recorded reason

airspace records each wait, from too few idle threads to a database already in use. [Look up a job's waits](page:troubleshooting#a-job-waits-and-nothing-seems-to-run).

## The daemon and its two services

airspace runs as two systemd user units. `airspace.service` is the daemon. `airspace-jobs.service` holds the process groups of the jobs. It needs systemd 254 or later.

They are separate so that restarting or upgrading the daemon does not take the jobs down with it. Running jobs keep running, and the next daemon takes them over. The daemon records each job before starting it, so a restart does not start one twice.

Queued work runs after a restart when its launch inputs were kept. The daemon keeps them in secret memory held by systemd, not on disk. After a reboot, or when they could not be kept, that work ends and asks you to submit it again. The status and doctor commands say which applies.

## When no daemon is running

- A single command runs directly and unmanaged, and `aspc` prints a one-line note.
- A gate runs inside the `aspc` process itself, in advisory mode. This works only if a daemon has never used the state folder. Once one has, the gate is refused with exit code 69 and `daemon_owned`.
- Holds, releases and thread limits need a daemon and exit 69.
- If a daemon was running since the last boot, a submission first waits a while for it to come back.

To require the queue, use `--no-fallback` for a single command or `--no-local` for a gate.

## What airspace will not touch

airspace runs without root. It signals and limits only the processes it started. It does not stop your editor, your browser or an agent's own process. Work you run outside it still counts in the measured load.

## Profiles and holds

A profile says how much of the machine airspace may use: which processors to leave free, how many CPUs and how much memory its jobs may use together, and whether new work may start. See [Machine limits](page:limits). Switch for a set time, and it returns to the default afterwards:

@cmd(profile-for)

A hold keeps threads free for something airspace does not run, such as a video call, or stops new starts altogether:

@cmd(hold-threads)

Running work is never stopped by a hold or by a profile switch.
