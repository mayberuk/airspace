Several good tools solve parts of this problem. This page helps you choose, including choosing something else.

## Who should not use airspace

- **You work on macOS or Windows.** airspace runs on Linux only.
- **One lock or worker cap is enough for you.** If only one heavy command should run at a time, `flock` does that. If your test runner's worker setting keeps the machine usable, keep it.
- **You need several machines.** airspace schedules one machine.

The tables are based on each project's own linked documentation; none of these tools was run or measured. See [how this was checked](#how-this-was-checked).

## Tools for agent commands

| Tool | What it is | What it does that airspace does not |
|---|---|---|
| [Takt](https://takt.now/overview/) | A shared job queue for coding agents, with memory protection and a server for the Model Context Protocol (MCP) | Runs on Linux, macOS and Windows. Sends jobs to other machines. On Linux, holds all jobs within one memory budget that the system enforces. Gives each shipped job its own checkout. |
| [Robosled](https://github.com/robosled/robosled) | A wrapper that starts each command when there is memory for it, with no daemon | Runs on macOS and on Windows Subsystem for Linux 2 (WSL2), as well as Linux. Needs no background service. Learns the memory each command needs and schedules by memory, not processor (CPU). Can send commands to your own other machines. |
| [Sluice](https://josegarrido.dev/en/sluice-shared-queue-so-your-agents-stop-repeating-tests/) | A Linux queue for agents' checks, with an MCP server and stand-in commands for agents that only have a shell | Reuses the result of an identical check on the same file tree, so it does not run twice. |
| [turnstile](https://turnstile.marginalutility.dev) | A memory-aware gate for builds and tests on macOS | Runs on macOS, with a menu bar app. Needs no setup in each project. Merging duplicate runs: not checked. |
| [xq](https://claudepluginhub.com/marketplaces/freddi-kit-xq) | A build queue for one Mac, described by its author as experimental | Lends Xcode simulators to one job at a time. |

## General tools

| Tool | What it is | What it does that airspace does not |
|---|---|---|
| [GNU sem](https://www.gnu.org/software/parallel/sem.html) | Part of GNU Parallel | Not checked: the page did not load when we tried. |
| [pueue](https://github.com/Nukesor/pueue) | A queue for long-running commands, with a background service | Runs on Linux, macOS and Windows. Pauses and resumes tasks. Keeps the queue on disk and restores it after a crash. |
| [flock](https://man7.org/linux/man-pages/man1/flock.1.html) | A file lock for shell scripts | Needs no daemon and no project file: wrap a command and it waits for the lock. |
| [systemd-run](https://www.freedesktop.org/software/systemd/man/latest/systemd-run.html) | Starts a command in a temporary systemd unit | Sets properties of that unit, and can start commands on a timer or a file change. |
| [nextest test groups](https://nexte.st/docs/configuration/test-groups/) | A setting of a Rust test runner | Limits how many tests of a chosen group run at once, down to single tests inside one run. |
| [pytest-xdist](https://pytest-xdist.readthedocs.io/en/stable/distribution.html) | A pytest plugin that runs tests in several processes | Spreads individual tests over worker processes inside one pytest run. |
| [Turborepo](https://turborepo.com/docs/reference/run) | A task runner for repositories with many packages | Caches task results, locally and remotely, and runs only the packages affected by a change. |
| [Nx Cloud](https://nx.dev/docs/features/ci-features/distribute-task-execution) | Distributed task running for continuous integration (CI) | Spreads tasks over several machines, fitting them by the processor and memory use it recorded. |
| [Bazel remote execution](https://bazel.build/remote/rbe) | Remote builds and tests for Bazel | Runs build and test actions on many machines. |

## How this was checked

Checked on 26 December 2026. What is said about each tool comes from that project's own page or manual, linked in its row. **None of these tools was run or measured.** "Not checked" means we could not confirm a point. The order of the rows is not a ranking. If something here is wrong or out of date, please open an issue in the [airspace repository](https://github.com/mayberuk/airspace/issues). Corrections are welcome.

## What airspace adds

We did not find these in the pages we read:

- **Splitting a test gate across idle cores.** The test runners above run tests in parallel. airspace splits a step into shards and starts them as threads are idle on the whole machine, counting what every other agent is doing. See [How it works](page:how-it-works).
- **Re-running a failure alone and keeping a serial lane.** A unit that fails beside others is run again by itself. One that passes alone can go into a committed list of tests that run without company. See [Test gates](page:gates#serial-lane).
- **A database or port block for each shard.** You declare the resource once, and airspace leases it to the shards that use it.

That is a statement about the pages we read, not proof that no tool can do it.

## Using them together

airspace runs commands, so your test runner stays. A step can call pytest, nextest, Turborepo or Bazel, and airspace decides when it starts and how many threads it is told it has:

@cmd(run-pytest)

@cmd(run-test)

A runner that starts its own workers does not read that number by itself. Pass the `{threads}` placeholder to its worker option in the step's command.

`flock` still helps for a lock that has nothing to do with scheduling, and `systemd-run` for limits on programs airspace did not start.
