# airspace

airspace is a standalone, unprivileged Linux scheduler. It runs agent builds and tests as
graphs of shards on the host's measured idle capacity and records each wait with its reason.
`airspaced` runs the scheduler. `aspc` submits work, steers the scheduler, and displays its state.
Two systemd user units run it: `airspace.service` is the daemon, and `airspace-jobs.service` holds
the jobs' process groups, so that they outlive the daemon.
The Claude Code plugin in `plugin/` routes heavy commands through `aspc`.

## Crates

Dependencies point from the binaries and socket server toward the engine, from the engine toward
policy and I/O crates, and from those crates toward the wire protocol and shared model. Policy
takes host snapshots as input. The engine composes policy behind host interfaces so simulations can
exercise the same engine with a fake host. `aspc` is independent of `airspace-server`.

| Crate | Responsibility |
| --- | --- |
| `airspace-build` | The commit a binary was built from |
| `airspace-proto` | Wire types, framing, protocol versions, and exit codes |
| `airspace-model` | Shared domain types, machine configuration, quantities, and IDs |
| `airspace-decl` | Repository declarations, the serial lane, and comment-preserving machine config edits |
| `airspace-lint` | Checks for unsafe test patterns |
| `airspace-host` | Host interfaces, Linux implementation, fake host, and process shim |
| `airspace-store` | Durable ledger, logs, estimates, run manifests, and history |
| `airspace-sched` | CPU and resource scheduling |
| `airspace-memory` | Memory admission and pressure decisions |
| `airspace-gate` | Step graphs and shard planning |
| `airspace-provision` | Resource leases and provisioning |
| `airspace-term` | Terminal palette, colour detection, and text renderers |
| `airspace-engine` | Engine state and orchestration |
| `airspace-server` | Unix socket server and request dispatch |
| `aspc` | CLI and local fallback |
| `airspaced` | Daemon entry point |

The consumer contract lives in `docs/contract.md`. Use `DESIGN.md` for terminal colours, glyphs,
and copy.

## Commands

| Command | Purpose |
| --- | --- |
| `just build` | Build the locked workspace |
| `just fmt` | Format all crates with stable rustfmt |
| `just lint` | Check formatting, Clippy, dependencies, and comments |
| `just test` | Run nextest and Cargo doctests |
| `just packaging-test` | Build `aspc` and `airspaced` and run the packaging tests |
| `just check` | Run lint, test and packaging-test |
| `just shellcheck` | Check every tracked shell script |

Use `sh tests/tooling/comments-gate.sh PATH ...` to check specific files or directories.

Never merge a change to `.github/`, the `justfile`, or any script or test tool that CI runs on a
green check alone. Read its diff first, because the change controls the checks that judge it.

Never run `.github/scripts/publish-release.sh` with `--apply`. Publishing a release cannot be undone,
so it is the maintainer's own decision.

## Testing

- Use a temporary `AIRSPACE_STATE_DIR`, `AIRSPACE_SOCKET`, and `AIRSPACE_CONFIG` in every test.
  Set these overrides on the child command when spawning a process.
- Use a fake host for scheduling and pressure tests. Keep test cgroup writes inside a temporary
  directory that represents the cgroup tree.
- Use tiny commands such as `true` or `printf` when testing real process behavior. Run one test
  process at a time and avoid generating CPU or memory load.
- A test never uses the live unit names `airspace.service` or `airspace-jobs.service`.

## Safety

- Signal only processes airspace started.
- Access only cgroups inside the jobs/ group of the daemon's own verified holder unit.
- Write a kill to one job's group only.
- On explicit request, the daemon may write `airspace.serial.toml` inside a repository. Keep all
  other daemon writes outside repositories.

## Dependencies

Look up a new crate with Context7 before adding it and verify its name in the registry. The
workspace bans `tokio`, `nix`, and `chrono`.

## Comments

- Comment the why, never the what. Default to no comment; clear names and types carry the what. A comment earns its place only for intent, a non-obvious constraint, a rejected alternative, a workaround (name the ticket), an invariant, or a unit.
- Never write a label a reader cannot resolve from the diff alone — no review-finding ids, no plan or decision ids, no phase or wave numbers. Name the constraint instead.
- No commented-out code, no banner or decoration comments, no step-by-step narration, no changelog or attribution in code.
- Doc comments only on the exported surface, where the name and signature alone don't say enough.
