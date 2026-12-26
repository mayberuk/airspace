# airspace plugin for Claude Code

Routes heavy build and test commands through `aspc` so they run on the machine's idle capacity,
and adds two skills.

## Install

Install `aspc` and `airspaced` first (see the repository's [README](../README.md)). The plugin does nothing harmful
without them: when `aspc` is not on `PATH` the hook exits silently and commands run as written.

```sh
claude plugin validate ./plugin
claude --plugin-dir ./plugin
```

## Hook

`hooks/hooks.json` registers one `PreToolUse` hook on `Bash` that runs `hooks/route.sh` with a
5 second timeout. `route.sh` execs `aspc hook pre-tool-use`, which reads the hook JSON on stdin and
prints either a rewritten command or nothing. It inserts `aspc run -- ` before each heavy
executable (`cargo test`, `go build`, `npm run build`, `pytest`, `make` and the rest of the
built-in list) and keeps pipes, chains and redirections. It never sets a permission decision, so
normal permission checks apply to the rewritten command.

The hook leaves a command alone when it already contains `aspc `, runs in the background, uses a
heredoc or command substitution, asks for `--help`, or when `AIRSPACE_NO_ROUTE=1` or
`AIRSPACE_JOB_ID` is set. `[route] enabled = false` in machine.toml turns routing off; a non-empty
`[route] heavy` list replaces the built-in list.

## Skills

| Skill | Use |
|---|---|
| `airspace-convert` | Make a repository parallel-safe: audit, write `airspace.toml`, prove the gate, fill the serial lane |
| `airspace-status` | Read `aspc status`, `queue` and `why`, and explain why work is waiting or a job failed |

## Tests

```sh
sh plugin/tests/route-hook.sh
claude plugin validate ./plugin
```
