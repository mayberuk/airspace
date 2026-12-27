# airspace plugin for Claude Code

Routes heavy build and test commands through `aspc` so they run on the machine's idle capacity,
and adds two skills.

## Install

Install `aspc` and `airspaced` first using the [airspace setup instructions](../README.md).

```sh
claude plugin marketplace add mayberuk/airspace
claude plugin install airspace@airspace
```

In Claude Code 2.1.275 or newer, you can install in one step from a Claude Code session.

```text
/plugin install airspace --marketplace mayberuk/airspace
```

## Remove

```sh
claude plugin uninstall airspace@airspace
claude plugin marketplace remove airspace
```

## Turn off routing

Set `AIRSPACE_NO_ROUTE=1` in the environment that launches Claude Code to turn off routing for
that session. To turn it off in the machine configuration, set this in `machine.toml`.

```toml
[route]
enabled = false
```

## Hook

`hooks/hooks.json` registers one `PreToolUse` hook on `Bash` that runs `hooks/route.sh` with a
5 second timeout. `route.sh` execs `aspc hook pre-tool-use`, which reads the hook JSON on stdin and
prints either a rewritten command or nothing. It inserts `aspc run -- ` before each heavy
executable (`cargo test`, `go build`, `npm run build`, `pytest`, `make` and the rest of the
built-in list) and keeps pipes, chains and redirections. It never sets a permission decision, so
normal permission checks apply to the rewritten command.

The hook leaves a command alone when `aspc` is missing from `PATH`, when routing is off, or when
`AIRSPACE_JOB_ID` is set. It also leaves commands alone if they already contain `aspc `, run in the
background, use a heredoc or command substitution, or ask for `--help`. A non-empty `[route] heavy`
list replaces the built-in list.

## Skills

| Skill | Use |
|---|---|
| `airspace-convert` | Make a repository parallel-safe: audit, write `airspace.toml`, prove the gate, fill the serial lane |
| `airspace-status` | Read `aspc status`, `queue` and `why`, and explain why work is waiting or a job failed |

## Tests

```sh
sh plugin/tests/route-hook.sh
claude plugin validate .
claude plugin validate ./plugin --strict
claude --plugin-dir ./plugin
```
