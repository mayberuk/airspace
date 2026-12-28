---
name: airspace-convert
description: Converts a repository to run its tests and builds under airspace — audits for fixed ports, fixed temp paths, shared databases and global state, writes airspace.toml with setup and teardown hooks, and proves the gate. Use when asked to convert a repo to airspace, make tests parallel-safe, or write airspace.toml.
---

# Convert a repository to airspace

airspace splits each step's units into shards and runs many shards at once on the host's idle
capacity. Tests that share a port, a temp path, a database or process-wide state then collide.
Conversion removes those collisions, declares the steps in `airspace.toml`, and proves the result.

Work in this order and finish each stage before the next. Leave committing to the person unless
they asked for it.

## 1. Check the tool

- `aspc version` and `aspc doctor` show whether a daemon answers. With none, `aspc gate` runs the
  engine in-process, which is enough for conversion.
- `aspc status` shows the active profile, holds and free threads. Read it; change nothing.

## 2. Audit

Run `aspc lint --repo .` (add `--base REV` to look only at test files changed since REV, or pass
paths). `--json` gives `{path,line,col,rule,severity,message}` per finding. Errors must be fixed;
warnings are fixed unless the person says otherwise.

| Rule | Fix |
|---|---|
| `fixed-port` (error) | Take the port from `AIRSPACE_PORT_BASE` (plus an offset) or bind port 0 and read the assigned port back. Declare a `ports` resource for the step. |
| `fixed-tmp-path` (error) | Use `TMPDIR` or `AIRSPACE_TMPDIR`, or the language's temp-dir helper, which honours `TMPDIR`. |
| `shared-db-name` (warning) | Build the database name from `AIRSPACE_NAME`; create it in a setup hook. |
| `global-env-mutation` (warning) | `t.Setenv` in Go; in JS and TS pass the variable to the code under test instead of assigning `process.env.X`. |
| `global-chdir` (warning) | Resolve paths against an explicit directory instead of changing the process directory. |
| `sleep-sync` (warning) | Wait on the condition (a poll with a deadline, a ready signal) instead of a sleep of a second or more. |

Silence one line only when it is genuinely safe, with the reason beside it:
`airspace-lint: allow <rule> <reason>` on that line or the line above.

The lint sees only literals. Also search the test code and its helpers, with the Grep tool, for
what it cannot see:

- Fixed ports built from a constant or config file, `localhost:NNNN` in fixtures and docker-compose.
- Shared databases, queues, caches and buckets: anything named in config rather than derived per run.
- Global state: files written under the repo or `$HOME`, lock files, singletons, package-level
  caches, environment variables set by one test and read by another.
- Order dependence: a test that needs another to run first. `AIRSPACE_SEED` is passed to every
  shard so a runner can shuffle order; use it to expose these.

## 3. Write airspace.toml

Declare what the repo already runs, one step per command the project's own scripts or CI use.
Schema version 1:

```toml
version = 1

[defaults]
timeout = "30m"
shard_target = "60s"

[resources.mysql]
setup    = "scripts/airspace/mysql-create.sh {name}"
teardown = "scripts/airspace/mysql-drop.sh {name}"
pool     = 4

[resources.e2e-ports]
ports = 20

[steps.unit]
run     = "bun test --timeout 30000 {units}"
units   = ["scripts/**/*.test.ts"]
threads = "1..4"

[steps.e2e]
run   = "bun run e2e"
needs = ["unit"]
uses  = ["mysql", "e2e-ports"]
env   = { E2E_PORT_BASE = "{port_base}" }

[gates]
unit  = ["unit"]
final = ["unit", "e2e"]

[lint]
gate = "report"
```

- A resource is exactly one of hooked (`setup`, optional `teardown` and `pool`), `ports = N`, or
  `capacity = N`. Prefer a hooked or `ports` resource, which isolate. `capacity` only limits how
  many shards use a shared thing at once and isolates nothing; use it for a service that cannot be
  duplicated.
- `units` are globs relative to `dir`; `go:./pkg/...` expands Go packages with `go list`. A step
  without `units` runs as one shard, so give it `units` whenever the runner accepts a file list.
- Placeholders: `{units}`, `{shard}`, `{shards}`, `{threads}`, `{port_base}` or
  `{port_base:<resource>}`, `{name}`, `{tmpdir}`, `{repo}`, `{seed}`. Write literal braces as `{{` and
  `}}`. `{units}` needs a step with `units`.
- Setup hooks run once per instance and print `KEY=VALUE` lines on stdout; each pair reaches every
  shard that leases the instance. Keys starting with `AIRSPACE_` are refused. Name everything the
  hook creates from `{name}`. Make teardown safe to run twice and after a crash. Pooled instances
  are reused by later shards, so a setup must leave a clean instance, not depend on a fresh host.
- Put repo-specific values only in `airspace.toml`. How much of this host airspace may use belongs
  to the machine config, not the repo. What a step needs belongs here (below).

Then run `aspc check --repo .`. It validates both declaration files and prints the resolved gates,
steps, units and shard plan. Fix every error it names (file, line and key) before moving on.

### Test times, requests and limits

Three optional step keys. Propose them with the figures behind them; add them when the person agrees.

- `report`: a JUnit XML file each shard writes inside the repo, named with `{shard}`. airspace reads
  each test file's time from it and shares files between shards by that time. For pytest:

  ```toml
  [steps.unit]
  run    = "pytest --junitxml=reports/unit-{shard}.xml {units}"
  units  = ["tests/**/test_*.py"]
  report = "reports/unit-{shard}.xml"
  ```

  Ignore the report folder in git. Other runners need their own JUnit XML option.
- `request` (what a shard normally uses) and `limit` (the most it may use), each with `cpu` and
  `memory`. Take them from history: `aspc report --json` has `suggested_values`, one entry per
  repo and step. An entry with `lines` gives the values to copy. An entry with `missing` needs that
  many more runs; leave the step without them. Without an entry, propose none. Do not guess a figure.
- A `limit` is enforced: a shard that passes its memory limit is killed. Say so when you propose one.

`mem` is the older name of `request.memory`; state only one.

## 4. Prove the gate

Run the gate several times, three at least, one proof at a time: start the next only after the
previous has finished. Two proofs at once load the machine with each other's shards and a failure
no longer says which run caused it.

Waiting is normal. airspace starts a job when the machine has room, and records why it waits.
Do not start the work again and do not cancel it because it is waiting. Ask why with its id,
tell the person the reason, and go on with other work.

```sh
aspc gate final --repo . --guard report --report /tmp/proof-1.json
```

- `--guard report` lists serial proposals without writing them, so nothing lands in the repo until
  you decide. Run on an idle machine (`aspc status` shows free threads) so the gate widens; each
  gate gets a fresh `AIRSPACE_SEED`, so repeated runs shuffle differently.
- When a parallel shard fails, the guard re-runs each failed unit alone. A unit that fails alone
  is a real failure: fix the test or the code. A unit that passes alone failed because of the
  parallel run: find the shared thing and fix it with stage 2, then prove again.
- Read the report's `steps[].guard`, `serial_proposals` and `shards[].waits`, or `aspc why ID`.

## 5. Move what still fails to the serial lane

When a unit still fails only in parallel after a real attempt to isolate it, move it:

```sh
aspc serial add --repo . --step unit --unit scripts/foo.test.ts \
  --reason "fails when run beside other shards; passes alone" \
  --evidence "gate g-…: failed in parallel, passed alone" \
  --note "A parallel-only failure may be a real race in product code, not only test interference."
```

Keep that note on every entry: the person reading the lane must know the failure may be a real
race. Drop a proposal you do not want with `aspc serial dismiss`. `aspc serial list` shows entries
and pending proposals. `aspc serial prove --step S --unit U` later re-runs the unit in parallel
and removes the entry only when every run passes.

Finish by running the gate once more with the lane in place; it must pass. Report what changed:
the files written, each unit moved to the lane and why, and anything left unfixed.

## Reporting and proof rules

- File an issue or open a merge or pull request for a flaky or serial test only when the person
  asked for it. Otherwise, the lane entry and your final summary are the record.
- Prove the gate without changing the profile, holds or gate limits to make it pass.
- Use `aspc serial` to edit `airspace.serial.toml` so its comments and format are preserved.
