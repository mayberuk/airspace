# Product

<!-- impeccable:product-schema 1 -->

## Platform

web

## Stack

Rust workspace: the `aspc` CLI and the `airspaced` daemon. The dashboard is one HTML, CSS and
JavaScript page compiled into the daemon binary, with no frontend build step, served by a small
HTTP layer on `httparse` with server-sent events for live updates. Delegated: proposed by Claude on
2026-12-11 and accepted by Biruk without objection.

## Users

Biruk first, and the coding agents working for him. He runs Claude Code, Codex and dispatch's `dp`
drivers on a Fedora devbox (32 threads, 60 GiB), working at the desk or remotely over SSH and
Tailscale from a Mac laptop or a phone. The agents call `aspc` directly or through a Claude Code
hook that rewrites heavy commands. The repository is public, so others may install it from the
README, but nothing is designed for strangers: no first-run tour, no hand-holding.

## Product Purpose

Run every test gate and heavy command in the machine's idle capacity so nothing waits while a core
sits idle, keep the desk usable while it does, and say in plain words why anything is waiting.
Success means initiatives run their gates side by side instead of in series, and the unit gate
finishes well under the serial baseline measured before airspace (median about 38 minutes for
cc-plugins).

## Positioning

airspace admits work by measuring the whole host (per-CPU busy time, available memory, memory
pressure) rather than handing out fixed slots. It shards a gate's tests across the idle threads,
moves a test that breaks only beside others into a serial lane so the gate stays green, and records
a reason for every wait. Agents and people use the same commands.

## Operating Context

- Gates come from `dp` (dispatch) and from people; ad hoc heavy commands come from agent sessions
  through the hook.
- Repos declare steps, units, resources and gates in a hand-written `airspace.toml`; the serial lane
  lives in a tool-written, committed `airspace.serial.toml`.
- Machine-level numbers live in `machine.toml`; every number has a default and is configurable.
- airspace replaces dispatch's earlier referee scheduler on the devbox.
- First repos: cc-plugins, reviewdesk, rucode. Work repos only one by one with Biruk's approval.

## Capabilities and Constraints

- Linux only in the first cut (cgroup v2, a systemd user service). No macOS.
- Profiles replace fixed modes: a profile is a named set of dials (CPUs to keep free, a cap on
  airspace's threads, the memory safety margin, whether new work may start, per-repo priority).
  The built-in default is `desk`; others, such as one for gaming, are written by the user. Switched
  by hand (`aspc profile use <name> [--for <duration>]`) or from the dashboard; a timer reverts to
  `desk`. No automatic switching, no game or idle detection.
- Memory enforcement starts in shadow mode: it records what it would pause or stop and acts on
  none of that until real traces confirm the thresholds. The limits it does apply are the size a
  run states with `aspc run --mem`, and a ceiling on each job that states no size.
- The dashboard is reachable on localhost, through `tailscale serve`, on a LAN address, or through
  an SSH tunnel. Viewing is open where it is served; every change needs a token.
- Every dashboard control maps to an `aspc` command.
- Out of scope: offloading to other machines, disk and GPU management, a speculative pre-run tier
  (a later initiative), session agreements.

## Brand Commitments

- Names: airspace (product), `aspc` (CLI), `airspaced` (daemon). Tagline: "Nothing waits while a
  core sits idle."
- Visual identity pinned by Biruk on 2026-12-11: the radar-scope direction, softened. Deep
  green-grey ground, pastel sage accents, a sans wordmark, no hacker-terminal look (no pure black,
  no neon, no glow). The icon is drawn per size and simplifies as it shrinks. Reference sheet:
  `~/.claude/brainstorms/github.com/mayberuk/cc-plugins/idle-cores-and-test-throughput/sketches/airspace-scope-soft.html`.

## Evidence on Hand

- `.claude/work/gate-attempts.jsonl` in cc-plugins: 2,142 gate records, 64 passing unit gates
  taking 1,564–2,680 s.
- No users, benchmarks or measurements of airspace itself exist yet. Dashboard and README figures
  are illustrative until the daemon produces real ones.

## Product Principles

1. Nothing waits while a core sits idle.
2. Every wait has a reason a person can read.
3. One control path: the dashboard, the CLI and the agents can do the same things.
4. airspace only signals or limits work it started.
5. Every number has a default, and every default can be changed.
