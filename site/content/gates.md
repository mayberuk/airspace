A gate is a named set of steps that must pass, declared in `airspace.toml` at the root of your repository. airspace runs the listed steps and every step they need. It can split a step into groups called shards that run side by side.

## When a gate is worth declaring

Declare one when a test suite is slow enough that you would split it, when a step needs a database or a port of its own, or when several agents run the same checks. For a one-off command you need no file:

@cmd(run-pytest)

## The smallest useful file

```toml
version = 1

[steps.unit]
run = "pytest {units}"
units = ["tests/**/test_*.py"]

[gates]
unit = ["unit"]
```

Save this as `airspace.toml` at the root of your repository, then run:

@cmd(gate-unit)

`{units}` is replaced by the test files each shard gets. By default, a test that fails in parallel and passes alone can be added to the [serial lane](#serial-lane).

## With a database and ports

This example is for a project called `orders-api`. Each shard that runs integration tests gets its own database and its own block of network ports.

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

You write the two database scripts. The setup script creates a database called `{name}` and prints lines such as `DATABASE_URL=...` on standard output. The shards using that instance receive them. At most `pool` instances exist at once, and an idle one is reused by later shards, so tests should not expect an empty database.

Validate the file and print the plan before running it:

@cmd(check)

## Units, shards and length

A unit is one test file, or one Go package when an entry starts with `go:`. airspace expands the `units` patterns and groups the units into shards. A step without `units` runs as one shard.

With `shards = "auto"`, the default, airspace aims for a target length per shard, using how long each unit took before. Set the target with `shard_target` under `[defaults]`. You can also give a fixed number or a range in `shards`.

## What a shard receives

A shard does not inherit your whole environment. It gets:

- your `HOME` and `PATH`, then anything passed with `--env` or `--env-file`, and the step's `env`
- `AIRSPACE_SHARD`, `AIRSPACE_SHARDS` and `AIRSPACE_THREADS`
- a fresh temporary folder for each attempt, in `TMPDIR`
- `AIRSPACE_PORT_BASE` and `AIRSPACE_PORT_COUNT` when the step uses ports
- `AIRSPACE_SEED`, which your test runner can use to fix a random order
- every line the setup script of each resource printed

Its standard input is empty and its output goes to a log.

## Re-running a failed unit alone

When a shard fails in parallel, airspace runs each of its units again on its own. A unit that fails alone fails the step. A unit that passes alone is proposed for the serial lane, and its failure no longer fails the step.

By default at most 16 units per step are run again. A failed shard that would take the step past that is not re-run, and the step fails.

By default airspace writes these proposals to the serial lane. To see them without changing the file:

@cmd(gate-guard-report)

For the whole repository, set `guard = "report"` under `[defaults]`, or use `guard = "off"` to skip the re-runs.

@capture(guard)

This run wrote its proposal to the serial lane.

**Read a parallel-only failure as a question.** It may be two tests getting in each other's way. It may also be a real race in your product, which the serial lane would hide. Look at the log before you accept the proposal.

## Serial lane

Units in the serial lane run after the parallel shards of their step, together as one shard, with no other shard of that gate beside them. They still have to pass. The lane is a file, `airspace.serial.toml`, beside `airspace.toml`. airspace writes it and you commit it.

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

Run it by hand:

@cmd(lint)

With no arguments it checks only the test files you have not committed, changed or new. To check others, name the files or pass `--base` with a revision.

To allow one case, put `airspace-lint: allow <rule> <reason>` on that line or the line above. A gate runs this check only when you [pass it `--base`](#lint-only-changed-files). To make errors stop such a gate, set `gate = "fail"` under `[lint]`.

## Lint only changed files

airspace does not choose which tests to run from your diff. A gate runs all the units of its steps. Use `--step` to run one step and the steps it needs. Passing a revision with `--base` adds the lint check, on the test files changed since then and new ones that Git does not ignore:

@cmd(gate-base)

## Repeating one shard

To run one shard again with the same units, port blocks and seed:

@cmd(repro)

If the gate was given custom environment values, this works only while the daemon still holds them. Otherwise submit the gate again.
