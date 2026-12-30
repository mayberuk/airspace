# Idle threads while work waits

airspace should leave few processor threads idle while a job waits for one. This page defines how that
is measured, and the limit a run has to meet: **less than 5%**.

The figure comes from the kernel's counters, not from airspace. airspace keeps a count of its own,
the corrected count below. It has to agree within 1 percentage point. When it does not, the figure
from the kernel's counters decides.

## Results

| Run on 29 December 2026, build f685006 | Old count | Corrected count | Outside airspace |
|---|---|---|---|
| Benchmark, 8 rounds | 20.06% | cannot be worked out: its records were deleted | not measured |
| Separate run, 8 rounds | 18.5% | about 14 to 19%, rebuilt from saved records | not measured |

The shares are of all 32 threads. Both runs fail the limit by either count known. The separate run
used control groups and a start charge of 2 s, not the default of 4 s at that time, and its figures
leave out its warm-up rounds. Both old counts were recorded by a build that counted only waits with the reason
`cpu`, not those for a thread under the profile's CPU limit (see Waiting below).

The count changed because the old one took free threads from an average over 2 seconds, which shows a
job that has just started as idle threads and a job that has just ended as busy ones.

The rebuilt figure is approximate. The saved records hold the averaged free threads as whole numbers
about four times a second, stamped to the second, and each job's start, end and total processor time.
The recount takes a job's use as constant over its life. A job waited for a thread for 198 s of the
rounds. For 32.5 s of that (16%) there are no records of free threads, because the daemon gave no
answer for 1.8 to 16 s at a time. In the same moments it took its own samples late and started almost
nothing. Without that time the old count is 16.9%, not the recorded 18.5%, and the corrected one is
14.0%. With it, worked out from the jobs' own use and 2.0 threads of other work, the average of those
rounds, the corrected one is 18.9%.

## What is measured

**Machine.** 32 processor threads, all of them counted. The default profile keeps 2 of them free, so
airspace may use 30.

**Idle.** Every 0.25 s, the interval at which airspace itself looks for a start, a sampler reads the
`cpuN` lines of `/proc/stat`. For each thread, the idle part of a step is the growth of `idle` plus
`iowait`, divided by the growth of the first eight columns (`user` to `steal`). A thread whose counters
did not grow counts as busy. The idle parts of all threads are added up, and the 2 threads kept free
are taken off. What is left counts in whole threads, rounded down and never below 0, because a job
needs at least one whole thread.

**Waiting.** A step counts only for the time in which at least one job waited for a thread. That comes
from airspace's own wait log, `waits.jsonl`: from a job's `wait` row for a thread until its next
`admit` or `leave` row or a `wait` row for something else. Two kinds of row are for a thread:

- The reason is `cpu`. A job held because its CPU limit cannot be set also has that reason. It is left
  out, because it waits for no thread.
- The reason is `profile` and the detail is `NAME: need N, M free`, with M below N: the job would start
  if more of the threads that the profile allows were free. Other `profile` waits are left out. They
  are for a job wider than the profile allows, or for new work that the profile holds, logged as `NAME holds new work`.

**Span.** From the first sample, taken before the daemon starts, to the last row of
`utilisation.jsonl`. Warm-up rounds are included. Waits after that row are in none of the counts.

**Formula.** With `idle` the whole idle threads of a step and `waited` the seconds of that step in
which a job waited for a thread:

    missed share = 100 × sum(waited × idle) / sum(waited × 32)

A run passes when its missed share is below 5%. There is no verdict when the samples cover less than
99% of the waiting time.

**Which run decides.** The benchmark: 4 clones of one project, 8 rounds, with airspace's default
settings. The separate run is measured in the same way, from now on with its warm-up rounds, and shown
beside it.

## The counts inside airspace

Both counts are in `utilisation.jsonl` and in `aspc report`. At each sample, both add the time since
the sample before, multiplied by a number of whole idle threads, and are kept as thread-milliseconds.
`idle_threads.py` divides each by the same waiting time as above to give its share.

| | Idle threads | Counted when |
|---|---|---|
| Old: `idle_waiting_thread_ms` | From the machine's busy time, averaged over `cpu.window` | A job still waits for a thread after the starts at this sample |
| Corrected: `corrected.idle_waiting_thread_ms` | From the machine's busy time since the sample before | A job waited for a thread after the starts at the sample before |

Both counts add at most 5 s per sample, so that a suspended machine cannot add hours. When the daemon
takes a sample later than that, they leave out the rest of the time, and the sampler above does not.

The corrected count reads the same kernel counters as the sampler above, at its own moments. It also
leaves out threads that airspace may not use: those above the profile's CPU limit, those of CPUs it
keeps free and those held for a purpose. The benchmark sets none of these.

Threads that a job was granted and does not use count as idle in all three figures.

## Also printed, and not judged

- The missed share with fractions of a thread, without rounding down.
- The missed share while a job waited for any reason, such as memory, the disk or the pace of starts.
  It shows whether waits have only moved to another reason.

## What it does not show

- When a job waits is known only from airspace. A job that airspace does not list as waiting is missed.
- `/proc/stat` counts in steps of 10 ms, so one step of one thread is exact to about 4%.
- One machine and one project. Another can give another result.

## How it is run

The sampler is `idle_threads.py`, which the measuring script `quiet-window.sh` starts. Both are kept
outside this repository. Neither they nor this page change once a run has started.
