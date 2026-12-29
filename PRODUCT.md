# Product

<!-- impeccable:product-schema 1 -->

## Platform

web

## Stack

Rust workspace: the `aspc` CLI and the `airspaced` daemon. The dashboard is one HTML, CSS and
JavaScript page compiled into the daemon binary, with no frontend build step, served by a small
HTTP layer on `httparse` with server-sent events for live updates.

## Users

People who run builds and tests in parallel on one Linux machine, and the coding agents working for
them, such as Claude Code and Codex. They work at the machine or reach it remotely, for example over
SSH. Agents call `aspc` directly, through the MCP server, or through a Claude Code hook that rewrites
heavy commands.

## Product Purpose

Run test gates and heavy commands on the machine's idle capacity, aiming for little to wait while a
core sits idle, keep the machine usable while they run, and say in plain words why anything is waiting.
Success means parallel work runs side by side without freezing the machine or breaking tests that
pass alone.

## Positioning

airspace admits work by measuring the whole host (per-CPU busy time, available memory, memory
pressure) rather than handing out fixed slots. It shards a gate's tests across the idle threads,
finds tests that fail only beside other work and proposes them for a serial lane, and records a
reason for every wait. Agents and people use the same commands.

## Operating Context

- Gates come from people and agents; single heavy commands from agent sessions come through the
  hook.
- A repository declares steps, units, resources and gates in a hand-written `airspace.toml`; the
  serial lane lives in a tool-written, committed `airspace.serial.toml`.
- Machine-level numbers live in `machine.toml`; every key has a default.

## Capabilities and Constraints

- Linux on x86-64 or ARM64, with systemd 254 or later and cgroup v2. No macOS or Windows.
- Profiles replace fixed modes: a profile is a named set of dials (a CPU total, a memory total,
  what to keep free of each, CPUs to keep free by number, whether new work may start, per-repo
  priority). `desk`, `gaming` and `server` are built in and `desk` is the default; a user writes any
  others. Switched by hand
  (`aspc profile use <name> [--for <duration>]`) or from the dashboard; a timed switch returns to the
  default profile. No automatic switching, no game or idle detection.
- Memory decisions start in hold mode: airspace holds new jobs while memory is short and never
  stops running work for it. Under cgroup enforcement it also applies the sizes and limits a run or
  a step states, and a ceiling on each job that states no size.
- The dashboard is served on localhost, and can be reached through an SSH tunnel, `tailscale serve`,
  a reverse proxy or a LAN address. Viewing and every change need a token.
- Every dashboard control sends a request that `aspc` also sends.
- Out of scope: a fleet of machines or offloading, automatic modes, agreements between sessions and
  priority boosts.

## Brand Commitments

- Names: airspace (product), `aspc` (CLI), `airspaced` (daemon). No tagline until the principle
  below on idle cores is met.
- Visual identity: the radar-scope direction, softened. Deep green-grey ground, pastel sage
  accents, a sans wordmark, no hacker-terminal look (no pure black, no neon, no glow). The icon is
  drawn per size and simplifies as it shrinks. See `DESIGN.md` and `docs/identity.md`.

## Evidence on Hand

- `docs/measurement.md`: one measurement on one machine and one project. airspace was slower than
  `pytest -n auto` (a median of 57.6 s against 54.5 s) and had no load-only failures, against 6 in
  32 clone runs for `pytest -n auto`. Missed starts were 20.1%, against a limit of under 5%.
- `docs/checklist.md`: each design rule mapped to the module and test that hold it.
- Figures in design samples are illustrative.

## Product Principles

1. Aim: no work waits while a core sits idle (not met yet).
2. Every wait has a reason a person can read.
3. One control path: a dashboard control does nothing that `aspc` cannot do.
4. airspace only signals or limits work it started.
5. Every number has a default, and every default can be changed.
