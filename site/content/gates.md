A gate is a named set of checks. airspace can split the test files into groups called shards that run side by side.

## The smallest useful file

For a Python project with pytest, save this as `airspace.toml` at the root of the repository.

```toml
version = 1

[steps.unit]
run = "pytest {units}"
units = ["tests/**/test_*.py"]

[gates]
unit = ["unit"]
```

@cmd(gate-unit)

`{units}` is replaced by the test files each shard gets. By default, airspace can propose a test for the [serial lane](#serial-lane) if it fails in parallel and passes alone.

## With a database and ports

In this example, each integration shard gets a database and a block of ports. Save the declaration as `airspace.toml` with your own database scripts at the paths below.

```toml
version = 1

[resources.orders-db]
setup = "scripts/airspace/db-create.sh {name}"
teardown = "scripts/airspace/db-drop.sh {name}"
pool = 4

[resources.api-ports]
ports = 5

[steps.install]
run = "npm ci"

[steps.integration]
run = "npx vitest run {units}"
needs = ["install"]
units = ["tests/integration/**/*.test.ts"]
uses = ["orders-db", "api-ports"]
env = { API_PORT = "{port_base}" }

[gates]
integration = ["integration"]
```

@cmd(check)

The check validates the file and prints the plan. When you run the gate, the setup script creates a database called `{name}` and prints lines such as `DATABASE_URL=...` for the tests. At most `pool` instances exist at once. An idle instance can be reused, with data still in it.

## Units, shards and length

A unit is one test file, or one Go package when an entry starts with `go:`. airspace expands the `units` patterns and groups the units into shards. A step without `units` runs as one shard.

With `shards = "auto"`, the default, airspace sizes each shard from how long its units took before. It divides the step's planned time by the threads the [active profile](page:limits) allows, so a machine with more threads gets shorter, more numerous shards. A planned shard is at least 10 s and at most `shard_target`, which is 60 s unless you change it. A `shard_target` under 10 s is used as it is.

To change the plan, set `shard_target` under `[defaults]`, or set `shards` on a step to a fixed number or range. Then print the new plan:

@cmd(check)

## Test times from a report

airspace learns how long each test file takes. It learns more exactly when a step writes a JUnit XML report and names it with `report`:

```toml
[steps.unit]
run = "pytest --junitxml=reports/unit-{shard}.xml {units}"
units = ["tests/**/test_*.py"]
report = "reports/unit-{shard}.xml"
```

Give each shard its own file with `{shard}`. The path must be inside the repository, and the shard must write it while it runs. A report may be at most 32 MiB. If airspace cannot use a report, it warns and falls back to the shard's own time.

With no report, a shard that runs over twice its planned time gets its files run one to a shard the next time, so the slow one can be found.

Times belong to the repository, not to the folder of a checkout. A second clone or a worktree starts with what the first one learned.

## A slow file

A shard cannot be split inside one file. Give a file that takes longer than a shard its own step, with several workers, and keep it out of the other step's `units`. Here it has its own folder:

```toml
version = 1

[steps.unit]
run = "pytest --junitxml=reports/unit-{shard}.xml {units}"
units = ["tests/unit/**/test_*.py"]
report = "reports/unit-{shard}.xml"

[steps.matrix]
run = "pytest -n {threads} tests/slow/test_matrix.py"
threads = "2..6"

[gates]
unit = ["unit", "matrix"]
```

`pytest -n` needs the pytest-xdist plugin. `{threads}` is the number airspace granted the shard, so the file's workers count against the same machine as everything else.

## Requests and limits

A step can say what each of its shards normally uses, and the most it may use:

```toml
[steps.integration]
run = "npx vitest run {units}"
units = ["tests/integration/**/*.test.ts"]
request = { cpu = 1.5, memory = "2GiB" }
limit = { cpu = 3, memory = "4GiB" }
```

`request` guides when a shard starts. `limit` caps each shard in the kernel, which needs cgroup enforcement. `mem` is another name for `request.memory`, so state one of the two. A `limit` below its `request` is refused. A CPU `limit` also caps the threads a shard is given, rounded down, and at least 1. More on [machine limits](page:limits).

## What a shard receives

A shard does not inherit your whole environment. It gets:

- your `HOME`, `PATH` and any configured `client.pass_env` variables, then anything passed with `--env` or `--env-file`, and the step's `env`
- `AIRSPACE_SHARD`, `AIRSPACE_SHARDS` and `AIRSPACE_THREADS`
- a fresh temporary folder for each attempt, in `TMPDIR`
- `AIRSPACE_PORT_BASE` and `AIRSPACE_PORT_COUNT` when the step uses ports
- `AIRSPACE_SEED`, which your test runner can use to fix a random order
- every line the setup script of each resource printed

Its standard input is empty and its output goes to a log.

## Re-running a failed unit alone

The guard splits a failed shard into halves and repeats the process on halves that fail. A single unit that fails beside other work can be proposed for the serial lane if it passes alone. In the default report mode, a failed shard with more than one unit still fails the step.

By default each failed shard has a budget of 32 re-runs, counting both groups and single units. This demo used write mode to save its proposal.

@capture(guard)

The default report mode leaves the file alone. To write proposals for your `unit` gate, choose write mode:

@cmd(gate-guard-write)

**Read a parallel-only failure as a question.** It may be two tests getting in each other's way. It may also be a real race in your product, which the serial lane would hide. Look at the log before you accept the proposal.

## Serial lane

Units in the serial lane run after the parallel shards of their step, together as one shard, with no other shard of that gate beside them. They still have to pass. The lane is a file, `airspace.serial.toml`, beside `airspace.toml`. airspace writes proposals there when you opt in, and you can commit the file.

```toml
version = 1

[[serial]]
step = "unit"
unit = "tests/orders.test.ts"
reason = "fails when run beside other shards; passes alone"
since = 2026-12-26
```

List the entries and the open proposals:

@cmd(serial-list)

After you fix the cause, prove that the unit can run in parallel again:

@cmd(serial-prove)

This runs the step several times with the unit back among the parallel shards, in a different order each time. The entry is removed only if every run passes.

## Lint rules

The lint check looks for patterns in tests that tend to break when run side by side.

| Rule | Severity | What it flags |
|---|---|---|
| `fixed-port` | error | A literal port number in a listen, bind, connect or address |
| `fixed-tmp-path` | error | A string starting with `/tmp/` or `/var/tmp/` |
| `shared-db-name` | warning | A literal database name in a connection string or statement |
| `global-env-mutation` | warning | A test that changes the process environment |
| `global-chdir` | warning | A test that changes the working directory |
| `sleep-sync` | warning | A sleep used to wait for something |

To allow one case, put `airspace-lint: allow <rule> <reason>` on that line or the line above it. Run the lint check on changed and untracked test files:

@cmd(lint)

To check other files, name them or pass `--base` with a revision.

<a id="running-only-what-changed"></a>

## Lint only changed files

airspace does not choose which tests to run from your diff. A gate runs all the units of its steps. Use `--step` to run one step and the steps it needs. Passing `--base` checks changed and untracked test files that Git does not ignore. To make lint errors stop the run, set `gate = "fail"` under `[lint]` in `airspace.toml`, then run:

@cmd(gate-base)

## Repeating one shard

To run one shard again with the same units, port blocks and seed:

@cmd(repro)

If the gate was given custom environment values, this works only while the daemon still holds them. Otherwise submit the gate again.
