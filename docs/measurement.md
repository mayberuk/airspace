# `pytest -n auto` against `aspc gate`

Measured on 29 December 2026 with airspace at commit f685006. Two goals were not met:

- **Speed.** airspace was to be no slower than `pytest -n auto`. It was 6% slower: a median of 57.6 s against 54.5 s.
- **Missed starts.** Under 5% was the limit. It was 20.1% in the rounds below and 18.5% in a separate run. Processors did sit idle while work waited.

4 agents test one project at once on one machine. The project is pytest 9.2.0 (commit ae1d0ff57b8bd4252da9ade7353523ac0ac73281), cloned 4 times, each clone with its own virtual environment.

- Before: every clone runs `python -m pytest -n auto` at the same time.
- After: every clone runs `aspc gate tests` at the same time, on the same test files with the `xdist` declaration (1 to 8 workers per shard).

The median round took 57.6 s with `aspc gate` and 54.5 s with `pytest -n auto`, 6% more time.

## Rounds

| Round | First | Before | Load | Load-only failures | After | Load | Load-only failures |
|---|---|---|---|---|---|---|---|
| 1 | before | 61.4 s | 16.01 (high) | 0 | 110.5 s | 87.62 (high) | 0 |
| 2 | after | 52.4 s | 26.69 (high) | 0 | 37.3 s | 22.61 (high) | 0 |
| 3 | before | 53.1 s | 96.77 (high) | 0 | 35.1 s | 138.94 (high) | 0 |
| 4 | after | 57.5 s | 43.64 (high) | 1 | 57.5 s | 92.38 (high) | 0 |
| 5 | before | 58.9 s | 113.15 (high) | 2 | 60.0 s | 142.59 (high) | 0 |
| 6 | after | 53.8 s | 34.17 (high) | 1 | 57.7 s | 62.30 (high) | 0 |
| 7 | before | 55.2 s | 118.52 (high) | 1 | 60.7 s | 145.85 (high) | 0 |
| 8 | after | 53.9 s | 41.06 (high) | 1 | 40.1 s | 59.13 (high) | 0 |
| Median | | 54.5 s | | | 57.6 s | | |

A time runs from the first start to the last end. Load is the 1-minute load average just before the run. High means it exceeded a quarter of the machine's threads.

## Load-only failures

A test counts here when it failed in a round and in neither run alone. Tests that failed alone and are left out: 1. Load before the two runs alone: 8.10, 14.44.

Before, `pytest -n auto`:

- `testing.test_debugging.TestPDB::test_pdb_exception_chain_navigation`: 2 of 32 clone runs
- `testing.test_debugging.TestPDB::test_pdb_interaction_exception`: 2 of 32 clone runs
- `testing.test_debugging.TestPDB::test_pdb_unittest_postmortem`: 2 of 32 clone runs

After, `aspc gate tests`:

- None.

Test files that airspace ran again on their own, over all clones and rounds: 0.

## Missed starts

The missed share is the processor time that airspace could have used but that sat idle while work waited for a processor, out of all the processor time it could have used during that waiting, counted over all 32 threads. The limit was under 5%.

| Run | Old count | Corrected count |
|---|---|---|
| The benchmark rounds above | 20.1% | cannot be worked out: its records were deleted |
| A separate run | 18.5% | about 14 to 19%, rebuilt from saved records |

The count changed because the old one, an average over 2 seconds, shows a job that has just started as idle threads and a job that has just ended as busy ones. [How it is measured](measurement-missed-starts.md).

The separate run was set up differently: it used kernel limits, `start_charge = "2s"` (the default was 4 s), single-threaded shards in half of its rounds, and left two tests out.

## Missed starts after two changes

Two changes were then made to reduce missed starts. In [#54](https://github.com/mayberuk/airspace/pull/54), thread counts and charges follow what jobs use. In [#55](https://github.com/mayberuk/airspace/pull/55), finished jobs' temp folders are deleted off the scheduling thread. Later on 29 December 2026 the build before them and the build after them each ran once, one straight after the other, set up as the separate run above.

The figure that decides is taken outside airspace, from the kernel's processor counters ([How it is measured](measurement-missed-starts.md)). The limit was under 5%.

| Build | Outside measurement | Corrected count | Old count |
|---|---|---|---|
| Before the changes, f685006 | 14.5% | not recorded by this build | 15.6% |
| After them, 434bfdd | 20.8% | 20.4% | 22.7% |

The limit was not met, and these runs show no improvement. With one run for each build they cannot show that the changes made it worse.

#54 also charged a starting shard only what earlier runs of its units had used. That charge was taken out after these runs: it let the number of running jobs reach the limit of 48 jobs at once, and one run for each build showed no gain. The other changes stay.

## Missed starts with a step that can grow

A step with `grow = true` starts its parts with few threads and lets them take on more while they run; for pytest that needs the add-on in [`integrations/pytest`](../integrations/pytest/README.md). On 31 December 2026 the build before this change, with the step declared as before, and the build with it, with `grow = true` and the add-on, ran in turn on the same 4 clones. The figure is the outside measurement.

| Set | First | Missed, 3a648f6 without the add-on | Missed, f7a7fbd with it | Round, without | Round, with |
|---|---|---|---|---|---|
| 1 | without | 5.75% | 4.32% | 29.8 s | 29.3 s |
| 2 | with | 6.10% | 4.00% | 30.5 s | 30.1 s |
| 3 | without | 5.55% | 3.65% | 30.3 s | 29.8 s |
| All | | 5.80% | 3.99% | | |

- These are three sets of one round each. Other programs used 1.5 to 2.1 of the 32 threads.
- pytest's own debugger tests, `testing/test_debugging.py::TestPDB`, were left out on both sides, so the figures do not compare with those above. They fail at random under load, and airspace then runs the file again on the threads free at that moment: about 12 s with 5 threads, about 40 s with 1.
- With those tests in, two sets on 30 December gave 5.72% and 5.93% without the add-on, 4.03% and 4.43% with it. The rounds took 50.3 s and 35.1 s without it, 73.2 s and 47.0 s with it. Such repeats, 1 without the add-on and 3 with it, made up most of the difference.

## Daemon memory

The daemon of the earlier build fc65cef and of this one each loaded the same history of 169,977 records. This one used less memory.

| Daemon memory | fc65cef | f685006 |
|---|---|---|
| Anonymous, once settled | 323 MiB | 133 MiB |
| Peak resident | 382 MiB | 193 MiB |

## Machine and versions

- Processor threads: 32
- Memory: 60.5 GiB
- Distribution: Fedora Linux 45 (Workstation Edition)
- airspace: aspc 0.1.0-rc.1 (f6850065) · protocol 1; daemon 0.1.0-rc.1 (f6850065)
- Python: 3.15.2
- pytest: 9.2.0, with pytest-xdist 3.9.0

## Repeat it

    bash bench/before-after.sh --clones 4 --rounds 8 --socket "$AIRSPACE_SOCKET"

## Limits

- One machine and one project. Another machine or project can give another result.
- The clones are new to airspace, so it has no timing history for them when the first round starts.
- Other work on the machine slows both sides. The load columns show how busy it was.
- airspace ran as a private daemon with default settings, in advisory mode (no kernel limits) and with the dashboard off.
