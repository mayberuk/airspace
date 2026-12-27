# `pytest -n auto` against `aspc gate`

4 agents test one project at once on one machine. The project is pytest 9.2.0 (commit ae1d0ff57b8bd4252da9ade7353523ac0ac73281), cloned 4 times, each clone with its own virtual environment.

- Before: every clone runs `python -m pytest -n auto` at the same time.
- After: every clone runs `aspc gate tests` at the same time, on the same test files in single-threaded shards.

**`pytest -n auto` was faster.** The median round took 72.1 s with `aspc gate` and 55.0 s with `pytest -n auto`, 31% more time.

## Rounds

| Round | First | Before | Load | Load-only failures | After | Load | Load-only failures |
|---|---|---|---|---|---|---|---|
| 1 | before | 62.4 s | 15.15 | 1 | 61.8 s | 98.43 | 0 |
| 2 | after | 55.0 s | 19.07 | 0 | 72.1 s | 45.77 | 0 |
| 3 | before | 52.6 s | 101.85 | 2 | 77.1 s | 142.68 | 0 |
| Median | | 55.0 s | | | 72.1 s | | |

A time runs from the first start to the last end. Load is the 1-minute load average just before the run.

## Load-only failures

A test counts here when it failed in a round and in neither run alone. Tests that failed alone and are left out: 1. Load before the two runs alone: 11.47, 14.52.

Before, `pytest -n auto`:

- `testing.test_debugging.TestPDB::test_pdb_interaction_exception`: 3 of 12 clone runs

After, `aspc gate tests`:

- None.

Test files that airspace ran again on their own, over all clones and rounds: 0.

## Machine and versions

- Processor threads: 32
- Memory: 60.5 GiB
- Distribution: Fedora Linux 45 (Workstation Edition)
- airspace: aspc 0.1.0 (fc65cef0) · protocol 1; daemon 0.1.0 (fc65cef0)
- Python: 3.15.2
- pytest: 9.2.0, with pytest-xdist 3.9.0

## Repeat it

    bash bench/before-after.sh --clones 4 --rounds 3

## Limits

- One machine and one project. Another machine or project can give another result.
- The clones are new to airspace, so it has no timing history for them when the first round starts.
- Other work on the machine slows both sides. The load columns show how busy it was.
- airspace ran with this machine's own settings.
- The airspace measured is the installed build fc65cef, older than the source this page sits in. Its
  job scheduling is the same.
- The machine was in normal use, with other small services running. No other build ran during it.
- A short trial run ended just before this one, and each round left load behind for the next, so no
  round started on an idle machine.
