# Agents

[Install airspace](install.md) first. `aspc setup` can connect the agents it finds. The recipes
below do the same by hand.

| Agent | What it gets |
| --- | --- |
| Claude Code | A plugin: a hook that sends heavy builds and tests through airspace, and two skills. The MCP server is optional. |
| Codex | The MCP server's tools. |
| Cursor | The MCP server's tools. airspace is not tested with Cursor. |

## Tools

| Tool | What it does | Form |
| --- | --- | --- |
| `status` | Host use, running jobs and the queue | read only |
| `queue` | The ordered queue | read only |
| `why` | Why a request waits or waited | read only |
| `result` | The state and outcome of a request | read only |
| `log` | The output of a run or a gate step | read only |
| `run` | Submits one command | submitting |
| `gate` | Submits a gate of the repository | submitting |
| `cancel` | Cancels a submission | submitting |

`aspc mcp` offers the read-only tools. `aspc mcp --allow-submit` adds the three submitting tools.
A run or a gate can carry a CPU and a memory limit. A client that supports MCP tasks gets a task
for it. No tool switches a profile, holds starts or changes machine settings. Replies are kept
short, and a cut one says how to read the rest. The [contract](contract.md#mcp-server) has their
arguments and results.

## Before you allow submitting

**Jobs submitted through the MCP server run as you, outside the agent's sandbox, and the agent may
not ask you first.** Such a job can read and change whatever your account can. Stay with the
read-only form unless you accept that.

`--root DIR` names the folder that jobs may start in. It guards against mistakes and is not a
sandbox: a command can still reach other folders. Without `--root`, it is the folder the server
starts in. The server refuses to start with `/` as the root and `--allow-submit`.

## A long wait

Each recipe tells the agent this:

> Waiting is normal. airspace starts a job when the machine has room, and records why it waits. Do
> not start the work again and do not cancel it because it is waiting. Ask why with its id, tell the
> person the reason, and go on with other work.

## Claude Code

Add the plugin:

```sh
claude plugin marketplace add mayberuk/airspace
claude plugin install airspace@airspace
```

New sessions load it. The hook puts `aspc run` before heavy commands, so your normal permission
checks still apply. The [plugin page](../plugin/README.md) says how to turn routing off.

The MCP server is optional. This adds the read-only tools:

```sh
claude mcp add --scope user airspace -- aspc mcp
```

Check it with these, or with `/mcp` in a session:

```sh
claude plugin list
claude mcp get airspace
```

Disconnect it:

```sh
claude plugin uninstall airspace@airspace
claude plugin marketplace remove airspace
claude mcp remove --scope user airspace
```

## Codex

Checked with codex-cli 0.177.3 and the
[Codex MCP documentation](https://learn.chatgpt.com/docs/extend/mcp) as read on 2026-12-27.

Add the read-only server:

```sh
codex mcp add airspace -- ~/.local/bin/aspc mcp
```

For the submitting form, end the command with `mcp --allow-submit`. `codex mcp add` replaces an
entry of the same name without asking, so run `codex mcp get airspace` first.

The entry for the submitting form in `~/.codex/config.toml`, with your own home folder in
`command`. For the read-only form, use `args = ["mcp"]`.

```toml
[mcp_servers.airspace]
command = "/home/<you>/.local/bin/aspc"
args = ["mcp", "--allow-submit"]
default_tools_approval_mode = "writes"
```

- `default_tools_approval_mode = "writes"` makes Codex ask before a tool that is not read only, so
  before `run`, `gate` and `cancel`. `codex mcp add` does not set it, and neither does setup. Add
  the line yourself.
- Leave `tool_timeout_sec` at its default of 60. An airspace tool waits 50 seconds at most.
- Codex gives a server only `HOME`, `LANG`, `LOGNAME`, `PATH`, `SHELL` and `USER`. If you use a
  non-default `AIRSPACE_SOCKET`, add `env_vars = ["AIRSPACE_SOCKET"]` to the entry.
- A submitted job gets the server's environment. Name any other variable your builds need in
  `env_vars` too.
- Without `--root`, jobs may start only in the folder Codex starts the server in, or below it.

`aspc run` in Codex's sandboxed shell cannot reach the daemon: the sandbox refuses connections to
Unix sockets. MCP servers start outside that sandbox, which is why Codex needs this server.

For the submitting form, add these lines to your project's `AGENTS.md`:

```markdown
## Heavy builds and tests

- Use the airspace tools for heavy builds and tests: `run` for one command, `gate` when the
  repository has an `airspace.toml`. Do not run them in the shell.
- `run` and `gate` return at once with a handle. Ask `result` with it, then read `log`.
- Waiting is normal. airspace starts a job when the machine has room, and records why it waits. Do
  not start the work again and do not cancel it because it is waiting. Ask why with its id, tell the
  person the reason, and go on with other work.
```

Check it with these, or with `/mcp` in Codex:

```sh
codex mcp get airspace
codex mcp list
```

Then ask Codex for the airspace status. Disconnect it:

```sh
codex mcp remove airspace
```

Also delete the lines from `AGENTS.md`.

## Cursor

airspace is not tested with Cursor. This recipe follows Cursor's documentation as read on
2026-12-27 (cursor.com/docs/context/mcp and cursor.com/docs/context/rules, which then led to pages
on docs.grok.com).

Put this in `.cursor/mcp.json` in your project, or in `~/.cursor/mcp.json` for every project. Write
your own home folder in `command`. If the file exists, add only the `airspace` entry under
`mcpServers`.

```json
{
  "mcpServers": {
    "airspace": {
      "command": "/home/<you>/.local/bin/aspc",
      "args": ["mcp", "--root", "${workspaceFolder}"]
    }
  }
}
```

For the submitting form, use `"args": ["mcp", "--allow-submit", "--root", "${workspaceFolder}"]`.

The documentation defines `${workspaceFolder}` as the folder that contains `.cursor/mcp.json`. In
`~/.cursor/mcp.json` that would be your home folder, so jobs could start anywhere under it. Use the
project file when you allow submitting.

For the submitting form, save this as the project rule `.cursor/rules/airspace.mdc`:

```markdown
---
alwaysApply: true
---

- Use the airspace tools for heavy builds and tests: `run` for one command, `gate` when the
  repository has an `airspace.toml`. Do not run them in the shell.
- `run` and `gate` return at once with a handle. Ask `result` with it, then read `log`.
- Waiting is normal. airspace starts a job when the machine has room, and records why it waits. Do
  not start the work again and do not cancel it because it is waiting. Ask why with its id, tell the
  person the reason, and go on with other work.
```

To check it, open Customize in the sidebar, find the `airspace` server, and ask the agent for the
airspace status. To disconnect, delete the `airspace` entry from `mcp.json` and delete the rule
file. The toggle in Customize turns the server off without removing it.
