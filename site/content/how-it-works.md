airspace is a Linux scheduler for builds and tests. A daemon, `airspaced`, holds one queue for your account. The command-line client, `aspc`, sends it work.

## Why a fixed number of workers is wrong

A test runner or build tool often picks its worker count from the size of the machine. That works when it runs alone. When several agents share the machine, each one picks the same number without knowing about the others, and together they ask for far more than the machine has.

A low fixed cap has the opposite problem. It leaves processor (CPU) cores unused when only one agent is working. It also limits only the tool it is set on: several capped tools still add up, in threads and in memory.

airspace decides at the moment a job could start, from what the machine is doing then.

## What airspace measures

- **Idle threads.** How many hardware threads are busy, averaged over a short window. A few are kept as headroom for your desktop. A job that just started counts against the idle threads before its own use shows up.
- **Free memory.** How much memory is still available, less a margin kept for the desktop.
- **Memory pressure.** The Linux measure of how long processes stall while waiting for memory, called pressure stall information.

Idle threads decide when processor work starts. By default the memory decisions are recorded and not acted on. [Memory limits](page:memory) says what is enforced and how to change it.

## A job from submission to result

A job is either one command or a shard. A shard is one part of a test or build step that has been split up.

1. You submit one command:

   @cmd(run-test)

   Or you submit a gate, a named set of steps declared in the repository:

   @cmd(gate-unit)

2. The daemon records the job and puts it in the queue. A gate becomes its steps, and a step may become several shards. A step waits for the steps it needs.
3. The job starts when enough threads are idle, the resources it uses are free, and no hold or profile rule keeps it back.
4. It runs as its own process group. A single command gets your working directory, environment and input and output. A shard writes to a log file and receives a smaller environment, described on [Test gates](page:gates#what-a-shard-receives).
5. You get the result. A single command exits with its own status. A gate reports each step and shard, and prints the logs of the failed ones. A finished gate's result is kept for a while.

## How threads are shared

Each job asks for a number of threads or a range:

@cmd(run-threads)

The scheduler grants a number from what is idle. A shard is told that number. With control group (cgroup) enforcement, the grant also sets the job's processor weight. A weight decides the share under contention. It is not a hard ceiling.

The queue is ordered by taking turns, and a profile can put a client or a repository in a higher or lower priority class. A smaller job may start ahead of a large one that does not fit yet. That could starve the large job, so after it has waited past an age limit, airspace stops letting others jump ahead and gives it the first claim on what frees up.

## Every wait has a recorded reason

A queue with no explanation looks like a hang. So airspace records why each job waits: not enough idle threads, a full resource, a hold, a profile, a gate's thread limit, and others. Ask for all the waits of one request:

@cmd(why)

This view shows the host, what is running and what is queued:

@capture(status)

The host in this capture runs in advisory mode, where airspace sets no memory limits.

## The daemon and its two services

airspace runs as two systemd user units. `airspace.service` is the daemon. `airspace-jobs.service` holds the process groups of the jobs. It needs systemd 254 or later.

They are separate so that restarting or upgrading the daemon does not take the jobs down with it. Running jobs keep running, and the next daemon takes them over. The daemon records each job before starting it, so a restart does not start one twice.

Queued work runs after a restart when its launch inputs were kept. The daemon keeps them in secret memory held by systemd, not on disk. After a reboot, or when they could not be kept, that work ends and asks you to submit it again. The status and doctor commands say which applies.

## When no daemon is running

- A single command runs directly and unmanaged, and `aspc` prints a one-line note.
- A gate runs inside the `aspc` process itself, in advisory mode. This works only if a daemon has never used the state folder. Once one has, the gate is refused with exit code 69 and `daemon_owned`.
- Holds, releases and thread limits need a daemon and exit 69.
- If a daemon was running since the last boot, a submission first waits a while for it to come back.

To refuse any fallback, pass `--no-local`.

## What airspace will not touch

airspace runs without root. It signals and limits only the processes it started. It does not stop your editor, your browser or an agent's own process. Work you run outside it still counts in the measured load.

## Profiles and holds

A profile says how much of the machine airspace may use: which cores to leave free, how many threads it may hold, how much memory to leave, and whether new work may start. Switch for a set time, and it returns to the default afterwards:

@cmd(profile-for)

A hold keeps threads free for something airspace does not run, such as a video call, or stops new starts altogether:

@cmd(hold-threads)

Running work is never stopped by a hold.
