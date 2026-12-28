When several coding agents work on one machine, each starts builds and tests without knowing about the others. Send those commands through airspace and they share one queue. Agents with a shell can submit commands directly. Claude Code can also route commands through the plugin. airspace is not tested with Cursor.

## Claude Code through the plugin

[Install airspace](page:get-started) first. From the airspace checkout, start Claude Code with the plugin:

@cmd(claude-local-plugin)

@if-available(claude-marketplace claude-plugin)

You can also add the airspace plugin catalog and install from it:

@cmd(claude-marketplace)

@cmd(claude-plugin)

@endif

The plugin adds a hook, a small check that runs before Claude Code uses its shell. When a command contains a heavy program, the hook puts airspace in front of it. So `cargo test` becomes:

@cmd(run-test)

Pipes, chains, redirections and a leading `cd` stay as they were. The built-in list of heavy programs covers common build and test tools such as `go`, `cargo`, `npm`, `pytest` and `make`; the [full list](page:contract#claude-code-plugin) is in the reference.

The hook leaves a command alone when it:

- already runs through airspace, or is inside an airspace job;
- runs in the background, with `&`, `nohup`, `setsid` or `disown`;
- uses a heredoc (text fed in with `<<`), command substitution or unbalanced quotes;
- only asks for help or a version.

**Background commands and heredocs are not caught. Neither are the commands inside scripts**, because the hook reads only the command line the agent typed. A script run with `bash` or `sh` from a test folder, or with `test` in its name, is queued as a whole.

The hook never answers a permission question. Your normal permission checks apply to the rewritten command, so a rule that matched the old text may need the new one.

To switch the hook off for one command, put this variable in front of it:

@cmd(hook-off)

The plugin also adds two skills: `airspace-status` explains why work is waiting or failed, and `airspace-convert` prepares a repository to run its tests in parallel.

@if-available(claude-mcp codex-mcp claude-mcp-submit codex-mcp-submit mcp-root)

## Claude Code and Codex through MCP

The MCP server runs on your machine and talks to the agent over standard input and output.

For Claude Code:

@cmd(claude-mcp)

For Codex:

@cmd(codex-mcp)

**The server is read-only unless you allow submission.** By default an agent can read the status and the queue, why a job waits, results and logs of limited length. It cannot start or stop anything.

With submission allowed, it can also submit jobs, run gates and cancel its own submissions. In Claude Code, register it like this:

@cmd(claude-mcp-submit)

In Codex:

@cmd(codex-mcp-submit)

An agent with this option can run programs as your user, so give it only to agents you trust with that. The root option limits which folder jobs may run in:

@cmd(mcp-root)

A submission returns a handle at once, and every wait is limited in time, so the agent asks again instead of hanging. A run or a gate can carry a CPU and a memory [limit](page:limits).

### Tasks

A client that supports the tasks extension of MCP can receive a submitted run or gate as a task. It then asks for the task until the job ends, and can cancel it. While the job waits, the task's status message says why. The daemon keeps the job, so another server can find the task by its id.

### Reply sizes

Replies are kept short so they do not fill the agent's context. A reply is at most 2,000 characters, and a log reply at most 4,000. A reply that was cut says `cut` and tells the agent how to get the rest. The status reply lists at most 5 running and 5 waiting jobs, and the 3 most common wait reasons.

### What an agent may not do

No tool switches a profile, holds or releases work, changes a gate's thread limit or edits settings. No tool upgrades airspace, shows the dashboard token or takes a shell command string. A limit that an agent states can only narrow what the active profile allows.

@endif

## Any agent with a shell

Give your agent this rule:

> Run every build and test command through airspace, as @cmd(run-any). This includes commands in scripts and in the background. A queued command is not a failure: do not cancel it or start it again. To follow a request that is already queued, use @cmd(attach) with its id.

## Several agents at once

A client name tells airspace which agent sent a gate:

@cmd(gate-client)

A profile can give a client name, or a repository folder name, a priority of `low`, `normal` or `high`:

@cmd(priority-set)

This sets one name and keeps the rest of the profile's priority list. The client name is checked first. Single jobs carry no client name, so their repository folder name decides. Higher priority work is ordered first, and running work is never stopped for priority.

## What a long wait looks like

A waiting command prints its id, its place in the queue and the reason on the error stream, and then may stay quiet. The request is queued, not broken.

An agent's tool often has its own time limit. If that limit ends the command with an interrupt or terminate signal, airspace cancels the request. If the connection only drops, a waiting request is kept for a short grace period and then cancelled.

For a long gate, ask for the id instead of waiting:

@cmd(gate-fail-fast)

If the gate cannot start at once, this prints its id, exits with code 75 and leaves the gate queued. Attach again with that id to follow it or read its result:

@cmd(attach)

The result of a finished gate is kept for a limited time; see [machine settings](page:machine-config). A single job asked the same way behaves differently: once admitted, it waits only briefly for a caller to attach. Give single jobs a long tool time limit instead.

To see why a request is still waiting:

@cmd(why)
