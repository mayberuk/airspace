# Contract

This reference covers the commands, configuration and interfaces used by tools and scripts that
call airspace. Use `--json` or `--report` for scripts. Human-readable output may change.

## Names, paths and environment
- Binaries: `aspc` (command-line client) and `airspaced` (daemon).
- Repo declaration: `airspace.toml` at the repository root (hand-written) and
  `airspace.serial.toml` beside it (tool-written, committed).
- Machine config: `${AIRSPACE_CONFIG:-${XDG_CONFIG_HOME:-$HOME/.config}/airspace/machine.toml}`.
  Every key is optional; a missing file means all defaults.
- State directory, first match wins:
  1. `airspaced --state-dir DIR`;
  2. `AIRSPACE_STATE_DIR`;
  3. the one line in `${XDG_CONFIG_HOME:-$HOME/.config}/airspace/state-dir` (the pointer file);
  4. `${XDG_STATE_HOME:-$HOME/.local/state}/airspace`.

  An empty variable counts as unset. The pointer file holds one absolute path, in UTF-8, on one
  line; anything else is an error. `aspc import` writes it when the running daemon keeps its state
  outside the default folder, and never replaces one. The daemon also answers its folder in
  `hello`. The folder has mode 0700; see State folder for its files.
- The engine keeps launch environments in memory, and in secret memory held by systemd's file
  store when it can (see Rejoining after a restart). No variable names or values from submissions,
  step templates or setup output are saved as environment data. Command arguments and job logs
  are recorded verbatim. On startup the engine removes inline declarations and saved environments
  from legacy run plans and manifests. A malformed or unreadable historical file stays in place
  and startup continues with a warning naming the file.
  Legacy hook logs that may contain setup exports are moved by rename to
  `legacy-quarantine/<timestamp>/` under the state directory (0700), preserving paths relative
  to the state directory. Current teardown logs end in `.teardown.log` and stay in place.
  Logs belonging to hooks the engine tracks as live stay in place, as do logs held open by a
  process on Linux. The open-file check uses `/proc` and is skipped on macOS. A later startup
  can quarantine a log after it closes. Use `aspc state purge-legacy --yes` to delete the
  quarantine after reviewing it.
  The same command removes the environment values that older versions stored in ledger records.
- Socket: `${AIRSPACE_SOCKET:-$XDG_RUNTIME_DIR/airspace/aspc.sock}`; when `XDG_RUNTIME_DIR` is unset,
  `/run/user/<uid>/airspace/aspc.sock`. The directory is 0700 and owned by the user; the socket is
  0600; the server rejects a peer whose SO_PEERCRED (the kernel-reported user ID of the connecting
  process) differs from the daemon's own. Before hello, the CLI verifies the daemon's UID
  against its own effective UID using `SO_PEERCRED` on Linux or `getpeereid` on macOS.
  A mismatch returns 69 before sending any environment or file descriptors.
- systemd user units: `airspace.service` (the daemon) and `airspace-jobs.service` (holds the job
  groups). See Units and process groups.
- `packaging/install.sh [--enable] [--dry-run] [--bundle DIR]` builds a bundle unless `--bundle`
  names one, and imports it. On a machine with no install it also installs both units and the
  links and starts the service; `--enable` enables it. On an installed machine it only imports, and
  prints the command that switches, `upgrade --when-safe` of the imported version's `aspc`. It
  writes no machine config.
- `packaging/uninstall.sh [--dry-run] [--stop-jobs]` removes `airspace.service` and
  `airspace-jobs.service`, releases the stored launch inputs, and removes the links and the version
  folders that no process runs from. It keeps the state folder. While jobs run or requests are queued
  it exits 75 and removes nothing, and a daemon it stopped is started again. With no daemon to ask,
  stored launch inputs count as queued work. `--stop-jobs` kills every job, drops queued requests and
  says how many. It reloads the user manager once, which acts on every service of the account: with
  the holder installed, before stopping it, with `RefuseManualStop` lifted for that unit. It removes
  the job holder's lock file in the runtime folder. It removes the daemon's socket only when nothing
  accepts a connection on it: a socket the kernel lists a listener for, or may list one for, stays.
- Environment read by `aspc`: `AIRSPACE_SOCKET`, `AIRSPACE_STATE_DIR`, `AIRSPACE_CONFIG`,
  `AIRSPACE_NO_ROUTE=1` (the hook rewrites nothing), `AIRSPACE_JOB_ID` (set inside every job; the
  hook rewrites nothing and `aspc run` executes directly, so nested work is never queued twice).
  A nested run with `--submission-token` still checks daemon availability. It runs inside the
  outer allocation without registering a separate token or request.
  `aspc gate` and `aspc repro` inside a job queue as usual and send `AIRSPACE_JOB_ID` as
  `parent_job` to a daemon that lists it. That job, and each job around it, keeps what it holds
  until the gate ends. The daemon therefore refuses the gate with `bad_request` (exit 64), recording
  nothing, when one of its shards could never start: its least thread count is above the largest
  thread ceiling any profile gives this host, less the threads those jobs hold, or it needs a
  resource that they fill. The message is one of
  `gate GATE can never start inside job JOB: step STEP needs N threads and the jobs around it hold H of M. Run it outside that job, or start that job with fewer threads.`
  and
  `gate GATE can never start inside job JOB: step STEP needs RESOURCE, which job HOLDER holds until it ends. Run it outside that job.`
  When the daemon confirms the parent, the client prints
  `aspc: this gate runs inside job JOB, which keeps its own threads until the gate ends` on
  stderr once. Memory is not part of the rule, because an estimate can change while the job runs.
  An unknown or finished job is ignored, and the daemon forgets the links between jobs when it
  restarts, so a restart can miss a refusal and never causes a wrong one.
- Environment read by `aspc import`, `aspc upgrade`, `aspc setup` and the two scripts, not by `airspaced`:
  `AIRSPACE_UNIT` (the service's name, default `airspace.service`), `AIRSPACE_LIB_DIR` (default
  `~/.local/lib/airspace`), `SYSTEMD_USER_DIR` (default `~/.config/systemd/user`) and `PREFIX`
  (the links go in `$PREFIX/bin`, default `~/.local/bin`).

## Cutover handshake (conflicting scheduler)
- `[enforcement] mode = "auto"` (default) chooses `cgroup` only when the `jobs/` group of the
  daemon's holder unit has `cpu memory pids`, the daemon can create groups there, and no entry of
  `[[enforcement.conflicts]]` is active; otherwise `advisory`, with the reason shown in `status` and
  `doctor`.
- A conflict is active when its `socket` accepts a connection. The default list is empty.
- The daemon rechecks every `[enforcement] recheck` (30 s) and upgrades advisory to cgroup for new
  jobs when the conflict clears; it never downgrades running jobs. airspace reads and writes job
  groups only under the `jobs/` group of its own verified holder unit.
- Cutover order from another scheduler: list its socket in `[[enforcement.conflicts]]`; run
  `packaging/install.sh --enable` (daemon starts advisory because the other scheduler answers);
  switch its clients to `aspc`; stop and disable `other-scheduler.service`; `aspc doctor` then reports
  `enforcement: cgroup` within one recheck interval.

<a id="aspc-verbs"></a>

## Commands
Global flags on every verb: `--json`, `--socket <path>`. Durations use jiff's friendly format with
units up to hours (`90s`, `10m`, `1h30m`, `250ms`); sizes accept `512MiB`, `4GiB`, `1.5GiB`, `4G`
or a byte count, and refuse `KB`, `MB`, `GB` and `TB`. A TIME for `--until` is `HH:MM` (local time today, or tomorrow when already past) or an
RFC 3339 timestamp.

Use `--no-local` before or after the verb, ahead of any `-- CMD`, to require a daemon.
It applies to `status` (including `--line`), `queue`, `why`, `doctor`, `profile`, `serial`,
`cancel`, `attach`, `hold`, `release`, `limit`, `config set`, `dashboard token`, `top`, `version`,
`run`, `gate` and `repro`, including all subcommands. If the socket is absent or refuses the connection, stdout stays
empty and the command exits 69 with these two lines on stderr, even with `--json`.

```text
aspc: no daemon at <socket>; --no-local refuses the in-process engine
ERROR_CODE=daemon_unreachable
```

This avoids opening the engine, replaying the ledger, starting cleanup, editing files or
running a command directly. The state directory stays unchanged. Local-only commands
(`check`, `lint`, `report`, `hook`) reject the flag with usage error 64.

| Verb | Synopsis | Does |
|---|---|---|
| run | `aspc run [--threads N or A..B] [--cpus N] [--memory SIZE] [--mem SIZE] [--label TEXT] [--fail-fast] [--id ID] [--no-preempt] [--no-fallback] [--rejoin-for DUR] [--submission-token TOKEN] [--report FILE] -- CMD ARGS...` | Queues CMD as one job, runs it with the caller's cwd, environment and stdio when admitted, exits with its status. Without `--threads` it asks for `1..8`, or `1..N` on a host with N < 8 available CPUs. `--memory` states the memory CMD needs and, under cgroup enforcement, limits it (see Memory limit of a run). `--mem` is another name for it; giving both is a usage error. `--cpus` limits the CPUs it may use (see Stated CPU and memory limits). A `--threads` whose least value is above the largest thread ceiling any profile gives this host is refused with `bad_request`: `N threads can never be free here: this machine gives a job at most M`. A count that only the present profile forbids waits. |
| gate | `aspc gate [NAME] [--repo DIR] [--step ID]... [--base REV] [--env K=V]... [--env-file FILE] [--fail-fast] [--deadline DUR] [--guard write or report or off] [--print-logs failed or all or none] [--label TEXT] [--client NAME] [--cpus N] [--memory SIZE] [--no-local] [--rejoin-for DUR] [--submission-token TOKEN] [--report FILE] [-- CMD ARGS...]` | Runs gate NAME of the repo's `airspace.toml`. CMD is the fallback single step used when the repo has no `airspace.toml` or does not declare NAME. |
| attach | `aspc attach (ID or --submission-token TOKEN) [--rejoin-for DUR] [--report FILE]` | Re-attaches to a queued, running or finished request; same output and exit codes as the original verb. Attaching to a `run` request prints its output from the first byte; a daemon that cannot be followed takes the new caller's stdio instead. |
| cancel | `aspc cancel ID [--reason TEXT]` | Cancels a request; running jobs are stopped. |
| status | `aspc status [--line] [--full] [--section running or queued or gates or serial]` | Host use, active profile, holds, enforcement, memory-model mode, running jobs, queue summary, serial-lane entries of the repo at cwd, daemon and client versions. `--line` prints the one-line segment (see Terminal output). `--json` gives the short document, `--full` the whole one and `--section` every row of one list (see Status limits and pages). |
| queue | `aspc queue` | Ordered queue: position, id, kind, repo, step, shard, waiting since, reason. |
| why | `aspc why ID` | Every wait record of a request with reason, queue depth and utilisation. For a finished request, first how it ended. A daemon that offers pages sends a long history in several replies, which `aspc` joins. |
| check | `aspc check [--repo DIR]` | Validates `airspace.toml` and `airspace.serial.toml`; prints resolved gates, steps, units and shard plan. |
| lint | `aspc lint [PATH]... [--repo DIR] [--base REV]` | Flags unsafe test patterns (see Lint rules) in the given files, or in test files changed since REV. |
| serial | `aspc serial list` / `add --step S --unit U --reason TEXT [--evidence TEXT] [--note TEXT]` / `remove --step S --unit U` / `dismiss --step S --unit U` / `prove --step S --unit U [--runs N] [--seed N]` | Reads or edits `airspace.serial.toml` keeping comments; `list` also shows pending proposals; `dismiss` drops a pending proposal; `prove` runs the unit in parallel N times, each in a shuffled order, and removes the entry only if every run passes. Every subcommand takes `--repo DIR`. |
| profile | `aspc profile [list or show [NAME] or use [NAME] [--cpu AMOUNT] [--memory AMOUNT] [--for DUR or --until TIME] [--reason TEXT]]` | Lists profiles, shows one (default: the active one), or switches; a timed switch returns to `[profile] default` when it ends. The setting survives restarts. `use` with `--cpu` or `--memory` (a number or size, a percentage or `auto`) switches to the profile `custom`: the named profile, or without NAME the active one, with those amounts. |
| hold | `aspc hold starts [--for DUR or --until TIME] [--reason TEXT]` / `aspc hold threads N --purpose NAME (--for DUR or --until TIME) [--reason TEXT]` | Holds every new start, or keeps N threads out of airspace's use for a named purpose. Running work is never stopped. |
| release | `aspc release starts [--reason TEXT]` / `aspc release threads NAME [--reason TEXT]` | Ends a hold early. |
| limit | `aspc limit ID --threads N or none [--reason TEXT]` | Caps the threads a gate's running shards may hold together; `none` clears it. Running shards are never stopped. |
| config | `aspc config set KEY VALUE` | Sets one dotted machine.toml key (for example `profiles.gaming.cpu 12`), keeping comments; refuses a value that fails validation. |
| dashboard | `aspc dashboard token [--rotate]` | Prints the dashboard token, minting it when absent; `--rotate` replaces it. |
| top | `aspc top [--interval DUR] [--once]` | Live board of host use, running and queued work, redrawn every `--interval` (1 s); `--once`, or stdout not a terminal, prints one frame. `q` or Ctrl-C quits. |
| repro | `aspc repro ID --shard N [--step S] [--rejoin-for DUR] [--submission-token TOKEN] [--report FILE]` | Re-runs one shard with its units, port blocks and seed. A shard with custom environment inputs requires the original engine to still hold them, and its resource setup hooks get the original submission's environment. Otherwise it exits 64 before any hook or step runs. Resubmit the gate. |
| report | `aspc report [--days N]` | Summary of the last N days (7): gates, hourly thread use, held windows, waiting added per day, slowest units, memory-model decisions. Reads the state directory directly, so it works with no daemon. |
| import | `aspc import DIR` | Checks every checksum of the bundle in DIR and copies it into the install layout. Changes nothing that is active. See Install layout and upgrade. |
| upgrade | `aspc upgrade --when-safe [--to COMMIT] [--no-ci-fence]` | Switches to an imported version (default: the one imported last) once no work can be lost. |
| setup | `aspc setup [--yes] [--dry-run] [--no-ci-fence]` | Checks this machine, asks how airspace should be set up, shows every step and takes them after a yes. See Setup. |
| doctor | `aspc doctor` | Runs the checks listed under Doctor and exits 1 if any check fails. |
| mcp | `aspc mcp [--allow-submit] [--root DIR]` | Serves Model Context Protocol tools over stdin and stdout. They only read, unless `--allow-submit` adds the tools that submit and cancel jobs. Requires the daemon for tool calls and refuses `--json` with exit 64. See MCP server. |
| hook | `aspc hook pre-tool-use` | Claude Code PreToolUse hook body (see Plugin). |
| version | `aspc version` | Client version, protocol version, and the daemon's when reachable. With `--json`, also reports `repro_env_guard` (`null` without a daemon). |
| state purge-legacy | `aspc state purge-legacy --yes` | Permanently deletes the legacy log quarantine in the configured state directory and removes the environment values that older versions stored in the ledger files. A ledger file with a row it cannot decode stays as it is and is named. On a terminal it asks before acting when `--yes` is not given; without a terminal it then changes nothing and exits 64. It exits 69 with `daemon_owned` while a daemon owns the state directory. |

`aspc gate` with no NAME uses the gate named `default`, else the only declared gate, else exits 64.
A gate runs its listed steps plus every step they transitively `need`; `--step` narrows to those
steps and their needs. Only a missing socket or a refused connection permits fallback.
In that case, `aspc gate` runs the engine in-process (advisory enforcement, same state directory).
It submits with the same options as to a daemon, so its jobs get the caller's `HOME`, `PATH` and
`client.pass_env` variables, and none of their values is written to the state folder.
If the lock is busy it reports `engine_busy` and retries the daemon before each local attempt.
`aspc run` checks an explicit thread request against the configured ceiling when it can read the
machine configuration. It runs CMD directly and unmanaged with a one-line stderr note.
`--no-local` and the run option `--no-fallback` refuse fallback with exit 69.
`run`, `gate`, `repro` and `serial prove` first wait for a daemon that may be coming back, also with
those two options, and say so on stderr. A connection that fails during the hello is waited for in the
same way. While a maintenance block is in force
(`maintenance.json` in the state directory, for at most 20 minutes), they wait up to 20 minutes and
then exit 75 with `maintenance`. Without a block, but with a `daemon.json` from this boot there, they
wait for `queue.client_grace`. `--rejoin-for` replaces either time, and `--fail-fast` skips only the
wait for a block. `attach` waits for an absent daemon in the same way: the limit is `--rejoin-for`,
else `queue.client_grace`, or 20 minutes during an upgrade. It then exits 69 with
`daemon_unreachable`, never 75 with `maintenance`. With no block and no `daemon.json` from this boot
it exits 69 at once. The in-process engine never opens a state directory that holds a `daemon.json`: it
exits 69 with `daemon_owned`.

Every `run`, `gate`, `repro` and `serial prove` submission gets a fresh UUID by default.
To make retries safe across client restarts, supply `--submission-token TOKEN` on the first
attempt and reuse it for that same submission only. This option requires a daemon.
Use 1–128 ASCII letters, digits, underscores or hyphens. The token identifies the original
request in that state directory even after daemon restart. A repeat follows the existing
request, including its retained result. The token starts no second job until 30 days after the
request ended, even though its result expires earlier. After that it is free, and the same
submission starts a new job.
The entire submission must match, including the verb, command, id, working directory,
environment and scheduling options. A mismatch exits 64 with `submission_conflict` and
leaves the original request alone. Output options such as `--json` and `--report` can change.
Use `aspc attach --submission-token TOKEN` to follow without submitting anything, including
when the launch environment has changed. Tokens recorded before fingerprints were available
remain reserved and allow explicit attachment. A retry cannot verify them and exits 64.
A run's `--id` is independent of the token. A fresh token cannot claim an existing id.

`--fail-fast`: if the request cannot start at once, print its id and exit 75. The request stays
queued in that engine. A gate keeps running in the daemon when admitted and its result is kept for
`result_retention` (24 h) for `aspc attach ID`; a `run` request becomes ready when admitted and
waits `ready_hold` (2 min) for `aspc attach ID` to supply stdio before it expires with reason
`not_attached`. Retrying the same token while still waiting to start returns the original
queued result and exit 75. Use `attach` to wait for completion or supply stdio.
Without `--fail-fast` the caller waits. A waiting caller whose connection drops
(for example killed by its own timeout) leaves its request detached; a detached waiting request not
re-attached within `client_grace` (30 s) is cancelled.

SIGINT and SIGTERM cancel a submission even while queued or provisioning. A signal during
hello stops the client before submission or fallback. The client cancels by submission
token and submission fingerprint on a separate connection and waits for the terminal result.
A rejected request cannot cancel the owner of a reused `--id` or token. In-process gates drive cleanup before exiting.
After a disconnect the client retries attachment or cancellation for `queue.client_grace`
(30 s by default) or for `--rejoin-for` (1s to 30m), backing off between attempts. Repeated
acceptance on replacement connections uses the original reattachment window. A followed run is
the exception: its acceptance and its output files, which come with every attach, start a new
window if the connection that brought them lasted at least a second. Zero grace allows one attempt. A
connected daemon can take longer to answer. While a maintenance block is in force, reattachment
without `--rejoin-for` goes on for at least 20 minutes; cancellation does not.
A submission that got no answer is waited for 20 minutes, or `--rejoin-for`, whatever `client_grace`
says. The client attaches by its token and resends the same submission only if the daemon does not
know the token. It never runs the command itself, and exits 72 with `SUBMISSION_TOKEN=` when the wait
ends. A refusal of the attach or of the resend (`inputs_full` and the like, or `maintenance` with
`--fail-fast`) also ends with 72, since it says nothing about the earlier send. `submission_conflict`
still exits 64: the token belongs to another submission, so this one was never recorded.
A submission answered with `maintenance` is sent again with the same token every second, for 20
minutes or `--rejoin-for`. If every send got that answer, the client exits 75: nothing was accepted.
With `--fail-fast` it exits 75 at once when its first send gets that answer.
If the cancellation connection cannot confirm an outcome, the CLI checks the original
connection for a terminal result already waiting to be read.
Direct runs keep interactive input available to the foreground command. Ctrl-C cancels the run
even when the command ignores SIGINT or catches it and exits successfully. The report records
`cancelled`. The entire child process group gets up to `stop.grace` to exit before SIGKILL,
including descendants still running after their group leader exits. An interrupted `aspc attach` only disconnects.
A recorded completion takes precedence over a later signal in both daemon and in-process gates.
A confirmed cancellation exits 130 for SIGINT or 143 for SIGTERM. A normal `--fail-fast` exit of 75 does
not send a cancellation.

### `follow` and the output descriptors

When the daemon's hello lists `follow`, `run` and `attach` send no descriptors. The daemon sends
`{"type":"output","id","job","input":true|false}` with read-only descriptors for the run's log and
index, in that order, and with a connection to the job's input when `input` is true. The input can
come in a later `output` event. The client prints the job's output from the log. When the reader of
the client's stdout or stderr goes away, the job keeps running until it ends or is cancelled. While
the daemon is away the client keeps printing what the job writes, and after rejoining it continues at
its own next byte. It reports the loss and the return on stderr, one line each. It exits 72 if the files offered
then are not the ones it was reading. A reattachment leaves out `rejoin_ms` when the daemon it
reaches does not list it, and leaves out `follow` there only for a gate or when the client already
holds the log. Several clients may follow one run. One of them owns the
input: it sends its stdin on the input connection as frames of a 4-byte little-endian length and
that many bytes, and a frame of length 0 once, at end of input. When the owner leaves, input stays
open for the next owner. The client relays its caller's stdin. From a pipe or a terminal it may read
up to 64 KiB ahead, even if the command reads nothing; redirect `</dev/null` to keep that input. When
stdin is a regular file, the client reads from the current offset and does not move it, so a later
command on the same descriptor sees the same bytes. The plugin hook adds that redirect in some loops
(see Plugin). If output could not be stored, the daemon sends
`{"type":"output_lost","id","job"}`; the client warns that the log is incomplete and keeps the
job's exit code.

A run's output is stored in `runs/<request-id>/<job-id>.log`. The index beside it, `<job-id>.idx`,
is a sequence of 16-byte records: the channel as a little-endian `u32` (1 stdout, 2 stderr), a zero
`u32`, and the log's length after that write as a little-endian `u64`. Each record's bytes start
where the record before ends.

### Rejoining after a restart

The rejoin token is the submission token: 1 to 128 ASCII letters, digits, underscores or hyphens,
unique for each submission. Without `--submission-token`, `aspc` makes one, and prints
`SUBMISSION_TOKEN=<token>` on stderr when it cannot tell what happened.

- While a client lives, it rejoins by itself, as described above. `--rejoin-for DURATION` (1s to
  30m, on `run`, `gate`, `repro` and `attach`) replaces `queue.client_grace` (30 s). CI passes
  `--rejoin-for 20m`, which covers an upgrade.
- `--rejoin-for` also reaches a daemon that lists `rejoin_ms`. A request whose client is away is
  kept that long, not `client_grace`, before it is cancelled.
- A new process follows with `aspc attach --submission-token TOKEN`. It prints a run's output from
  the first byte.
- Running the first command again with the same token, folder and environment is safe: it joins the
  request if the daemon accepted it and starts it if not. A different command with the same token
  exits 64 with `submission_conflict`.

The daemon records each job before it starts it, so a restart does not start a job twice:

- Running jobs keep running and are taken over by the next daemon.
- Queued runs, later gate steps and retries run after the restart when their launch inputs were
  kept. The daemon keeps them in secret memory held by systemd's file store, never on disk.
  `status` (`facts.queued_survives_restart`) and `doctor` (`queued_survives_restart`) say whether
  they are kept, and why not.
- Without them (no file store or secret memory, a reboot, an in-process engine, or stored inputs
  that fail a check), that work ends and asks the caller to resubmit. A run reports `error` (70)
  with a `reason`. A gate records an `environment` resource interruption (71 when no test failed).
  An interrupted prove leaves the serial entry unchanged. Attach then returns the recorded result;
  resubmit with a fresh id and token. A later in-process invocation also counts as a restart.
- A job that may have started is not started again, with one exception: a lost gate shard whose step
  declares `rerunnable`. It is queued again, up to `queue.max_requeues` times, only when its group
  is proven empty or the machine has rebooted since. A job without a group of its own gives no such
  proof, so it is not run again. A job that provably never started is queued again.
- A job whose shim is gone while its group still has a process is not over. It stays running, keeps
  its threads and memory, and `status` notes `shim lost`. It is reported lost when the group empties.

When fallback is permitted, `profile`, `config set`, `dashboard token` and the `serial` edits act on
the files directly (machine.toml, the state directory, `airspace.serial.toml`) and say so in one
stderr line; `serial prove` and `repro` run in-process like `gate`; `hold`, `release` and `limit`
exit 69 because they need a running daemon. With no daemon, `aspc status --line` prints
`airspace off` and exits 0 unless `--no-local` is given.

## Exit codes
| Code | Slug (stderr `ERROR_CODE=<slug>`) | Meaning |
|---|---|---|
| 0 | — | Success: the command exited 0, every gate step passed, no lint error, prove passed. |
| 1 | `gate_failed`, `lint_failed`, `prove_failed`, `doctor_failed`, `too_late` | A test or build failure, lint errors, a failed prove, a failed doctor check, or a cancel or limit that arrived after the request finished. |
| 64 | `usage`, `unknown_id`, `unknown_profile` | Bad arguments, unknown gate or step, an id or token the daemon does not know, a profile machine.toml does not define, or `upgrade` with no fence program. The daemon error code `bad_request` maps to `usage`. |
| 64 | `submission_conflict` | The token is reserved and the submission fingerprint differs or cannot be verified. |
| 65 | `decl_invalid` | `airspace.toml`, `airspace.serial.toml` or `machine.toml` failed validation, or a bundle or installed version is damaged. |
| 69 | `daemon_unreachable` | Connection or hello failed before the operation was sent. No local work ran. |
| 69 | `daemon_owned` | The in-process engine was refused because a daemon owns the state directory. |
| 70 | `internal` | An airspace bug, an unreadable state directory, or a daemon error code with no explicit CLI mapping. |
| 70 | `lint_unknown` | A test file could not be checked, or an older plan lacks the untracked lint verdict needed to confirm a pass. |
| 70 | `result_truncated` | A reply exceeded the socket frame limit. For a gate with `--guard write`, the proposals remain in the ledger and the serial lane was not updated. For a read-only query such as `gate_detail` or `history`, nothing changed; narrow the query. |
| 71 | `resource_interrupted` | The gate failed only through resource interruptions (a memory cap hit twice, a step stopped at the memory ceiling, a setup hook failure), never through a test failure; or a `run` was stopped for memory. |
| 72 | `outcome_unknown` | The operation may have taken effect and its outcome could not be confirmed. |
| 75 | `queued` | `--fail-fast` and the request could not start; the id is on stdout. |
| 75 | `inputs_full` | The daemon has no room to keep another submission's launch inputs. Nothing was accepted; submit again later with the same token. |
| 75 | `maintenance` | A maintenance block refuses new submissions. Nothing was accepted; submit again later with the same token. |
| 76 | `preempted` | A `run` job was stopped for host pressure; it is not re-run. |
| 77 | `forbidden`, `token_required` | The daemon refused the caller: a remote request that is never allowed, a wrong dashboard token, a maintenance block that another owner holds, or a remote write with no token. |
| 78 | `version_skew` | Incompatible protocol or missing submission token or fingerprint capability. Upgrade airspace and restart airspaced. |
| 124 | `deadline` | `--deadline` passed; the gate was cancelled. |
| 125, 126, 127 | `spawn_failed`, `not_executable`, `not_found` | `run` could not start CMD. |
| 128+N | — | CMD died from signal N, or a signal interrupted an observer. |
| 130, 143 | `not_submitted` | SIGINT or SIGTERM before submission or on confirmed rejection. |
| 130, 143 | `cancelled` | The job ended cancelled. SIGTERM to the submitting CLI gives 143. |

When CMD returns a status, `aspc run` exits with that number and emits no `ERROR_CODE` for it,
even for the numbers in the table. See Install layout and upgrade for `aspc upgrade` exit codes.

### The closing line

The last line on stderr of `aspc run` and `aspc attach` is `aspc: ID exited CODE`, where CODE is the
status `aspc` itself exits with. When that status is airspace's verdict and has a slug, the slug
follows, as in `aspc: g-… exited 124 (deadline)`. A job's own status carries none, and neither does
`gate_failed`. No line is printed when there is no id to name, for example when a submission is
refused before it is accepted, nor by an `aspc run` nested in an airspace job, which only runs CMD.
Stdout and `--json` output do not change.

### What a program does

A command may itself exit with any code above, so a program does not decide on the number. It passes
`--report FILE`, a new file for each call, and reads that file and the last `ERROR_CODE=<slug>` line
on stderr. A CI caller also passes `--no-local` or `--no-fallback`, and does not run the command
unmanaged when the socket is missing.

| What the caller sees | What it does |
|---|---|
| The report holds `run_result` or `gate_result` | Final. Use the outcome in it, including `error` for a lost job. Never submit again. |
| The report holds `outcome_unknown`, or `ERROR_CODE=outcome_unknown` | Attach again with the same token. Never start the work again. |
| `unknown_id` on an attach by token | The daemon never accepted the token. Submit again with the same token; that is safe. |
| `daemon_unreachable` | If a submission with this token may have been sent, attach first. Otherwise submit again with the same token. |
| `queued` | The request is accepted and waits. Attach later. |
| `maintenance`, `inputs_full` | Nothing was accepted. Submit again later with the same token. |
| `usage`, `submission_conflict`, `version_skew`, `daemon_owned`, `forbidden`, `token_required` | Final. The caller or the install has to be fixed. |
| Anything else from a submission, without a `SUBMISSION_TOKEN=` line on stderr | Nothing was accepted. Report the error. |
| Anything else with that line, or from an attach | Attach again with the same token. |

## Outcomes, reports and events
`outcome` is one of `passed`, `failed`, `queued`, `preempted`, `resource_interrupted`, `cancelled`,
`deadline`, `skipped` (a step whose need failed), `error`.

`--report FILE` writes one JSON object atomically when the request ends (or when `--fail-fast`
exits 75). For `run`: `{"type":"run_result","proto":1,"id":"r-…","outcome":"passed","exit_code":0,
"waited_ms":0,"wall_ms":1234,"peak_bytes":123456789}`. For `gate`:

```json
{"type":"gate_result","proto":1,"id":"g-20261210T175305-0001","repo":"/abs/repo","gate":"unit",
 "outcome":"failed","exit_code":1,"submitted_at":"2026-12-10T17:53:05Z","finished_at":"…",
 "wall_ms":412000,"waited_ms":3100,
 "steps":[{"step":"unit","outcome":"failed","needs":["install"],"wall_ms":380000,
   "shards":[{"shard":1,"of":6,"serial":false,"units":["./a/pkg"],"threads":4,"attempts":1,
     "outcome":"failed","exit_code":1,"duration_ms":61000,"log":"/abs/state/runs/g-…/unit-1.log",
     "peak_bytes":812000000,"waits":[{"reason":"resource:mysql","ms":1200}]}],
   "guard":[{"unit":"./a/pkg","failed_in_parallel":true,"passed_alone":true}],
   "guard_skips":[{"shard":3,"units":12,"reason":"not re-run: the shard timed out"}]}],
 "serial_proposals":[{"step":"unit","unit":"./a/pkg","reason":"…","evidence":"…","since":"2026-12-10","note":"…"}],
 "serial_written":false,
 "lint":[{"path":"a/x_test.go","line":12,"col":9,"rule":"fixed-port","severity":"error","message":"…"}],
 "resource_interruptions":[{"step":"e2e","shard":2,"kind":"memory_cap","detail":"…"}]}
```

`shards` also lists each part and single unit that the guard ran again, with the `shard` and `of` of
the shard that failed. `guard` lists the units that ran alone. `guard_skips` names each failed shard
in which the guard left something unchecked or not proposed, how many units that is, and why; it is
left out when empty. See [Runtime guard](#runtime-guard) for the reasons.

`aspc gate --json` prints JSON lines on stdout: every event below in arrival order, then the
`gate_result` object as the last line. `aspc run` never prints JSON on stdout (CMD owns stdout).
The same stdout rules apply to attachment by id or token, including `attach --json`.
Human progress goes to stderr as `aspc: <id> queued — position N of M, waiting for <reason>`,
`aspc: <id> started`, `aspc: gate <id> <step> i/n <state> [duration]`, and a final
`aspc: gate <id> <outcome> — P/T steps passed in <wall> · exit N`. N is the process exit status,
including a failure to write the report. With `--print-logs failed` (default) the full log of each
failed shard is printed on stderr under a line
`=== airspace <step> shard i/n (<k> units) ===`.
Each entry of `guard_skips` is a line `guard: <step> shard <i>: <reason>` on stderr, below the lines
for the units of that step that ran alone. Proposals that were not written follow, each with the
`aspc serial add` command that accepts it.

After confirmed cancellation the usual terminal report replaces `--report`. A daemon
cancellation records `outcome: "cancelled"` and `exit_code: 130` for either signal.
A gate with `--json` prints the same terminal document. If the job finished before
cancellation, the actual result wins.

On exit 72, check the last `ERROR_CODE=` line on stderr for `ERROR_CODE=outcome_unknown` to
distinguish a transport failure from CMD exiting 72. For a submission, stderr also carries a separate
`SUBMISSION_TOKEN=<token>` line. No terminal result or token is printed on stdout.
Earlier progress events or CMD output may already have been written. A requested report
is replaced with `{"type":"outcome_unknown","proto":1,"submission_token":"…","exit_code":72}`.
Use the token to reattach. An `attach --submission-token` for a token the daemon never recorded
exits 64 with `unknown_id`, so the caller may submit again; an automatic reattachment after
acceptance returns 72 instead. A control such as `cancel ID` has no submission token.
A daemon failure before acceptance, such as a gate plan it cannot save, returns 70
(`internal`) without a token line or an `outcome_unknown` report. A failure after insertion
that prevents a definitive reply returns 72. This includes failure to record a cancellation
after acceptance, when the original job may continue running. Confirmed rejections, exit 69 and
`not_submitted` leave any existing report untouched. They describe only
the current attempt. A prior attempt with the same token could still be running.

## Socket protocol (JSON lines, protocol 1)
- The CLI allows one second total for connect and hello. Once connected it never falls
  back locally. An unanswered hello returns 69 with empty stdout, after the wait above for the four
  submitting commands. After hello it waits
  for the operation's reply, including acceptance and terminal events. The optional
  status segment and live board keep their short refresh budget when rendering offline.
- Framing: UTF-8, one JSON object per line ending in `\n`, at most 1 MiB per line. Every message has
  `"type"`. A connection carries one hello exchange and then exactly one request; the server
  answers, streams events for streaming requests until a terminal event, then closes.
- Hello: client sends `{"type":"hello","proto":1,"client":"aspc","client_version":"0.1.0"}`; server
  answers `{"type":"hello","proto":1,"min_proto":1,"submission_tokens":true,"submission_fingerprints":true,"repro_env_guard":true,"server_version":"0.1.0","pid":1234}`. If the
  client's `proto` is outside `[min_proto, proto]` the server sends
  `{"type":"error","code":"version_skew","message":"…"}` and closes; `aspc` exits 78. Equal protocols
  with different versions are allowed. The CLI requires both `submission_tokens: true` and
  `submission_fingerprints: true` before sending an operation. Older protocol 1 clients
  ignore these fields and may omit tokens.
  A true `repro_env_guard` advertises that the daemon refuses a repro whose original environment it
  no longer holds. A false or omitted flag does not mean the daemon lacks that refusal, and the CLI
  accepts replies from older daemons that omit the flag.
- A daemon's hello also carries `"server":{"commit":"<40 hex>","state_dir":"/abs",
  "options":["caller_env","reason","follow","rejoin_ms","parent_job","limits"],"status_pages":true,
  "why_pages":true,"why_tokens":true,"maintenance":true}`.
  `commit` is the build. A client sends an option only when `options` names it, `status_page` only
  when `status_pages` is true, `why_page` only when `why_pages` is true, a submission token as its `id` only when `why_tokens`
  is true, and relies on the maintenance
  block only when `maintenance` is true.
  Empty and false fields may be left out. The protocol stays 1.
- Options travel beside a request, never inside it:
  `{"type":"with_options","options":{…},"request":{…}}`. A request with no options is sent as is.
  Every option is optional and an unknown one is `bad_request`:
  - `caller_env`: the caller's `HOME` and `PATH` and each variable named in the client's
    `client.pass_env` that the caller has set, for `submit_gate`, `submit_repro` and
    `serial_prove`. A name is exact: there are no wildcards, and no file of variables is read.
  - `reason`: why a control was made, 1 to 200 characters.
  - `follow`: true when the client prints output from the log.
  - `rejoin_ms`: how long to keep the request while its client is away.
  - `parent_job`: the job that the client of a `submit_gate` or `submit_repro` runs inside.
  - `limits`: `{"cpu":4,"memory":"2GiB"}`, either or both, for `submit_run` and `submit_gate`.
    A percentage or `auto` answers `bad_request`:
    `a run or a gate takes exact limits, such as 4 CPUs or 2GiB, not a percentage or auto`.

  `caller_env` changes what runs, so it is part of the submission fingerprint. The others are not.
  A client computes the fingerprint once and reuses it for every rejoin.
- Requests:
  - Each of `submit_run`, `submit_gate`, `submit_repro` and `serial_prove` takes a
    `submission_token` string. The ledger stores it alongside the request id and a fingerprint.
    `airspace_proto::Request::submission_fingerprint` computes the lowercase hex BLAKE3 digest
    of the compact JSON serialization of the decoded submission, including the token and the
    original environment, with fields in protocol declaration order and environment keys sorted.
    The ledger omits the environment itself.
    `{"type":"attach_submission","submission_token":"…"}` streams the existing request.
    It can carry three descriptors for run stdio. Gates ignore those descriptors.
    Automatic recovery also sends `"fingerprint":"…"` to verify the request and preserve
    any pending fail-fast reply. Explicit attachment omits it.
    `{"type":"cancel_submission","submission_token":"…","fingerprint":"…"}` requires a
    matching fingerprint and returns the terminal `run_finished` or `gate_finished` event,
    or an error. A missing cancellation fingerprint returns `bad_request`. Both operations
    are socket-only. An unknown token returns `unknown_id`. A racing submission may still be pending.
    Remote `serial_prove` requests must omit the socket-only submission token.
  - `{"type":"submit_run","submission_token":"…","argv":["cargo","test"],"cwd":"/abs","env":{"K":"V"},"threads":{"min":1,"max":8},"mem_bytes":null,"label":null,"fail_fast":false,"preemptible":true,"id":null}`
    sent with exactly three file descriptors (stdin, stdout, stderr) as SCM_RIGHTS ancillary data on
    the same `sendmsg` (SCM_RIGHTS is the Unix mechanism for passing open file descriptors over a socket).
    A request wrapped as `{"type":"with_options","options":{"follow":true},"request":{…}}` carries none.
  - `{"type":"submit_gate","submission_token":"…","repo":"/abs","gate":"unit","steps":[],"base":null,"env":{},"fallback_argv":null,"fail_fast":false,"deadline_ms":null,"guard":"report","label":null,"client":"ci"}`
    The optional `id` on gate submissions must be an unused `g-` id. Omitting it lets the daemon
    assign one.
  - `{"type":"attach","id":"…"}`. A client may send three descriptors with any attach, and a
    daemon ignores them for a gate. An older daemon refuses them for a gate with `bad_request` and
    `gate attach takes no stdio`. A client that meets exactly that answer before `accepted`
    attaches once more, on a new connection, without descriptors.
  - `{"type":"cancel","id":"…"}`, `{"type":"status"}`, `{"type":"queue"}`, `{"type":"why","id":"…"}`,
    `{"type":"doctor"}`.
  - `{"type":"status_page","section":null,"after":null,"limit":20}` (see Status limits and pages).
  - `{"type":"why_page","id":"…","after":null,"limit":200}` (see Status limits and pages).
  - Profiles: `{"type":"profile_list"}`; `{"type":"profile_use","name":"gaming","for_ms":null,"until":null}`
    (`until` is an RFC 3339 timestamp; at most one of `for_ms` and `until`).
  - Holds and limits: `{"type":"hold_starts","for_ms":null,"until":null}`, `{"type":"release_starts"}`,
    `{"type":"hold_threads","purpose":"build","threads":8,"for_ms":null,"until":"2026-12-11T15:40:00-06:00"}`
    (one of `for_ms` and `until` required), `{"type":"release_threads","purpose":"build"}`,
    `{"type":"limit","id":"g-…","threads":4}` (`threads` null clears; gates only).
  - Maintenance block: `{"type":"maintenance","action":"block","level":"drain","owner":"installer","reason":"upgrade","for_ms":600000}`.
    `action` is `block`, `open` or `show`; `level` is `drain` (accept nothing new) or `stop` (also
    start nothing), and a first `block` requires it. `owner` is 1 to 200 characters, and `for_ms`
    at most 20 minutes, the default. While a block is in force only its owner may change or open it;
    another owner gets `forbidden`. The request is socket-only. The reply is `applied`, with `op`
    `maintenance_block`, `maintenance_open` or `maintenance_show` after the action. For `show`,
    `detail` is `open`, or one sentence giving the block's level, end, owner and reason. See
    Maintenance block.
  - Serial lane: `{"type":"serial_list","repo":"/abs"}`,
    `{"type":"serial_add","repo":"/abs","step":"unit","unit":"…","reason":"…","evidence":null,"note":null}`,
    `{"type":"serial_remove","repo":"/abs","step":"unit","unit":"…"}`,
    `{"type":"serial_dismiss","repo":"/abs","step":"unit","unit":"…"}`,
    `{"type":"serial_prove","repo":"/abs","step":"unit","unit":"…","runs":3,"seed":null,"label":null,"client":null}`
    (streams like `submit_gate`).
  - `{"type":"submit_repro","id":"g-…","step":null,"shard":6,"label":null}` (streams like `submit_gate`).
  - `{"type":"config_set","key":"profiles.gaming.cpu","value":"12"}` (`value` is TOML value
    text; a bare word is read as a string).
  - `{"type":"dashboard_token","rotate":false}`.
  - Dashboard reads: `{"type":"gate_detail","id":"g-…"}`,
    `{"type":"log","id":"g-…","step":"unit","shard":6,"offset":0,"max_bytes":262144}` (`max_bytes`
    at most 524288), `{"type":"history","days":7}`. A `log` with an empty `step` and `shard` 0 reads
    the log of a run, for a local caller only; a remote one gets `unknown_id`.
- Streaming requests receive `{"type":"accepted","id":"…","state":"queued|running|ready|finished"}`
  followed by the events below. Run acknowledgements also include `"run":true`.
  A gate with a live parent receives `{"type":"applied","op":"parent_job","detail":"<parent job id>"}`
  immediately after acceptance.
  Queries receive one object of type `status`, `queue`, `why`, `why_page`,
  `doctor`, `profiles`, `serial`, `token`, `gate_detail`, `log`, `history`; for control writes
  `{"type":"applied","op":"<request type>","detail":"<short text>"}` (`maintenance` names its
  action, above); errors
  `{"type":"error","code":"<slug>","message":"…"}` with codes `version_skew`, `bad_request`,
  `unknown_id`, `unknown_shard`, `log_gone`, `decl_invalid`, `forbidden`, `internal`,
  `token_required`, `too_late`,
  `unknown_profile`, `submission_conflict`, `lint_unknown`, `outcome_unknown`, `result_truncated`,
  `inputs_full`, `maintenance`.
- `profiles`: `{"type":"profiles","active":{"name","source":"default|set","until":null|"<ts>","set_at"},
  "default":"desk","profiles":[{"name","builtin","built_in","enforced","cpu","memory_bytes","keep_free_cpu",
  "keep_cpus":"0-7,16-23","max_threads","margin_bytes",
  "new_work":"start|hold-heavy|hold-all","priority":{"<client>":"low|normal|high"}}]}` with every dial
  resolved for this host.
- `serial`: `{"type":"serial","repo","entries":[{"step","unit","reason","evidence","since","note"}],
  "proposals":[{"step","unit","gate","observed_at","failed_in_parallel":true,"passed_alone":true}]}`.
  A proposal is pending when a gate's guard proposed it and nobody wrote it (guard `report`, the
  default, or the writing client never re-attached); it stays until added or dismissed, at most 50 per repo, oldest
  dropped first.
- `token`: `{"type":"token","token":"<64 hex>"}`.
- Events (each carries `"id"`): `queued {position, of, reason, detail}`, `started {job, pid}`,
  `shard {step, shard, of, state, units, log, duration_ms?, exit_code?, reason?}` with state one of
  `queued|provisioning|running|passed|failed|interrupted|retrying|guard`, `preempted {reason}`,
  and the terminal events `run_finished {outcome, exit_code, waited_ms, wall_ms, peak_bytes, reason?}` and
  `gate_finished {result}` where `result` is the `gate_result` object above.
  If a gate result would exceed the frame limit, the server sends an abbreviated
  `gate_result` with the original outcome and exit code and a `ledger_record {path, id}`
  reference. The CLI includes the reference in JSON and reports, and retains the gate's
  exit classification. The summary omits shard and proposal details. Find the complete
  `request_finished` row by id in the ledger or its archives once the request finishes.
  With `--guard write` and proposals to apply, an oversized result instead returns
  `result_truncated` and identifies the full ledger row. Unapplied proposals remain eligible
  to become pending at the end of result retention.
- The client from `82a80e1` retains the lint failure and exit status from a newer daemon's
  abbreviated result. Its output omits the ledger reference. A daemon from `82a80e1` closes
  the connection when it cannot send the frame. It advertises the same hello version and
  capabilities as the newer daemon, so the newer client treats the disconnect as an unconfirmed
  outcome (72) if reattachment cannot recover a result. The completion is available in the
  daemon's ledger.
- `status` object: `{"type":"status","server_version","proto","mode","enforcement":{"state":"advisory|cgroup","reason"},
  "memory_model":"shadow|enforce","pressure":"open|paused|stopping",
  "host":{"threads","busy_threads","mem_total","mem_available","psi_mem_some_avg10","psi_mem_full_avg10"},
  "running":[{"id","job","kind":"run|shard","repo","gate","step","shard","of","threads","started_at","mem_current","label","argv"}],
  "queued":[{"position","id","job","kind","repo","gate","step","shard","since","reason","detail","need","label","command","threads"}],
  "conflicts":[{"name","active"}]}`. Every queued entry includes `need`, described under the status
  additions below. `label` appears only for runs with a label. `command` lists a run's program and
  arguments and is omitted for shards or when the list is empty. `threads` is the fewest threads
  the job starts with, regardless of what it waits for, and is omitted when this value is unavailable.
  `queue` returns `{"type":"queue","entries":[…same as queued…]}`. `why` returns
  `{"type":"why","id","waits":[wait records]}`, and `finish` once the request has ended.
- `status`'s `facts` also holds, each left out when empty: `memory_rule` (`shadow`, `hold` or
  `enforce`; `memory_model` says `shadow` for `hold`), `cpu_used` (CPUs), `memory_used` (bytes),
  `cpu` and `memory` (each `{"total","usable","limit","reserved","used","used_elsewhere",
  "free_to_start"}`), `running_cpu` (CPUs by job id), `gate_progress` (by gate id,
  `{"running","remaining_ms"}`), `profile` (the active profile as `profiles` lists it) and, on a
  summary page, `queued_jobs` (by job id, `{"label","argv","threads"}`).
- A finished run, gate or shard can carry
  `"used":{"cpu_seconds","cpu_peak","cpu_limit","memory_peak","waited_ms"}`; `cpu_limit` is there
  only when the step or the request stated one.
- A `why` or `why_page` reply carries `"waits_cut":true` when the time to read the stored waits ran
  out, so that some are missing. It is left out otherwise.
- A gate that ends at its deadline lists a `resource_interruptions` entry with `"kind":"deadline"`
  and the detail `ran X of the Y allowed; waited Z`.
- `why`'s `finish`:
  `{"step","shard","outcome","cause","exit_code","signal","log","run_dir","run_dir_gone","started_at","ended_at","shards":[…],"more_shards"}`.
  `cause` is one plain sentence. `log` is absent for a gate. `run_dir_gone` is present only when the
  run folder has been removed. A gate's `shards` holds its failed shards, at most 20, each with the
  same fields, and `more_shards` counts the rest.
- `status` additions, beside every key above: `"mode"` carries the active profile's name;
  `"sampled_at"` (the host reading's time); `"host"` gains `"name"` (host name) and `"mem_used"`;
  `"free_threads"` (measured idle threads after headroom, the profile's kept CPUs and thread cap, and
  held threads), `"kept_threads"`, `"margin_bytes"`;
  `"profile":{"name","source":"default|set","until"}`;
  `"holds":{"starts":null|{"until"},"threads":[{"purpose","threads","until"}]}`;
  `"gates":[{"id","repo","gate","label","client","state":"queued|running","submitted_at","started_at",
  "threads","limit","mem_current","steps":[{"step","state":"waiting|running|passed|failed|skipped",
  "threads_max","shards":[{"shard","state":"queued|provisioning|running|passed|failed|interrupted|retrying|guard","progress"}]}]}]`
  where `progress` is elapsed over the shard's duration estimate, 0 to 1, null when not running;
  each `queued` entry gains `"need":{"kind":"threads|resource|profile|hold|gate_limit|memory","name","need","free","total","holder","eta_ms"}`
  (`holder` is the request holding the resource, `eta_ms` the estimate until it frees, both nullable);
  `"serial":[{"repo","entries":<count>,"proposals":[…as in serial…]}]` for every repo with a gate in
  the last 7 days.
  `"facts":{"queued_survives_restart":{"ok","reason"}}`, `reason` only when `ok` is false. When they
  apply, `facts` also holds `"notes":[<sentence>]`, `"held":[{"purpose","by"}]` (`purpose` null for
  the hold on starts) and, on a status cut short, the full length of each list as
  `"totals":{"running","queued","gates","serial"}`.

### Status limits and pages

`aspc status --json` prints the short document: each of `running`, `queued`, `gates` and `serial` is
cut to 20 rows, `facts.totals` gives their full lengths, and each running `argv` keeps at most 12
arguments of at most 200 bytes. `--full` prints the whole document. `--section NAME` prints every
row of one list as `{"type":"status_page","section","rows":[…],"next":null}`.

On the socket, `status_page` takes `limit` from 1 to 200. With `section` null the reply is the short
`status` document. With a section (`running`, `queued`, `gates` or `serial`) the reply is a
`status_page` with the rows that follow `after`. Pass its `next` as the following `after`; `next` is
null on the last page. A page can end before `limit` so that it fits one message.

`why_page` takes `limit` from 1 to 200 and answers
`{"type":"why_page","id","state":"queued|running|ready|finished","waits":[wait records],"finish","next"}`.
It pages like `status_page`: pass `next` as the following `after`. `finish` comes on the first page
only. `state` is what `accepted` would say at that moment, and reading it attaches nothing. Older
daemons leave it out; those do not serve the log of a run either. A local caller can give a
submission token as `id`. The reply then has the request's id, and nothing is attached or recorded.
An id that names a request comes before a token, but text that starts with `mcp-` is a token first. `why` still answers in one
reply, and with `result_truncated` when that reply would be over 1 MiB.
- `gate_detail`: `{"type":"gate_detail","id","repo","gate","label","client","state":"queued|running|finished",
  "outcome","submitted_at","started_at","finished_at","limit","seed",
  "steps":[{"step","state","needs","threads_max","shards_total","shards_done","wall_ms"}],
  "shards":[{"step","shard","of","serial","guard","units","state","threads","attempts","queued_at",
  "started_at","finished_at","estimate_ms","exit_code","log","waits":[{"reason","ms"}]}],
  "lint":[…as in gate_result…],"proposals":[…as in serial…],"result":null|<gate_result>,
  "guard":"write|report|off"}`. Kept for `result_retention` after the gate ends. A shard's `guard` is
  true for every part and unit that the guard ran again. The gate's `guard` is its mode, left out by
  older daemons and for `serial prove` and `repro`; `attach` writes no proposal of a gate whose mode
  is not `write`.
- `log`: `{"type":"log","id","step","shard","path","offset","data","eof","size_bytes"}`; `data` is
  UTF-8 with invalid bytes replaced, starting at byte `offset` of the shard's log; `size_bytes` (an
  integer) is the log file's total size in bytes at the moment of the read, so a reader can compute
  a tail offset. The read took `size_bytes - offset` bytes, at least 0 and at most `max_bytes`;
  replaced bytes make the length of `data` differ from that. A run or shard that has not been
  launched, or ended before its launch, has an empty `path` and `data`, `size_bytes` 0 and `eof`
  true. A step or shard that the gate does not have, or any step of a run, is `unknown_shard`; the
  message says which. A log whose file was removed, or replaced by
  something other than a regular file, is `log_gone`. A gate with an empty `step` is
  `bad_request`.
- `history` (also what `aspc report --json` prints):
  `{"type":"history","from","to","days","gates":{"count","wall_ms","one_at_a_time_ms"},
  "hourly":[{"hour","threads","busy_avg","held_avg"}],
  "held_windows":[{"purpose","threads","from","to"}],
  "waiting_per_day":[{"day","waited_ms","by_reason":{"<reason>":ms}}],
  "slowest_units":[{"repo","step","unit","median_ms","runs"}],
  "memory":{"mode","days_recorded","days_required":7,"paused_starts","waited_starts",
  "stops":[{"ts","repo","step","job","bytes"}]}}`. `one_at_a_time_ms` is the sum of every shard's
  duration; `slowest_units` holds the ten units with the highest median; `days_recorded` counts
  distinct days present in `decisions.jsonl`. Hours and days are UTC; a reader localises them.
  `held_windows[].to` is `null` while the hold is still open. `history` can also hold
  `memory_rule`, `refused_calls` (`[{"op","target","client","result","count","first","last"}]`) and
  `suggested_values` (`[{"repo","step","runs","missing","lines"}]`): the `request` and `limit` lines
  that past runs of a step suggest. A step with fewer than 10 runs has `missing`, how many more are
  needed, and no lines. An `hourly` entry also holds
  `idle_waiting_ms` and `idle_waiting_thread_ms` (see Durable logs); both are absent when no row of
  that hour recorded them, which is not the same as zero. `missed_starts` (milliseconds by wait
  reason) is left out in the same way. `corrected`
  (`{"idle_waiting_ms","idle_waiting_thread_ms","missed_starts"}`) holds the same three figures
  counted from the threads idle since the sample before. It sums only the rows that recorded it, and is absent
  when none did. `aspc report` prints both counts and labels the second one
  `corrected`.

## Wait reasons
| Reason | A job waits because |
|---|---|
| `cpu` | Fewer CPUs are free than its minimum, the profile's CPU limit is in use, processor pressure is over `cpu.crowded` (jobs then start one at a time), or `cpu.max_jobs` jobs already run. |
| `memory` | The memory rule (`hold` or `enforce`) or the profile's memory limit has no room for it, or a stated memory limit cannot be set. |
| `resource:<name>` | A pool, capacity or port block is full. |
| `profile` | The active profile's CPU limit, kept CPUs or `new_work` policy holds it. |
| `hold` | New starts are held. |
| `held` | It would fit without the threads held for a named purpose. |
| `gate_limit` | A limit of its gate or request is reached: `limit`, or `--cpus` or `--memory`. |
| `pressure` | Memory pressure paused new starts while memory was short, or the disk is stalled. |
| `start_burst` | A large or unknown start is still unobserved. |
| `age_limit` | An older entry past `queue.backfill_age_limit` gets first claim. |
| `reconciling` | The daemon is reconciling after a restart. |
| `engine_busy` | The in-process engine lock is held. |
| `not_attached` | No client supplied the stdio of a ready run. |

The record's `detail` names the cause and the level that set it, for example
`needs 8 CPUs; the gaming profile allows 4; fits in desk`. A step waiting for its `needs` is not a
queue wait and is not recorded.

<a id="durable-logs-read-by-other-parts"></a>

## Durable logs
- `waits.jsonl`, one object per change of a request's wait state:
  `{"ts":"…","event":"wait|admit|leave","id","job","kind","repo","gate","step","shard","reason","detail","position","queue_depth","busy_threads","threads","mem_available","mode","waited_ms"}`.
  `waited_ms` is set on `admit` and `leave`. Appended and flushed per line, never rewritten.
- `utilisation.jsonl`, one object per `history_interval` (60 s):
  `{"ts","threads","busy_avg","busy_max","mem_total","mem_available_min","psi_mem_some_avg60","running","queued","mode","enforcement","idle_waiting_ms","idle_waiting_thread_ms","missed_starts","disk_trips","disk_clears","jobs_used_avg","jobs_unseen_avg","jobs_ended_avg","corrected"}`.
  `idle_waiting_ms` is the time a thread was idle and allowed while a request waited only for a
  thread (reason `cpu`, or `profile` with fewer threads free than it needs); `idle_waiting_thread_ms` is the same in thread-time. `jobs_ended_avg` is the threads counted
  as idle because the jobs that used them have ended, though the measured busy time, an average over
  `cpu.window`, still holds that use. `idle_waiting_ms`, `idle_waiting_thread_ms` and `missed_starts`
  take idle threads from that average. `corrected` holds the same three figures for the time since the
  sample before: its idle threads are those of that time alone, and its reason is the one a job waited
  for once the starts at that sample were made. Threads granted to a job that it does not use are idle
  in both.
- `decisions.jsonl` (memory decisions):
  `{"ts","kind":"admit|pause|resume|stop|cap","job","would":"admit|wait|pause|resume|stop","enforced":false,"mem_available","cushion","growth_sum","estimate","psi_some","psi_full","detail"}`.
  `enforced` repeats `memory.mode`; the `cap` row of a `run` with `--memory`, and a row whose `detail` begins
  `ceiling`, are applied in either mode.
- In `waits.jsonl` and `utilisation.jsonl` the `mode` value is the active profile's name.

## Maintenance block
`<state>/maintenance.json` holds `{"owner","reason","boot_id","until","level"}`. While it is valid
no submission is accepted. At level `drain`, accepted work goes on: later gate steps and setup hooks
still start. At level `stop`, nothing starts. It ends at `until` or at a reboot, and the daemon then
removes it. `for_ms` is at most 20 minutes. A file that cannot be read blocks new work, for at most
20 minutes. `status` shows the block in `facts.notes`.

## State folder
| File | Holds |
|---|---|
| `engine.lock` | The one engine that may use the folder. |
| `daemon.json` | `{"pid","boot_id","starttime","version","unit"}` of the last daemon to take the folder. It stays after the daemon ends, and no in-process engine opens a folder that holds it. |
| `ledger.jsonl` | Rows `{"v":1,"rec":{…}}`. See [Ledger compaction](#ledger-compaction). |
| `ledger.<time>.<number>.jsonl` | An archive: the whole ledger as it was before a compaction. The newest 8 stay. |
| `ledger.pending` | A compaction that has not finished. The next start removes it. |
| `waits.jsonl`, `decisions.jsonl`, `utilisation.jsonl` | See Durable logs. |
| `estimates.json` | Duration and memory estimates. |
| `dashboard.token` | Mode 0600, only once minted. |
| `maintenance.json` | The maintenance block. |
| `switch.json` | A switch of versions that has not finished. |
| `runs/<request-id>/` | The plan, the manifest of units, ports and seeds, and for each job `<job>.launch.json`, `<job>.log`, `<job>.idx` and `<job>.<nonce>.exit`. |

None of these saves a launch environment or a hook's output as environment data. Command arguments
and job logs are recorded as they are, so a command that prints a value puts it in its log.

Builds from before 2026-12-13 did save environment names and values in plain text. The version
number of the ledger rows did not change since, so only the content of a file shows whether it holds
some. `aspc doctor` looks for them.

| Where | What older builds saved | What removes it |
|---|---|---|
| `ledger.jsonl`, in `request_submitted` and `job_queued` rows | The environment of each request and job. | The next switch by `aspc upgrade`, or `aspc state purge-legacy`. The rows stay, with an empty `env`. |
| `ledger.<time>.<number>.jsonl` and `ledger.jsonl.1` | Copies of those rows. | The same. |
| `runs/<request-id>/plan.json` and `manifest.json` | The environment of each shard. | Each start of the daemon. |
| `hooks/`, in `.log` files | The output of setup hooks, which can hold exported values. | A start of the daemon moves them to `legacy-quarantine/`. Only `aspc state purge-legacy` deletes them. |

`aspc state purge-legacy` needs the daemon to be stopped.

The stored log of a job holds at most `[logs] max_bytes` of output (1 GiB; `"off"` for no cap). At
the cap airspace adds `airspace: log cut at SIZE; the job keeps running and later output is dropped`
on the stderr channel. The job keeps its exit code, and a client following it is told that the log
is incomplete. Gate shard logs and teardown hook logs are capped the same way.

### Ledger compaction
Once an hour the daemon removes the run folders of requests that ended 7 days ago. A request is
**forgotten** when it has ended, its result has expired, no client follows it and its run folder is
gone. The daemon then holds only its id, token, fingerprints, end time, outcome, exit code and
profile. `attach` and `cancel` answer `unknown_id`, as for any expired request, and `why` still gives
the outcome. 30 days after its end, that and its token are dropped too. A request stays as it is while
a live resource instance still needs its environment, while a `repro` of it is not forgotten yet, or
when its end could not be recorded.

After the same hourly pass, when `ledger.jsonl` is larger than `[sampler] rotate_bytes`, the daemon
writes a smaller one:

| Stays, in the order it was written | Goes |
|---|---|
| Every row of a request that is not forgotten. | `daemon_started` and `config_set` rows. |
| `request_submitted` and `request_finished` of a forgotten request until 30 days after its end, with an empty `steps` and `serial_proposals` for a gate, and the row of who cancelled it. | The other rows of a forgotten request, and all of them after the 30 days. |
| The last `profile_set`, each hold that is not released, each proposal that is not resolved, each live resource instance, and the `control` rows that set the profile and the holds in force. | What a later row replaced, released, resolved or destroyed, and all other `control` rows. |

- The new file replaces the old one only when it is at most half as large. Otherwise nothing changes,
  and the next pass tries again.
- The first pass after a start never compacts, so a daemon that keeps crashing at its start does not
  rewrite its ledger.
- The old file becomes an archive before the new one takes its place. A daemon that dies at any point
  starts again with either the whole old ledger or the whole new one.
- When the disk is full or a write fails, the old ledger stays in use. The daemon logs one warning
  until a compaction works again, and goes on accepting work.
- `history` reads the archives and the ledger together, and counts what is in several of them once.
  What is only in an archive that was removed is gone.
- An explicit `--id` can be used again once no row of `ledger.jsonl` names it.

An older version opens a compacted ledger, because the rows and their kinds are the same. It shows a
forgotten request as an expired one without its waits, and a forgotten gate without its steps. It
keeps the token of every request in the file for good, but knows no token that was dropped. It never
compacts, and it leaves the archives where they are.

## Units and process groups
`packaging/airspace.service` runs the daemon (`Type=notify`, `KillMode=process`,
`OOMPolicy=continue`, `Restart=on-failure`, a file store of 2048 descriptors that is preserved). It
wants `airspace-jobs.service` and has no `Delegate=`. `packaging/airspace-jobs.service` only runs
`sleep infinity` with `Delegate=yes`, `DelegateSubgroup=holder`, `KillMode=process`,
`OOMPolicy=continue`, `Restart=no` and `RefuseManualStop=yes`. It needs systemd 254 or later. A
daemon running as `X.service` uses `X-jobs.service`. It is that service's daemon only when its
cgroup path ends in `X.service` and systemd names its pid as the unit's main process; any other
process has no holder and is advisory. One daemon at a time owns a holder, by a lock on
`$XDG_RUNTIME_DIR/X-jobs.lock`.

The groups under `airspace-jobs.service`:

| Group | Holds |
|---|---|
| `holder/` | The sleeping process. |
| `jobs/shims/` | Shims only. |
| `jobs/req-<request-id>/<job-id>/` | The processes of one job or hook. |

No process sits in `jobs/` or in a request's group. An id that is not 1 to 200 characters of
`[A-Za-z0-9._-]` is replaced in the path by the first 32 hex characters of its BLAKE3 hash. A
request group's `cpu.weight` is the sum of its jobs' weights, and nothing else is set there. The
daemon creates no group and enables no controller under `airspace.service`. It writes
`cgroup.kill` only to one job's group.

While the holder is ready, every command has its own group; in advisory mode the group has a CPU
weight and no limits. A `run` with `--memory` waits while no limit can be set, whatever the reason.
While the holder is down, running jobs keep their groups, and a new job without `--memory` has no group
of its own: it runs in the group of `airspace.service`. The daemon and those jobs share that one
group, so an out-of-memory kill there can take the daemon as well as the jobs. systemd cannot start
the holder again while processes are inside it; the daemon starts it when the last one ends.

Do not stop `airspace-jobs.service` while jobs run. systemd refuses a manual stop, but
`systemctl --user kill airspace-jobs.service` signals every job, and no setting can prevent that.
Install, upgrade and rollback never stop, restart, rewrite or remove the holder.

A program that finds a job from `/proc/<pid>/cgroup` accepts both layouts, with this pattern on the
line:

```text
0::(/(?:[^/\n]+/)*airspace(?:\.service/jobs|-jobs\.service/jobs/req-[^/\n]+)/j-[0-9A-Za-z-]+)\n?
```

## Install layout and upgrade
`~/.local/lib/airspace/<commit>/` holds `bin/aspc`, `bin/airspaced`, `units/airspace.service`,
`units/airspace-jobs.service`, `install.sh`, `uninstall.sh` and `MANIFEST.json`:

```json
{"format":1,"commit":"<40 hex>","version":"0.1.0","files":{"bin/aspc":"<sha256>"},
 "restart_safe":true,"state_epoch":1,"shim_proto":1,"inputs_format":1}
```

- The links `current` and `previous` name a version folder and are replaced by rename.
  `~/.local/bin/aspc` and `airspaced` link through `current`.
- The first import on a plain install saves it as `legacy-<8 hex of airspaced's checksum>/`, with
  its binaries, unit, drop-ins and `machine.toml`, and `restart_safe: false`.
- When a version is replaced, its `saved/` folder takes the service unit, drop-ins and
  `machine.toml` that were active. The holder unit is not part of a switch.

`aspc import DIR` checks every checksum of the bundle and copies it into the layout.
`packaging/bundle.sh [--allow-dirty] OUT` builds a bundle.

`aspc upgrade --when-safe [--to COMMIT] [--no-ci-fence] [--json]` switches to an imported version,
without `--to` the one imported last; importing a version again makes it the newest. It refuses to
run inside an airspace job. It goes in this order:

1. Runs every fence program with `fence`, then asks each `status` until all are idle.
2. Blocks submissions. It uses `stop` at once, and jobs keep running, when both versions are
   `restart_safe` with the same `state_epoch`, `shim_proto` and `inputs_format`, the running daemon
   is the installed one, the holder unit is active and queued work would survive. Otherwise it uses
   `drain` until accepted work has finished, then `stop`, and waits until the old job group is empty.
3. Switches units and links, starts the daemon and checks its health. A version that fails the check
   is replaced by the previous one. The new version must keep queued work over a restart only if the
   running version did; otherwise that is a note. On the way back, lost jobs, lost queued requests
   and a store that does not work are notes, and the exit code is 1.
4. Removes the block and runs every fence program with `release`.

If ledger files hold environment values that an older build saved (see [State folder](#state-folder)),
the switch stops the old daemon, clears the values and then starts the new version. Every row stays,
with its id and its place, and running and queued work stays as in any switch. It says how many
records and files it cleared. If the daemon does not stop, another process keeps the state folder for
5 seconds, or a file cannot be read or replaced, it says what is left and starts the new version all
the same; the exit code does not change. If the new version then fails and the old one comes back,
nothing more is cleared. If the command is killed while it clears, no row is lost, and the next
`aspc upgrade` ends the switch. When the wanted version already runs, nothing is stopped: the command
only says how many records hold values.

If `legacy-quarantine/` holds logs of old setup hooks, `aspc upgrade` names the folder and the command
that deletes it, and deletes nothing.

While it waits for accepted work it says what holds it back: how many jobs run, how many requests
are queued and how many gates are open, naming up to three of each, or the process id and program
name of a command the daemon still runs.

It waits at most 15 minutes for the fences and accepted work. `release` runs on every path that ends
the command. Submissions made meanwhile wait up to 20 minutes. A daemon from before the maintenance
block cannot be blocked: upgrade waits until accepted work has finished, the old job group is empty
and the fences are idle, then moves its socket aside, waits up to 45 seconds for connected clients
to leave, looks again, and only then stops it. If a client stays or new work has appeared, the socket
goes back and upgrade tries again. A switch that did not finish is recorded in `<state>/switch.json`,
and the next `aspc upgrade` finishes or undoes it first. It holds the new version to the earlier
jobs and queued requests only in the same boot and while the switch's block lasts (at most 20
minutes). To roll back, pass `--to` with the name that the `previous` link points to.

A version from before the guard ran parts of a shard cannot go on with an unfinished gate in which
the guard has already run something again or skipped something: it does not start, so the switch
fails its health check and goes back. Let such a gate end, or cancel it, before a rollback. Upgrade
waits for it only when it uses `drain`, not when it uses `stop`. A finished gate is no obstacle. The
older version warns that it `could not migrate legacy artifact` for that gate's `plan.json` and
starts. The newer version goes on with gates of the older one by the older rule.

| Exit | Meaning |
|---|---|
| 0 | Switched, or already on that version. |
| 75 | Not switched: not safe within the time limit, or another upgrade is running. The installed version is as this command found it, but the service may have been stopped and started again. If an unfinished switch back cannot go back yet, the version that failed its health check may still be the one running. |
| 1 | The new version failed its health check, or installing its units, moving the links or reloading systemd failed. The previous version was restored and is running. |
| 70 | The service is down and needs a person, or an internal error ended the command, such as an unreadable boot id, a failed `systemctl` query or a switch journal that cannot be written. Only an outage says `<unit> needs a person` and names the folders, the unit, the command that starts it and any process left. An internal error does not mean that upgrade stopped the service. |
| 64 | Usage error, or no fence program. |
| 65 | The bundle or version folder is damaged. |
| 129, 130, 143 | Interrupted before the service was touched. SIGHUP acts like SIGTERM, with 129; under `nohup` it is ignored. |

With `--json` it prints a `{"type":"step","step":…}` line for each step and a last
`{"type":"result","exit_code","message","from","to","outside"}` line. `outside` lists commands that
`aspc run` started unmanaged because no daemon was there.

A fence program is an executable in `${XDG_CONFIG_HOME:-$HOME/.config}/airspace/upgrade.d/`, owned by the user
and not writable by others. It is called as `PROGRAM fence`, `PROGRAM status` or `PROGRAM release`, with no
input, 30 seconds, `AIRSPACE_UPGRADE_ID`, and `AIRSPACE_UPGRADE_UNTIL` (seconds since 1970, at most
20 minutes ahead).

- `fence` stops new CI jobs and exits 0 once that holds. It may be called again with a later time.
  The fence stays while `airspace.service` stops and starts, so it is not made by stopping a unit
  that service wants. It ends by itself at `AIRSPACE_UPGRADE_UNTIL`, also after a reboot.
- `status` exits 0 when every runner is idle and 75 when one is busy. Any other result, or a
  timeout, means unknown, and upgrade waits.
- `release` undoes the fence. It may be called more than once, or without a `fence` before it.

Without a fence program, upgrade needs `--no-ci-fence`.

## Setup

`aspc setup [--yes] [--dry-run] [--no-ci-fence] [--json]` checks this machine, asks how airspace
should be set up, shows the plan, which is every step with its commands, and takes the steps after
a yes. `--dry-run` ends after the plan. `--yes` asks nothing and takes the steps. Without a terminal
and without `--yes` it shows the plan and exits 64 with
`nothing was changed; to make these changes without questions, add --yes`. It refuses to run inside
an airspace job.

The path of the running program says what there is to install. In an unpacked release, which has
`MANIFEST.json` beside `bin/`, it is that release, with its license files in `../licenses`. The
installed program offers only what is still missing. Any other program is refused when nothing is
installed.

### Checks

| Name | Passes when |
|---|---|
| `platform` | Linux on x86-64 or 64-bit ARM. |
| `account` | Not started with `sudo`. A plain root login passes, and jobs then run as root. |
| `systemd` | systemd 254 or newer. |
| `user-manager` | `systemctl --user show -p ControlGroup --value` answers a path within 5 s. |
| `cgroup` | cgroup v2 is mounted and the user manager's group has the `cpu` and `memory` controllers. |
| `path` | `~/.local/bin` is on `PATH`. Not required: setup prints the line to add and edits no shell file. |
| `install` | What is there is nothing, a version and commit, or an older install without version folders. Files that setup does not know fail. Where nothing is installed, so does a held service name: setup goes ahead only when systemd reports the unit `not-found` and not active, and no file of its name is in the unit folder or in another user unit folder that systemd searches. The check says what it found and how to go on; a first setup that stopped halfway ends here until its service file is removed. A state that cannot be read fails. |

All checks are shown, each with its fix when it fails. When a required one fails, setup exits 1
with `nothing was changed`.

### Questions

Questions are asked on the terminal itself (`/dev/tty`), so they work when stdin is a script. Each
is asked only when it applies, in this order. Enter takes the default.

| Question | Meaning |
|---|---|
| How much of this machine may airspace use? | The value of `profiles.desk.max_threads` (the older name of `cpu`): the present limit (default), half of the threads, or a number from 1 to the present limit. A step writes it only when it differs. Not asked by the installed program when `machine.toml` states a limit. |
| Start airspace now, and each time you log in? | Default yes. Not asked when an installed airspace answers. No installs without starting. |
| Keep airspace running after you log out? | Default yes: lingering, which agents and jobs over SSH need. Not asked when lingering is on. |
| Switch from A to B now? | Asked for an install of another commit. Default yes, or no when the release has a lower version. No keeps the installed version and only adds the new one beside it. |
| Do CI runners on this machine start jobs through airspace? | Asked after a yes to the switch, unless a fence program exists or `--no-ci-fence` is given. `No` plans the switch with `--no-ci-fence`. `Yes` or `I am not sure` (default) leaves the switch waiting for a program that pauses CI jobs (see Install layout and upgrade). |
| Connect Claude Code? Its plugin sends heavy builds and tests through airspace. | Default yes. Asked when `claude` is found and has no plugin named airspace (see Agents). |
| Connect NAME? | Asked for Codex, then Cursor. `1` read only (default), `2` may also start and cancel its own jobs, `3` no. Choice 2 says: `Those jobs run as you, outside the agent's sandbox, and the agent may not ask you first.` |
| Make these changes? | Asked last, below the plan, when it has a step. Default no. Only `y` or `yes` goes on; no says `nothing was changed` and exits 0. |

Three unusable answers to one question, or the end of input, exit 64 with
`no usable answer; nothing was changed`.

`--yes`, `--dry-run`, `--json` and a missing terminal ask nothing. The plan then keeps the present
limit, starts airspace and keeps it running after logout, and connects no agent. Only `--yes` then goes on. It switches an existing install only when
a fence program exists or `--no-ci-fence` is given, and never to a lower version; setup then names
`aspc upgrade --when-safe --to COMMIT` as the way to go back.

### Agents

An agent is found when `claude` or `codex` is in a folder of `PATH`, and Cursor when `cursor-agent`
is, or `~/.cursor` is a folder. Relative `PATH` entries are not searched. One that is not found is
not mentioned.

Setup registers the server as `~/.local/bin/aspc` by its absolute path, because an agent started
from a desktop may not have that folder on `PATH`. Read only is `mcp`, and submitting is
`mcp --allow-submit`. For Cursor the arguments end with `--root ${workspaceFolder}`. Codex gets no
`--root`, so jobs may run in the folder Codex starts the server in.

| Agent | Read before asking | Connected by | Left as it is |
|---|---|---|---|
| Claude Code | `claude plugin list --json` | `claude plugin marketplace add mayberuk/airspace --json`, then `claude plugin install airspace@airspace --json`. Each succeeds with `"outcome":"ok"` on its last line. | `airspace@airspace` is installed, or another enabled plugin is named airspace, because two hooks would both rewrite commands. Setup names it. |
| Codex | `codex mcp get airspace --json`, where exit 1 means no entry | `codex mcp add airspace -- COMMAND ARGS` | An entry named airspace exists. Of a different one setup says only that it differs, with the command that replaces it, because `codex mcp add` overwrites without asking. |
| Cursor | `~/.cursor/mcp.json` | Creating that file, mode 0600, with `mcpServers.airspace` | The file exists, or `~/.cursor` is a link. Setup prints what to add and writes nothing. |

The programs get `/dev/null` as stdin and 60 seconds, after which setup ends them and what they
started in their process group. Their output can hold other servers' settings, so it is not shown:
a failure shows the last line, with the command to run by hand. Nothing of another entry is shown,
neither its command and arguments nor its environment or URL, because they can hold credentials.

With `--yes`, `--dry-run`, `--json` or no terminal, the plan has no agent step. With `--yes`, setup
runs the reads and says for each agent found how to connect it by hand, or why it is left. These
lines follow the plan, on stderr with `--json`. Without `--yes`, when nothing can be asked, no agent
program is run.

### Plan

The text output is the check list, then `This is what setup will do:` with numbered steps and their
commands, or `There is nothing to do.`. With `--json` it is one line:

```json
{"type":"setup_plan","from":null,"to":{"commit":"<40 hex>","version":"0.1.0"},
 "checks":[{"name":"systemd","ok":true,"required":true,"detail":"version 257","fix":null}],
 "steps":[{"id":"install","title":"Install airspace 0.1.0 and start it","commands":["…"],"waits_for":null}]}
```

`from` is the installed version, or null when there is none or it has no version folders. `to` is
the release to install, or null for the installed program. `steps` is empty when a required check
failed. `waits_for` is null, or says in words what the step still needs.

| Step id | Planned when |
|---|---|
| `limit` | The thread limit changes. |
| `install` | Nothing is installed. Its commands are those that the release's `install.sh --dry-run` lists. |
| `import` | Another commit is installed, and the release is not the version imported last. Its commands come from the installer too. |
| `switch` | Another commit is installed, unless the switch was declined. |
| `start` | An existing install does not answer. |
| `licenses` | The release has license files, and the install's `licenses/<commit>/` holds none. |
| `linger` | Lingering is off. |
| `claude`, `codex`, `cursor` | The person chose to connect that agent, and it is not left as it is (see Agents). |
| `doctor`, `first-job` | There is another step that waits for nothing, and airspace will be running. |

### Steps

Right before the first change setup checks everything again. When the installed version, the
release's manifest or a step is no longer what the plan showed, it exits 1 with
`the install changed while you were deciding; run setup again`. There is then one more check when
setup runs from a release: its checksums are verified before any change, and setup exits 65 with
nothing changed when one does not match. A plan that starts with `import` or `switch` leaves this to
the import, which verifies them before it writes anything. The steps are taken in the order of the
plan:

- `limit` sets `profiles.desk.max_threads` as `aspc config set` does.
- `install` runs the release's `install.sh --enable`, or `install.sh --no-start` when starting was
  declined. When it fails, no link to the new version is left, unless only its last command,
  `systemctl --user enable`, failed: airspace then stays installed and running, and setup says that
  it is not enabled at login, names the command that enables it, and exits 1.
- `import` and `switch` are `aspc import` and `aspc upgrade --when-safe`. Setup itself writes no
  link and no unit of an existing install. A switch that waits is skipped, and setup prints the
  command to run later; the running version and its links stay as they are.
- `start` runs `systemctl --user daemon-reload` and `systemctl --user enable --now UNIT`, then waits
  up to 30 s for an answer. It is skipped when airspace answers by then, for example after a switch.
  Setup then names the command that starts it at login, and does not run it. When the unit is active
  and airspace is unreachable at the socket, the step fails and runs neither command.
- `licenses` copies the regular files of the release's `licenses/` to
  `~/.local/lib/airspace/licenses/<commit>/`, all or none. A link among them is refused. A release
  without the folder gives a warning.
- `linger` runs `loginctl enable-linger` and says how to undo it. When that is refused, setup says
  what an administrator can run and goes on.
- `claude`, `codex` and `cursor` read the agent's state again, then connect it as under Agents. A
  step is skipped when the agent is connected by then or has something else under the name, which
  stays. A step that fails undoes nothing and leaves the exit code unchanged.
- `doctor` runs `aspc doctor`. A check that fails is named, and the first job is not run.
- `first-job` runs a small command through airspace and shows its output.

A step that fails ends setup, except `linger`, `claude`, `codex` and `cursor`. The message lists the steps done before it. Running
setup again is safe: it plans only what is missing, or, after a first install that stopped halfway,
refuses and says how to go on.

A signal before the first change ends setup with `nothing was changed`, and ends an agent program
that setup is reading from, with what that started in its process group. During a step, setup lets
the step end, stops before the next one and lists what was done. The switch keeps the rules of
`aspc upgrade`.

With `--json`, each step gives a line after the plan, and the last line is the result. When setup
ends before the first change, stdout holds only the plan.

```json
{"type":"step","step":"install","state":"done","detail":"airspace 0.1.0 runs"}
{"type":"result","exit_code":0,"message":"setup is done"}
```

`state` is `done`, `failed` or `skipped`. The lines of `aspc upgrade --json` come before the one of
`switch`, without `state`; its result line is left out, and its message is the `detail`. The output
of other commands goes to stderr.

### Exit codes of setup

| Exit | Meaning |
|---|---|
| 0 | Done, nothing to do, declined, or `--dry-run`. Also when the person said that CI jobs may use airspace, so that the switch waits. |
| 1 | A required check failed, the program is not part of a release and nothing is installed, the release's `install.sh --dry-run` failed, the install changed since the plan, or a step that ends setup, other than `switch`, failed. |
| 64 | Usage error, run inside a job, no terminal and no `--yes`, no usable answer, or an unsafe fence program. Nothing was changed. |
| 65 | The release or the installed version is damaged. Nothing was changed. |
| 75 | `--yes` added the new version and did not switch to it, because there is no fence program and no `--no-ci-fence`. |
| 129, 130, 143 | Interrupted by SIGHUP, SIGINT or SIGTERM. The message says what was changed. |
| other | The exit code of `aspc upgrade`, unchanged. A failed switch can also give 1, 64, 65 and 75; the message then lists the steps done before it. |

## airspace.toml (schema version 1)
```toml
version = 1                       # required

[defaults]                        # optional, repo-specific values only
timeout = "30m"                   # per shard attempt
threads = 1                       # number or "A..B"
shard_target = "60s"
guard = "report"                  # write | report | off

[resources.mysql]                 # name: [a-z0-9][a-z0-9-]{0,31}
setup    = "scripts/airspace/mysql-create.sh {name}"   # prints KEY=VALUE lines
teardown = "scripts/airspace/mysql-drop.sh {name}"
pool     = 4                      # most instances alive at once; default 1

[resources.e2e-ports]
ports = 20                        # a block of N free TCP ports per lease

[resources.shared-db]
capacity = 2                      # fallback: at most N concurrent users, no isolation; 1 = exclusive

[steps.unit]                      # id: [a-z0-9][a-z0-9_-]{0,63}
run     = "bun test --timeout 30000 {units}"   # required; run by /bin/sh -c in dir
needs   = ["install"]
units   = ["scripts/**/*.test.ts", "go:./internal/..."]
uses    = ["mysql", "e2e-ports"]
threads = "2..6"                  # per shard; the scheduler picks from measured idle
mem     = "2GiB"                  # same setting as request.memory; a step with it has no memory ceiling
# request = { cpu = 2, memory = "2GiB" }  # what a shard normally uses; state mem or request.memory, not both
# limit   = { cpu = 4, memory = "4GiB" }  # the most a shard may use
# report  = "reports/unit-{shard}.xml"    # JUnit XML file a shard writes, read for test times
env     = { WEBAPP_E2E_PORT_BASE = "{port_base}" }
dir     = "."                     # relative to the repo root
timeout = "20m"
shards  = "auto"                  # "auto", N, or "A..B"
rerunnable = true                 # may be stopped and re-run under pressure
# grow    = true                  # the tests can take on threads while they run (see Growing runs)

[gates]
unit  = ["vet", "unit"]
final = ["typecheck", "unit", "integration", "e2e"]

[lint]
gate  = "report"                  # report | fail
allow = ["fixed-tmp-path"]        # rules switched off for this repo
```
- A resource is exactly one of: hooked (`setup`, optional `teardown`, optional `pool`), `ports`, or
  `capacity`. Any other combination, an unknown key, an unknown resource in `uses`, an unknown step
  in `needs` or `[gates]`, a cycle in `needs`, or an unknown placeholder is a validation error
  (exit 65) naming the file, line and key.
- `request` and `limit` take `cpu` (a number of CPUs above 0) and `memory` (a size). Neither has a
  default. `mem` is the older name of `request.memory`; giving both is an error:
  `mem and request.memory are the same setting; state only one of them`. A limit below its request
  is an error, such as `the limit of 512MiB is below the request of 2GiB`.
- `report` has no default. It names a path inside the repo, or else the error is
  `report must be inside the repo`; it may use the placeholders of `run`, but not start with
  `{tmpdir}` or `{gatedir}`. The report of a shard that ran to its own end, passed or failed,
  gives the time of each test file, which the next run uses to share files between shards. A report that is missing, outside the repo, a
  symlink, not a regular file, over 32 MiB, unchanged since the shard started, not valid XML, or
  without a time for any of the shard's files gives one warning, and timing falls back to the
  shard's own duration.
- `units`: entries are globs relative to `dir` (globset syntax, `**` crosses directories, `*` does
  not cross `/`, `{a,b}` alternation); an entry starting with `go:` is a Go package pattern expanded
  with `go list` in `dir` into `./relative/package` paths. A unit is one file or one Go package.
  `go` is looked up in the absolute entries of the submitting caller's `PATH` and runs with their
  `HOME` and `PATH`, in the daemon and in the client; a caller that sent no `PATH` is listed with
  that of the listing process. When it is not there the step is `decl_invalid` (65):
  `go was not found in your PATH`.
  A step without `units` runs as one shard.
- Placeholders in `run`, `env` values, `setup` and `teardown`: `{units}` (shell-quoted, space
  separated), `{shard}` (1-based), `{shards}`, `{threads}`, `{port_base}` (the first ports resource
  the step uses; `{port_base:<resource>}` for a named one), `{name}` (unique instance or job name,
  `[a-z0-9_]`, at most 48 characters, safe as a database name), `{tmpdir}`, `{gatedir}` (the gate's
  shared folder, below), `{repo}`, `{seed}` (the gate's seed, decimal). `{{` and `}}` are literal
  braces. `{units}` in `run` on a step without `units` is an error. `{gatedir}` in an `aspc run`
  command or in `setup` or `teardown` is refused, since a resource instance can outlive a gate:
  `{gatedir} is only available to gate steps`.
- Gates with no `airspace.toml`, or a gate name it does not declare: the fallback CMD runs as one
  step whose id is the gate name, with `threads = "1..<host threads>"`, no resources.
- `grow` (default false) needs a thread range and `{threads}` in `run` or `env`, or else the error is
  `grow needs a thread range, such as threads = "1..8"` or
  `grow needs {threads} in run or env, so that the tests start with the granted number`.

## What a shard receives
- Environment: the submitting caller's `HOME`, `PATH` and set `client.pass_env` variables (the
  gate's environment and the step's `env` override them; the daemonless local fallback sends the
  same), the step's `env`, then `AIRSPACE_JOB_ID`, `AIRSPACE_GATE_ID`,
  `AIRSPACE_STEP`, `AIRSPACE_SHARD`, `AIRSPACE_SHARDS`, `AIRSPACE_THREADS` (threads granted at
  start), `AIRSPACE_TMPDIR` and `TMPDIR` (a fresh empty directory per attempt, removed after it
  ends, named `as-<8 random characters>` directly in the daemon's temp directory, mode 0711; on
  btrfs with Linux 6.11 or later a subvolume of its own, so a rename or hard link into or out of
  it, the gate's directory included, fails with `EXDEV`),
  `AIRSPACE_GATEDIR` (one folder shared by every shard of the gate, including guard re-runs, and by
  no other gate or repro; named, placed and permitted like the temp directory; made when the first
  shard starts and removed once the gate has ended and its last job has, or at the next daemon
  start if it could not be then),
  `AIRSPACE_NAME`, `AIRSPACE_PORT_BASE` and `AIRSPACE_PORT_COUNT` (first ports resource),
  `AIRSPACE_PORT_BASE_<RESOURCE>` (resource name upper-cased, `-` to `_`), `AIRSPACE_SEED` (the
  gate's seed: random per gate, the prove seed under `serial prove`, the original under `repro`;
  a runner may use it to order or randomise tests), and every `KEY=VALUE`
  line printed by each used resource's `setup` hook. A hook key starting with `AIRSPACE_` is a
  setup failure. Only standard output supplies variables. The engine captures up to 64 KiB
  of setup stdout. Overflow or unreadable output, including invalid UTF-8, fails setup. Diagnostics on standard error go to the engine's stderr (the terminal for
  local gates or the daemon's stderr). Invalid environment inputs are reported without the
  rejected pair or setup key.
- Process: its own session and process group; in cgroup enforcement its own leaf group with
  `cpu.weight = 100 × granted threads` (capped at 10000); when the active profile keeps CPUs, a CPU
  affinity excluding them; stdout and stderr to the shard log; stdin `/dev/null`. Under cgroup
  enforcement, a shard whose step states no `mem` runs under the ceiling below. A step that states
  `mem`, whatever the size, gets no limit in shadow mode and one from its estimate in enforce mode.
- Memory limit of a run: under cgroup enforcement, `aspc run --memory SIZE` gives the job's leaf
  `memory.max` = SIZE plus `cap_margin` (at least `cap_margin_min`), never above RAM minus the active
  profile's `keep_free.memory`, with `memory.swap.max = 0` and `memory.oom.group = 1`. This holds in shadow and
  enforce mode alike, and past peaks do not change it. A run with `--memory` that is killed by the kernel
  for memory exits 71, is not started again, and reports a `reason` beginning `memory_cap:` that names
  the limit and SIZE. That reason advises a larger `--memory` only when the run reached its own limit and
  RAM did not cut that limit short; a kill because the machine or a parent group ran out of memory
  says so. A kill by systemd-oomd, which sends plain SIGKILLs and leaves the kernel's counter at 0,
  exits 70 without this message. A command that had already ended when the kill came keeps its own
  exit status. When the daemon was down as the run ended, the run left no exit record, and its cgroup
  cannot be read at restart, it exits 70 with a `reason` beginning `lost:` that names the limit and
  SIZE. A run without `--memory` gets the ceiling below. The older name `--mem`
  limits nothing when no daemon answers or in a `run` nested inside an airspace job, and both warn
  on stderr. `--memory` and `--cpus` are refused there instead.
  A managed run with `--memory` waits until its limit can be set. Processes CMD moves to another
  cgroup (`systemd-run --scope`) leave the limit.
- Stated CPU and memory limits: `request` and `limit` on a step, and `--cpus` and `--memory` on a
  run or a gate. A step's limit holds for each shard. A gate's `--cpus` and `--memory` are one total
  that all its shards share. Under cgroup enforcement the CPU limit is written to the job's group
  and read back. A limit this machine cannot set is refused,
  `this machine cannot enforce a cpu limit: <cause>` (or `memory`), or the job waits with that
  cause; it is never ignored. `--cpus` or `--memory` nested inside an airspace job exits 64 with
  `cannot enforce --cpus for a command nested in an airspace job`, and without a daemon exits 69.
- Ceiling for jobs that state no size: under cgroup enforcement, a run without `--mem` and a shard
  whose step has no `mem` get `memory.max` = `[memory] unstated_ceiling` (60% of RAM by default,
  `"off"` for no ceiling),
  never above RAM minus the active profile's `keep_free.memory` (one that leaves nothing does not cut it),
  with `memory.swap.max` = 8 GiB and `memory.oom.group = 1`. In enforce mode, a lower estimate-based
  limit takes precedence and allows no swap. In shadow mode with the ceiling `"off"`, a job with no
  stated size gets no memory or swap limit from airspace.
  The ceiling is per job: each run and each shard has its own, and nothing adds them up, so two such
  jobs can together use more than the machine has. A job stopped at the ceiling exits 71 and reports
  a `reason` beginning `memory_cap:` with the ceiling, the swap beyond it, the peak it used (swap not
  counted) and how to state a size. A job killed with its peak below the ceiling met a lower limit
  inside its group, such as one it set itself; the `reason` says that and advises no size. A shard
  killed either way is not run again, and its `resource_interruptions` entry carries the text as
  `detail`. A kill because the machine or a parent group ran out of memory says so, and a shard is
  retried as before. A command that outlives a kill in a group nested inside its own keeps its exit
  status. A change through `aspc config set` applies to jobs started after it, without a restart. The
  ceiling does not reach a job in `advisory` enforcement, a command with no daemon, processes moved
  to another cgroup, or resource setup and teardown hooks.
- Setup hooks run once per instance, before the first shard leasing it, with `{name}` set to the
  instance name; a pooled instance is reused by later shards of any gate of the same repo with the
  same gate environment (`--env`, `--env-file`) and caller variables, since its setup ran
  with that environment. Its teardown gets `HOME`, `PATH` and the caller's `client.pass_env`
  variables as its setup had them, and not the rest of the gate environment. After a daemon
  restart they come from secret memory, so without systemd's file store they are not kept. An idle
  instance set up under another environment is kept while `pool` has room for a new one. When it has
  none, such instances are torn down, longest idle first, until the new one fits; one being torn down
  this way does not count against `pool`. An instance is also torn down after `idle_teardown`
  (10 min) unused or when its setup output fails. A non-zero setup exit or a timeout (`setup_timeout`, 5 min) is a resource interruption for that shard. Instances left by
  a crash are torn down at daemon start.

## Growing runs

A step with `grow = true` can start with few threads and take on more while it runs. The tests need
something that adds workers: for pytest, the add-on in `integrations/pytest`. A step without
`grow` and `aspc run` are scheduled as before, except that beside a step that can grow they may
start sooner, on up to 5 threads lent by parts that are still loading.

- Each part of such a step gets `AIRSPACE_GROW_DIR`, a folder of its own inside its temporary
  folder, and `AIRSPACE_THREADS_MAX`, the most threads it may reach: the number a part would get
  without a narrow start.
- The daemon writes the part's thread count and a newline to `threads` in that folder, by atomic
  rename, when it changes and at least once a second.
- The add-on writes one line to `addon`: `ready N` (it can grow and has N workers), `full N` (no
  work is left for another worker) or `cannot REASON`. The daemon reads at most 256 bytes of a
  regular file, follows no link, and takes N from 1 to 4096.
- A step starts narrow only when an earlier run of it in this repository, with the same
  declaration, reported `ready` within 2 s of its start. The first run is wide, and a step that
  always takes longer stays wide.
- Threads are added up to `AIRSPACE_THREADS_MAX` and within every limit, hold and profile: first
  to a part that has used 1.15 times its planned processor time, before waiting jobs; then, when no
  job waits for a processor, to the part with the most planned work left. While a job of such a
  step waits or runs, processor use is sampled every 0.1 s for admission.
- No `ready` within 2 s of a narrow start: a step that may be re-run is stopped and started again
  with the full number, once per part. The remaining parts of the step start wide.
- `cannot`, or fewer workers than threads for 5 s: the remaining parts start wide. In each of
  these cases the gate output says why, and the step starts wide until a run reports `ready` again.
  A part whose setup is already running when this happens still starts narrow.
- A part that ends without ever reporting `ready` also makes its step start wide.
- When `threads` has not changed for 5 s the add-on goes to `AIRSPACE_THREADS_MAX` by itself. A
  daemon that comes back counts the workers it reports, even above a limit or hold set since.

## Serial lane: airspace.serial.toml
```toml
version = 1

[[serial]]
step     = "unit"
unit     = "scripts/foo.test.ts"          # a unit exactly as the step expands it
reason   = "fails when run beside other shards; passes alone"
evidence = "gate g-20261210T175305-0001: failed in parallel, passed alone"
since    = 2026-12-10                     # TOML local date
note     = "A parallel-only failure may be a real race in product code, not only test interference."
```
- Serial units of a step run after the step's parallel shards, as one shard, with no other shard of
  the same gate running beside it; they must pass.
- `aspc serial prove` re-runs the step with the unit back among the parallel shards `prove_runs`
  times (3), each run with the step's units in a different order shuffled from a seed (run i uses
  seed + i; `--seed` replays a run), and removes the entry only if every run passes; otherwise it
  appends ` | prove <date>: failed k/N (seeds a, b, c)` to `evidence`, naming the seeds that failed.

### Runtime guard
When a parallel shard fails, the guard looks for the units that fail only beside other work.

1. It runs again only what ended with an exit code from 1 to 124. After a timeout, a signal or an
   exit code from 125 up it runs nothing.
2. A failed shard with more than one unit runs again in two halves, in unit order, beside each other
   and beside other work. A half that fails is split the same way, down to single units.
3. A single unit that failed in parallel runs once more alone, with no other shard of the same gate
   running beside it.
4. Each failed shard has its own budget of `guard_max_units` (32) re-runs, in which each part and each
   unit alone counts as one.
5. When all four quarters of a shard fail, the guard stops: the shard is broken, not clashing.
6. A unit is proposed for the serial lane only when it failed by itself in parallel while another job
   ran at the same moment, and then passed alone. A job of any request counts. After a daemon restart
   the guard does not know what ran before it, so it does not propose on that ground.

| Mode | What it does |
|---|---|
| `report` (default) | Lists the proposals and the command that accepts each. A failed shard with more than one unit stays failed. |
| `write` | `aspc` also appends the proposals to `airspace.serial.toml`, keeping comments. |
| `off` | Runs nothing again and records nothing. |

A failed shard stops failing its step only when every unit found to fail was proposed, and either the
mode is `write` or the shard had one unit. When every part passes on the second run, nothing was
proven and the shard stays failed.

Each reason in `guard_skips` is one of these:

| Reason | Meaning |
|---|---|
| `guard budget of N re-runs used up; M units not checked` | The budget ended before the search did. |
| `every part of the shard fails; not a clash between tests` | Rule 5. |
| `not reproduced: every part passed on the second run` | The failure may need the units in one process, or be flaky. |
| `not re-run: the shard timed out` | Rule 1. |
| `not re-run: the shard was stopped by signal or could not start (exit CODE)` | Rule 1. |
| `passed alone, but nothing else ran beside it; not proposed` | Rule 6: the failure may be flaky. |

## Lint rules
| Rule | Severity | Flags |
|---|---|---|
| `fixed-port` | error | A literal TCP port (1024-65535) in a listen, bind, connect or URL context. |
| `fixed-tmp-path` | error | A string literal starting with `/tmp/` or `/var/tmp/`. |
| `shared-db-name` | warning | A literal database name in a DSN or `CREATE DATABASE`/`USE` statement. |
| `global-env-mutation` | warning | `os.Setenv` in Go tests (use `t.Setenv`), assignment to `process.env.X` in JS or TS tests. |
| `global-chdir` | warning | `os.Chdir` or `process.chdir` in tests. |
| `sleep-sync` | warning | A sleep of one second or more used for synchronisation (`time.Sleep`, `setTimeout`, `Bun.sleep`). |

- Test files by default: `**/*_test.go`, `**/*.{test,spec}.{ts,tsx,js,jsx,mjs,cjs}`,
  `**/test_*.py`, `**/*_test.py`, `**/tests/**/*.rs`, `**/tests/**/*.sh`.
- A line is exempt when it, or the line above it, carries `airspace-lint: allow <rule> <reason>`.
- Output: human `path:line:col: <severity> <rule>: <message>`; `--json` is an array of
  `{path,line,col,rule,severity,message}`. Exit 1 when any error-severity finding remains.
- During `aspc gate --base REV`, the engine checks test files changed since REV and untracked
  test files that Git does not ignore. It uses the original filename bytes and displays invalid
  UTF-8 with replacement characters. Each input must be a readable regular file containing UTF-8.
  A symlink, missing file or unreadable input returns 70 (`lint_unknown`) before submission.
  The engine saves the findings with the plan and the result.
  With `[lint] gate = "fail"` an error stops the gate before launch. The report has
  `outcome: "failed"`, `exit_code: 1`, `steps: []` and the findings in `lint`. Attach returns
  the same `lint_failed` verdict even after files change or the daemon restarts. For older
  plans missing the untracked check, attach returns `lint_unknown` for a pending or passing
  gate submitted with `--base`.

## Profiles
- A profile is a named bundle of dials under `[profiles.<name>]` in machine.toml. `desk`, `server`
  and `gaming` are built in, and `desk` is the default (`[profile] default`). A table with one of
  those names overrides its built-in values; any other name is defined by writing its table (or
  `aspc config set profiles.<name>.<dial> …`). There is no automatic switching. After a manual edit,
  run `systemctl --user restart airspace.service`.
  [machine-config.md](machine-config.md) lists the built-in figures of each profile.

- `cpu` (a number of CPUs, a percentage or `auto`) is the total the jobs may use together. `memory`
  (a size, a percentage or `auto`) is their memory total. `keep_free.cpu` and `keep_free.memory` are
  left unused for everything else. `auto` is the built-in value.
- Old names keep working: `max_threads` is `cpu`, `margin` is `keep_free.memory`, and
  `[cpu] headroom_threads` is `keep_free.cpu` for every profile that does not set its own.
- The other dials, each optional (an unset dial takes the profile's built-in value, else desk's):
  `keep_cpus` (CPU list kept free of airspace work by affinity and left out of the idle count;
  default `""`), `new_work` (`start`; `hold-heavy` holds new jobs that are heavy, meaning an
  estimate of at least `memory.heavy` or a minimum of threads that is at least 2 and at least a
  quarter of the host; `hold-all` holds every new start), `priority` (a map from a client name or a
  repo directory's base name to `low`, `normal` or `high`; higher classes are ordered first within
  the round-robin; nothing is stopped for priority).
- Example profile: `[profiles.gaming] keep_cpus = "0-7,16-23"`, `cpu = 12`,
  `keep_free = { memory = "8GiB" }`, `new_work = "hold-heavy"`, `priority = { api = "low" }`.
- A profile's CPU limit is written as `cpu.max` on the jobs group when cgroup enforcement is on and
  a CPU figure is stated; otherwise it limits starts only, and `status` says so. Its memory limit
  holds starts only, and is not applied while `memory.mode` is `enforce`.
- A switch never stops, pauses or kills running work. A lower CPU limit slows it at once where the
  limit is written. No memory is taken back. Threads already granted stay granted, and `keep_cpus`
  applies to jobs started afterwards.
- `aspc profile use NAME --for DUR` or `--until TIME` returns to `[profile] default` when the time
  passes; the active profile, its source and its end time are durable across daemon restarts.
- Holds: `hold starts` stops new starts (running work continues) until released or until its time;
  `hold threads N --purpose NAME` subtracts N from the free threads until its time, and holding the
  same purpose again replaces it. Both are durable across restarts and show in `status`.
- Gate thread limit: `limit ID --threads N` caps the sum of threads granted to the gate's running
  shards; a shard that would pass it waits with `gate_limit`; lowering it never stops a running
  shard. A limit on a finished gate answers `too_late`.

## Control verbs and the token rule
- Every control is the socket request named in the protocol, and `aspc` sends exactly those; the
  dashboard has no other write path. A control write answers `applied` and appends a `control`
  ledger record: `op`, `caller` (`local` or `remote`), `target`, `uid`, `pid`, `client` (`aspc` or
  `dashboard`), `reason` and `result`.
- `--reason TEXT` (on `cancel`, `profile use`, `hold`, `release` and `limit`) records why, in 1 to
  200 characters. It is not sent to a daemon that cannot record it, and `aspc` says so.
  `status` shows who set each hold, when and why, in `facts.held`.
- Callers: a Unix-socket peer with the daemon's uid is `local`. The dashboard's HTTP front end
  uses `airspace_server::dispatch` as `remote` and forwards the dashboard token with writes.
- Dashboard pages, log downloads, and event streams require the dashboard token. Browsers submit it
  at the sign-in form and receive a host-only session cookie with `HttpOnly`, `SameSite=Strict` and,
  over HTTPS, `Secure`.
  HTTP clients can use `Authorization: Bearer <token>`. Socket reads still follow the peer UID rule.
- HTTP requests accept the loopback names at the listen port, the configured LAN address when
  enabled, and names listed in `[dashboard] hosts`. Browser writes require the origin of the trusted
  request authority.
- Remote writes (`cancel`, `limit`, `hold_starts`, `release_starts`, `hold_threads`,
  `release_threads`, `profile_use`, `serial_add`, `serial_remove`, `serial_dismiss`, `serial_prove`,
  `config_set`) need a token equal to the token file's current content, compared in constant time;
  no token answers `token_required`, a wrong one `forbidden`. The file is read on every check, so
  `--rotate` takes effect at once.
- Never allowed remotely, token or not (`forbidden`): `submit_run`, `submit_gate`, `submit_repro`,
  `attach`, `dashboard_token`, and `config_set` of any `dashboard.*` key. Remote callers can use
  `serial_prove` for an existing serial-lane entry.
- The token is 32 bytes from the kernel's random source, written as 64 lowercase hex characters to
  `[dashboard] token_file` (default `$AIRSPACE_STATE_DIR/dashboard.token`), mode 0600, created only
  by `aspc dashboard token`.

<a id="rust-surface-for-the-dashboard-part"></a>

## Dashboard API for Rust

The dashboard uses these Rust interfaces:
- `airspace_server::start(ServerConfig, Engine) -> Result<Running, ServeError>`, where `Running`
  has `handle: EngineHandle` and `fn wait(self)`; `airspaced` calls `start`, hands the handle to
  the front end, then waits.
- `EngineHandle: Clone + Send + Sync` with `fn dispatch(&self, caller: Caller, request: Message)
  -> Result<std::sync::mpsc::Receiver<Message>, ServeError>`; the receiver yields the same messages
  a socket client would read, ending after the terminal or single reply.
- `enum Caller { Local, Remote { token: Option<String> } }`; the token rule above is applied inside
  `dispatch`.
- `airspace_model::MachineConfig::dashboard` has type `DashboardConfig`.
  `airspace_proto::Message` is the serde type for socket messages.

## Terminal output
- Colour is on text only; a background is never painted. Levels: none when `NO_COLOR` is set and
  non-empty, `TERM=dumb`, or the stream is not a terminal; 256 when `TERM` or `COLORTERM` names
  256 colours or truecolor; otherwise 16.
- State mapping (256 / 16 / glyph): passed 151 / green / `✓`; running and busy 114 / bright green /
  `▶` for a row, `■` for a CPU cell; waiting 222 / yellow / `…`; preempted 216 / magenta / `↺`;
  failed 174 / red / `✗`; idle 65 / bright black / `·`; memory cushion 109 / cyan / `┃`; labels 245 /
  bright black / plain. Used memory is `█` (114), free memory `░` (65). Glyphs are printed at every
  colour level, so state reads from glyphs alone under NO_COLOR.
- `aspc status --line`: `<free> idle · <n> running · <m> queued (<reason of the first queued>)`,
  dropping a zero `running` or `queued` part, then ` · <profile>` when it is not the default and
  ` · hold` while starts are held; `airspace off` with no daemon, `airspace skew` on a protocol
  mismatch. One line, at most 60 columns, exit 0 by default, answering within 500 ms.
  With `--no-local`, an unavailable daemon gives exit 69 and no status line.
- `aspc top` follows the identity sheet's board: a header (`airspace · <host> · <threads> threads ·
  <mem> · <profile> · <enforcement>`), a `cpu` row of one cell per thread with `<busy>/<threads>
  busy · <free> idle after <headroom> headroom`, a `mem` row with used, available and PSI, then
  `running` rows (`▶ id repo gate step shard i/n threads mem elapsed`), `queued` rows (`… id repo
  gate step shard wait <reason>: <need>`) and a `serial lane` count line. With no daemon it shows
  `Offline · <seconds> s` and retries every interval.
- Human output shows counts (`4 passed · 1 failed`), never a sentence where a count or mark says it.

## Identity assets
`packaging/icons/airspace-{16,32,128}.svg` and `.png` (dark mark: rim `#A8D5A2`, highlight
`#DDF5D6`) and `airspace-{16,32,128}-light.svg` and `.png` (rim `#3E6B50`, highlight `#24432F`),
drawn per size as the identity sheet specifies (128: rim, inner ring, sweep, two blips, centre; 32:
rim, sweep, one blip, centre; 16: rim and a solid sweep), transparent background, PNG at exactly its
size. The dashboard embeds these as its favicon and mark. See `docs/identity.md`.

## Doctor checks
`socket` (reachable), `versions` (client, daemon, protocol), `state-dir` (writable, 0700),
`cgroup-v2`, `delegation` (cpu, memory, pids in the holder unit's `jobs/` group), `psi` (memory and cpu
pressure files readable), `meminfo`, `conflicts` (each conflict entry and whether it is active),
`enforcement` (state and reason), `systemd-oomd` (active; informational in shadow mode),
`port-range` (free ports in the range), `machine-config` (valid), `repo-declaration` (valid when cwd
is inside a repo with `airspace.toml`), `queued_survives_restart` (whether queued work would survive a
restart). `job-group` (why jobs have no group), `run-folders` (run folders kept because the ledger
does not name their run) and `unit-limits` (a limit set on either unit) appear only when they apply.
`aspc` adds `systemd` (fails below version 254 or when systemd is not found), `lingering` (whether the
daemon outlives a logout; never fails) and `stored environments` (fails when a ledger file holds
environment values or cannot be read, or when `legacy-quarantine/` holds logs of old setup hooks. It
names the folder and the command that removes both, and never shows a variable name or a value).
`--json` prints
`{"type":"doctor","checks":[{"name","ok","detail"}]}`.

## machine.toml defaults
The full default table, with the values an example host resolves to, is in `docs/machine-config.md`.
Every key is optional; `airspaced --print-config` prints the resolved table for the current host.
The dashboard accepts the `Host` and `Origin` values listed in `[dashboard] hosts` (`name` or
`name:port`) beside its own addresses.

A version refuses a `machine.toml` with a key it does not know. Before a rollback to a version
without them, remove `[client] pass_env`, `[logs] max_bytes`, `[pressure] resume_full`,
`[dashboard] hosts`, `[route] extra`, `[route] skip` and `[memory] unstated_ceiling`, together with
a table that is then empty. Also remove, when set: `[cpu] max_jobs` and `crowded`, `[memory] heavy`,
the `[disk]` table, and a profile's `cpu`, `memory` and `keep_free`. `memory.mode = "hold"` is new
too. An older version gives `airspace.toml` steps with `request`, `limit` or `report` the same
refusal.

Defaults that changed: `memory.mode` is `hold` (was `shadow`), `cpu.window` 1 s (was 10 s) and
`cpu.start_charge` 1 s (was 10 s). New defaults: `cpu.max_jobs` one and a half times the threads,
`cpu.crowded` 25%, `memory.heavy` a 64th of RAM, `disk.blocked` a quarter of the threads and at
least 4, `disk.full` 10% and `disk.heavy_gap` 10 s.

## MCP server

`aspc mcp` speaks JSON-RPC over stdin and stdout. Send one JSON message per line,
up to 1 MiB before the newline. The server runs up to 16 tool calls concurrently.
Replies may arrive out of order. Only MCP messages go to stdout. Diagnostics go
to stderr. Closing stdin exits 0 immediately. A `notifications/cancelled` message
with the call's `requestId` suppresses its reply. Neither action sends a job
cancellation to the daemon.

For 2026-07-28, each request carries `io.modelcontextprotocol/protocolVersion`
and `io.modelcontextprotocol/clientCapabilities` in `params._meta`. Use
`server/discover` to get the supported versions, tools capability and instructions.
Then use `tools/list` and `tools/call`. Results carry `resultType: "complete"`
and `io.modelcontextprotocol/serverInfo` in `_meta`. Discovery and tool listing
have `ttlMs: 3600000` and `cacheScope: "public"`.

Older clients open with `initialize`. The server selects 2025-11-25,
2025-06-18 or 2025-03-26 when requested, and 2025-11-25 otherwise.
After initialization, use `ping`, `tools/list` and `tools/call` without
per-request version metadata. Replies use the older result format.

| Tool | Arguments | Result |
|---|---|---|
| `status` | Optional `section` (`running`, `waiting`, `gates` or `serial`) and `after` cursor | Without `section`, a summary: the profile and its limits, `cpu`, `memory_bytes`, `counts`, `wait_reasons` (3 at most), `wait_reasons_counted`, `memory_rule`, and up to 5 `running` and 5 `waiting` rows. With one, rows of that list, up to 50. |
| `queue` | Optional `after` cursor and `limit` from 1 to 200 (default 50) | Daemon queue page, including its next cursor. |
| `why` | `id` | The finish record if available, the last 20 waits, `waits_total`, and `waits_cut` when some stored waits could not be read in time. |
| `result` | `id` and optional `wait_seconds` from 0 to 50 (default 0) | The current state, plus the outcome, exit code, reason if available, and timing when finished. Gate results include failed shards and may report how many more were omitted from the daemon reply. Reaching the wait limit returns the current state successfully. |
| `log` | `id`, `step` (required for gates), optional `shard` (default 1; the shards of a gate count from 1), byte `offset`, and `max_bytes` from 1 to 65536 (default 16384) | Lossy UTF-8 `text`, `offset`, `next_offset`, `total_bytes`, the request's `state`, and `complete`, which is true when the request has finished and the read reached the end of the log. Without an offset, it returns the tail, using up to 64 daemon log reads. |

An `id` can be a request ID or an `mcp-` submission handle, from 1 to 1024
characters. These tools advertise read-only access. Every tool rejects undeclared
arguments. A reply holds at most
2,000 characters, and a `log` reply 4,000. A reply that was cut carries `cut: true` and `rest`,
which says how to read the remainder. A `log` tail that leaves lines out says how many in
`earlier_lines_left_out`. The tool definitions fit in 4,000 characters. A successful call returns an
object in `structuredContent` and the same JSON as a single text item. A tool
failure returns `isError: true` and one plain text item. If the daemon is
unreachable, or takes over 3 seconds to answer a read, the text says how to start
it. For an unknown request ID, the text names it and the 24-hour retention period.
When the daemon refuses a read, such as one with a bad queue cursor, the text is the
daemon's own message.

`result` takes the state and the finish record from the daemon's `why_page` reply.
`why_page` also takes an `mcp-` handle, so no read tool attaches to a request or
changes how long it waits for its client.

`log` uses the daemon's `log` request for gates and runs. The client opens no log
file, so its own state directory does not matter, and it does not attach to the
request. A run or shard that has not started, or was cancelled before it did,
returns empty text at the offset asked for. While `complete` is false, call again
from `next_offset`. A step or shard that is not there and a log that was removed
each give a tool failure that says so.

With an older daemon, `result` for a request that has not ended and `log` for a run
fail with a text that says to restart or upgrade airspace, and so does any read by
an `mcp-` handle. A daemon whose `hello` does not report `status_pages` or `why_pages`
is not sent the request that needs it, and the text says the same. `log` for a gate then
leaves out `state`, and `complete` says only that the read reached the end of the log.

Known limits of `log`:

- With an older daemon, or when something cuts a log file short during a read, the
  text can miss some bytes and `next_offset` can point past them.
- A finished gate whose run folder was removed reads as an unknown request after
  the daemon restarts.

### Submitting tools

`aspc mcp --allow-submit` also lists the tools below. Without the flag they are not
listed, and a call to one is refused with -32602 and
`this server only reads; start it with --allow-submit to let it run jobs`.
Jobs run as the user, outside the agent's sandbox.

| Tool | Arguments | Result |
|---|---|---|
| `run` | `argv` (the program and its arguments), and optional `cwd`, `threads` (`N` or `A..B`), `cpus`, `memory` (such as `8GiB`; `mem` is another name, not both) and `label` | `handle`, the request's `id` and its `state`. |
| `gate` | Optional `repo`, `name`, `steps` (a list), `base`, `label`, `cpus` and `memory` | As `run`. |
| `cancel` | `handle`, and optional `reason` of 1 to 200 characters (default `cancelled by an agent`) | What `result` answers once the request has ended. A request that had already ended gives its result too. |

`run` and `gate` return once the daemon has accepted the request, and do not wait for
the job to start. `state` is `queued`, `running`, `ready` or `finished`. Use `result`
to wait. `argv` reaches the program unchanged: no shell reads it, and there is no
input for environment variables. The job gets the server's environment, as with
`aspc run`. A gate gets what `aspc gate` sends.

`--root DIR` names the folder that jobs may run in. It defaults to the folder the
server starts in. `cwd` and `repo` default to the root, and a relative path starts
there. Links are resolved, and a folder that is not the root or below it is refused.
The same goes for the folder of each step that a gate would run. Through MCP these step
folders must already exist: a gate that needs an earlier step to create one is refused.
This guards against mistakes and is not a sandbox: a command can still reach other
folders. The server exits 64 at start when the root is no folder, or when it is `/`
together with `--allow-submit`. Without `--allow-submit`, the root changes nothing.

The handle is the submission token: `mcp-` and a new UUID. Each submission runs in an
`aspc` client of its own, which looks for a lost daemon for 30 minutes. The server
keeps no table of handles, so a job goes on when the server ends, stdin closes or the
tool call is cancelled, and another server can use the handle. If the client is
killed as well, a running job goes on and a queued one is cancelled 30 minutes later.

A submission that airspace refuses is a tool failure with airspace's own message and
its `ERROR_CODE`. When acceptance is still not known after 10 seconds, the call
succeeds with the `handle`, the state `unknown` and a `message`. Ask `result` with
that handle, and do not submit the work again.

The daemon can be without a handle whose `aspc` client still runs, for example while
`aspc upgrade` drains it and has not yet accepted the submission. The tools then say
that the submission is still pending, and not that there is no such request:

- `result` succeeds with the `handle`, the state `unknown` and a `message`. With
  `wait_seconds`, it looks again until the request has finished or the wait ends.
- `why` and `log` are tool failures that say to ask `result` with the handle again.
- `cancel` is a tool failure that says the submission was not cancelled and can still
  run. Call it again later.

`cancel` takes only a handle, of at most 1024 characters, and refuses anything else
with -32602. It waits up to 50 seconds for the job to stop, and then answers with the
state the job has.

A server that runs inside an airspace job refuses to submit.

### Tasks

A client that states the extension `io.modelcontextprotocol/tasks` can get a task for `run` or
`gate`, once airspace has confirmed the job. It then uses `tasks/get` and `tasks/cancel`;
`tasks/update` is accepted and changes nothing. A task's status is `working`, `completed`, `failed`
or `cancelled`, and its `statusMessage` holds at most 300 characters. The poll interval is 2 s for
the first minute and 5 s after it. A task lasts as long as the job's result is kept.

An agent may submit, read and cancel its own jobs. No tool switches a profile, holds or releases
starts, sets a gate limit or writes machine config.

| JSON-RPC code | Meaning |
|---|---|
| -32700 | Malformed JSON or a line over 1 MiB. Reading resumes at the next line. |
| -32600 | Invalid request, including a batch, missing or null request ID, or duplicate active call ID. |
| -32601 | Unknown method. |
| -32602 | Invalid params, including an unknown tool, a submitting tool without `--allow-submit`, invalid arguments, a NUL in a submitting tool's string, missing modern client capabilities, or a request before version negotiation. |
| -32022 | Unsupported per-request version. Error data contains `supported` and `requested`. |
| -32000 | All 16 tool-call slots are busy. |

## Claude Code plugin
- Marketplace `airspace` is defined in this repository at `.claude-plugin/marketplace.json`.
  It lists one plugin named `airspace` from `./plugin`, with manifest `plugin/.claude-plugin/plugin.json`.
- Hook: `plugin/hooks/hooks.json` registers one `PreToolUse` hook, matcher `Bash`, command
  `${CLAUDE_PLUGIN_ROOT}/hooks/route.sh`, timeout 5 s. `route.sh` exits 0 silently when `aspc` is not
  on PATH, else execs `aspc hook pre-tool-use`.
- `aspc hook pre-tool-use` reads the hook JSON on stdin. When it rewrites, it prints exactly
  `{"hookSpecificOutput":{"hookEventName":"PreToolUse","updatedInput":{...}}}` where `updatedInput`
  is the original `tool_input` with only `command` changed; it never sets `permissionDecision`
  (normal permission checks still apply to the rewritten command). When it does not rewrite, it
  prints nothing and exits 0. It never exits non-zero.
- Rewrite: insert `aspc run -- ` before each heavy executable in the command, keeping pipes,
  chains, redirections and leading `cd`; leading `VAR=value`, `env`, `time`, `nice` and `timeout`
  (with their options) are skipped when locating the executable.
- In a loop that takes lines from its stdin with `read`, the hook also appends ` </dev/null` to the
  rewritten command. It does not when the command or an enclosing group has its own pipe or input
  redirection, or the command line contains `case`, `coproc` or a function. Nor does it when `(`
  follows the command, or the line has a `${…}` or `$'…\'…'` that the hook cannot read as one word:
  a `${…}` with a blank, newline, quote, backslash, backquote or one of `|&;()<>` before its `}`, or
  no `}`; and `$'` with `\'` anywhere on the line.
- `[route] heavy`, when not empty, replaces the built-in list; `extra` adds to the list and `skip`
  takes from it, and `skip` wins. An entry is a program and optionally its first arguments, such as
  `task e2e`, matched on the program's file name and those arguments in order.
- Heavy executables (built-in list): `go test|build|vet|install`;
  `cargo build|test|check|clippy|nextest|bench`; `npm|pnpm|bun|yarn test`;
  `pnpm|bun|yarn build|test|lint` (with `:` suffixes);
  `npm|pnpm|bun|yarn run test|build|lint|typecheck|type-check|check|e2e|compile` (with `:` suffixes);
  `npx|pnpx|bunx jest|vitest|tsc|playwright|eslint|webpack`; `jest`, `vitest`, `tsc`,
  `pytest`, `tox`, `nox`, `make`, `gmake`, `ninja`, `ctest`, `mvn`, `mvnw`, `gradle`, `gradlew`,
  `rake`, `rspec`; `deno test|check`; `dotnet|swift build|test`; `zig build`; `mix test|compile`;
  `just|task test|check|build` (with `:` suffixes);
  `bazel|bazelisk build|test|run`; `cmake --build`; `meson compile|test`;
  `python|python3 -m pytest|unittest`; `uv|poetry run pytest`; `docker build`, `docker buildx build`;
  `bash|sh` running a script under a `test/` or `tests/` directory or named `*test*.sh`.
- Pass-through (no rewrite): the command already contains `aspc `; a background `&`, `nohup`,
  `setsid` or `disown`; `--help`, `-h` or `--version`; a heredoc, command substitution or unbalanced
  quotes; `AIRSPACE_NO_ROUTE=1` or `AIRSPACE_JOB_ID` set; `[route] enabled = false`.
- Skills: `airspace-convert` (audit a repo for fixed ports, fixed temp paths, shared databases and
  global state; write `airspace.toml` and setup/teardown hooks; prove the gate at high parallelism
  several times, one proof at a time; move what still fails to `airspace.serial.toml` with the race
  note) and `airspace-status` (read `aspc status`, `aspc queue` and `aspc why` and explain waits;
  name the active profile, holds and gate limits; point at `aspc report` for the week).

## Known limits
- A job that sleeps or waits is charged what it uses once its start charge has faded, but still counts towards `cpu.max_jobs`, and an idle thread hold keeps its threads: end a hold with `aspc release` when it is not in use.
- Each start is charged its full grant for 1 s, falling to nothing at 1.5 s: builds that start together and take longer to use all their threads can crowd the processor. The charge also runs out while a job's resources are still being set up, so jobs with a slow `setup` can begin their work together. Lengthen `[cpu] start_charge` for those.
- If the daemon dies while it deletes the temp folders of jobs that have ended, its next start removes them, but only when the job's request ended less than `queue.result_retention` (24 h) before. After a longer stop those folders stay and take disk space. To find them, run `find /tmp -maxdepth 1 -type d -user "$(id -un)" -name 'as-????????'` while airspace has nothing running or waiting, because a waiting gate's shared folder has the same kind of name, with the daemon's `TMPDIR` in place of `/tmp` if it has one. Remove each folder it lists with `chmod -R u+rwX DIR && rm -r DIR`.
- A gate keeps running its other shards after one fails: stop it with `aspc cancel ID`.
- A gate's `--deadline` counts only the time one of its jobs is running, so a queued gate does not reach it: cancel a gate that should not wait. A gate that an older version accepted still counts from its submission.
- A profile's memory limit is not applied in `enforce` mode: use `hold`, or state `--memory` or a step's `limit`.
- A container that a job starts through a Docker daemon is outside every airspace limit: limit it with Docker's own options.
- The routing hook leaves a command with a heredoc or `$(...)` alone: write `aspc run -- ` before the heavy command yourself.
- Two accounts on one machine each hand out the whole machine: lower each account's profile `cpu` and raise its `keep_free.memory`.
- A process left behind by a job that ended normally is reported in the daemon's log, not stopped: find it with `journalctl --user -u airspace.service` and stop it yourself.
- The disk guard only holds starts, so linkers already running can still slow the machine: give the heavy step a `capacity` resource or fewer threads.
- Nothing restarts a daemon that is running but stuck: run `systemctl --user restart airspace.service`; its jobs keep running.
- `aspc run` gives a command pipes, not a terminal: run interactive commands without it, with `AIRSPACE_NO_ROUTE=1` when the hook would add it.
- Time and memory estimates belong to a repository: its `origin` address, else its common git folder, else its path. A repository without history starts without any: state `--memory` or a step's `request` where the size matters.
- `aspc run` sets `AIRSPACE_THREADS` only, not `GOMAXPROCS` or `CARGO_BUILD_JOBS`: set them from it in the command, as in `aspc run -- sh -c 'CARGO_BUILD_JOBS=$AIRSPACE_THREADS cargo build'`.
- A sandbox that hides the socket's owner makes the client say it cannot verify the daemon's user id: run `aspc` outside the sandbox.
