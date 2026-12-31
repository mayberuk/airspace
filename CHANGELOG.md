# Changelog

This file follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

The first release will hold:

- `airspaced`, a Linux scheduler that runs builds and tests as graphs of shards on the host's idle
  capacity and records why each one waits
- `aspc`, the command-line client, with a local fallback for some commands when no daemon runs
- profiles that set how many CPUs and how much memory airspace may use
- CPU and memory requests and limits for gate steps, and limits for a run or a gate
- steps with `grow = true`, whose parts start with few threads and take on more while they run, with
  a pytest add-on that adds pytest-xdist workers
- test times read from a report, to share test files between shards
- install, upgrade and roll back as two systemd user units
- a web dashboard protected by a token
- a Claude Code plugin that routes heavy commands through `aspc`
- a one-line install script that checks the download before it runs it
- `aspc setup`, which checks the machine, asks plain questions and shows every step first
- `aspc mcp`, an MCP server that is read only unless you allow it to submit jobs
- a plugin marketplace named `airspace`, to install the Claude Code plugin from this repository

### If you are upgrading an earlier build

Changed:

- The memory rule is on. `memory.mode` is now `hold` by default: a new job waits while memory is
  short, and running work is never stopped. `aspc config set memory.mode shadow` only records.
- With `hold`, jobs airspace has measured fewer than 40 times start one at a time, a little over
  2 seconds apart, so a project's first gates are slower than later ones.
- A gate's `--deadline` now counts only the time one of its jobs is running, not the time it waits.
  A gate that the old version accepted still counts from its submission.
- `cpu.window` defaults to 1 s, not 10 s.
- `cpu.start_charge` defaults to 1 s, not 10 s. The charge fades to nothing at 1.5 s.
- Memory pressure pauses starts, or stops a job in `enforce`, only while less than a third of RAM is
  available, or less than `memory.desktop_cushion` when that is more. A memory limit on a control
  group around the jobs counts in the same way.
- On btrfs with Linux 6.11 or later, the temp folder of each job and of each gate is a subvolume of
  its own, so that jobs do not wait for each other's file system locks. A rename or hard link
  between one and any other folder, `{gatedir}` too, fails with `EXDEV`: copy the file instead.
- A job is counted by the CPUs it uses, not by the threads it was granted, once its start charge has
  faded.
- When a job ends, airspace looks for the next start at once, not at its next sample.
- The shards of a gate step start longest first, with those for serial files last. A file that is to
  be timed on its own still gets its own shard when the shard limit leaves room for one, and no longer
  starts before longer ones.
- The CPUs of a job that has ended are free as soon as none of its processes is left, not once
  `cpu.window` has passed.
- A finished job's temp folder is deleted in the background, so a large one does not delay other
  starts and `aspc` requests.

New:

- A guard holds new heavy jobs while the disk is stalled (`[disk]` in `machine.toml`).
- `cpu.max_jobs`, `cpu.crowded` and `memory.heavy` in `machine.toml`.
- `cpu`, `memory` and `keep_free` in a profile. `aspc profile use` takes `--cpu` and `--memory`.
- `--cpus` and `--memory` on `aspc run` and `aspc gate`.
- `request`, `limit` and `report` on a step in `airspace.toml`.
- Tasks and size limits on replies in `aspc mcp`.
- `aspc report` shows a second, corrected count of idle time and missed starts beside the first. The
  first counts the CPUs of jobs that have just started as idle for up to `cpu.window`. The second
  counts what was idle between two samples, for the wait that was on at the first of them.
  Both also count waits for a thread under the profile's CPU limit, as `cpu`.

Old names still work: `--mem` (`--memory`), a step's `mem` (`request.memory`), `max_threads`
(`cpu`), `margin` (`keep_free.memory`) and `cpu.headroom_threads` (`keep_free.cpu`).

Before you go back to an earlier version, remove the new keys from `machine.toml` and
`airspace.toml`: it refuses a file with a key it does not know.
