# Machine config

The machine config is `${AIRSPACE_CONFIG:-${XDG_CONFIG_HOME:-$HOME/.config}/airspace/machine.toml}`.
Every key is optional. A missing file means every default below. `aspc config set KEY VALUE` edits one
key and keeps the file's comments. To apply an edit made by hand, run:

```sh
systemctl --user restart airspace.service
```

A key the running version does not know makes it refuse the file. Before rolling back to an older
version, remove every key it does not support and any table left empty by those removals. airspace
adds no keys to the file on its own.

A size is a byte count (`1048576`), or a number with a unit: `K`, `M`, `G`, `T`, `KiB`, `MiB`, `GiB`,
`TiB`, `Ki`, `Mi`, `Gi` or `Ti`, all powers of 1024. `400m` is refused: in Kubernetes it means 0.4
bytes, so write `400MiB`. A decimal fraction such as `1.5GiB` needs a unit. `KB`, `MB`, `GB` and
`TB` are refused.

## The state folder pointer
The daemon's state folder is not a key of this file. Beside the default `machine.toml`,
`${XDG_CONFIG_HOME:-$HOME/.config}/airspace/state-dir` may hold one line with the folder's absolute
path. `aspc import` writes it when the running daemon keeps its state outside the default folder.
`airspaced --state-dir` and `AIRSPACE_STATE_DIR` come before it. See
[contract.md](contract.md#names-paths-and-environment).

## Defaults

The table below is what `airspaced --print-config` prints for the example host: 32 hardware threads
and about 60 GiB of memory. Values that are `auto` in the file resolve to the numbers shown here.
Sizes use the largest of `GiB`, `MiB`, or `KiB` that gives a value of at least one and represents
the size exactly with at most three decimal places. If no unit fits, sizes print as raw byte counts.
Durations print in seconds. The printed `token_file` path depends on the state directory, so it is
shown as `$AIRSPACE_STATE_DIR/dashboard.token`.

Generated with:

```sh
airspaced --config /path/to/none.toml --state-dir "$AIRSPACE_STATE_DIR" --print-config
```

```toml
[cpu]
window = "2s"
start_charge = "4s"
max_jobs = 48
crowded = "25%"

[memory]
mode = "hold"
desktop_cushion = "4543669616"
growth_horizon = "5s"
sample_interval = "0.25s"
idle_sample_interval = "1s"
startup_settle = "2s"
large_cutoff = "8438243573"
heavy = "990441.375KiB"
unknown_estimate = "4543669616"
estimate_percentile = 95
estimate_margin = "15%"
estimate_margin_min = "256MiB"
history_runs = 100
min_runs_for_tail = 40
cap_margin = "25%"
cap_margin_min = "512MiB"
retry_factor = 1.25
cap_retries = 1
unstated_ceiling = "38945739571"

[pressure]
window = "2s"
pause_some = "5%"
urgent_full = "2%"
stop_some = "10%"
stop_windows = 2
resume_some = "2%"
resume_full = "1%"
resume_windows = 2

[disk]
blocked = 8
full = "10%"
heavy_gap = "10s"

[queue]
backfill_age_limit = "600s"
client_grace = "30s"
ready_hold = "120s"
result_retention = "86400s"
max_requeues = 3

[profile]
default = "desk"

[profiles.desk]
keep_cpus = ""
cpu = 30.0
memory = "60365896336"
new_work = "start"

[profiles.desk.keep_free]
cpu = 2
memory = "4543669616"

[profiles.desk.priority]

[profiles.gaming]
keep_cpus = ""
cpu = 8.0
memory = "15847062KiB"
new_work = "hold-heavy"

[profiles.gaming.keep_free]
cpu = 2
memory = "4543669616"

[profiles.gaming.priority]

[profiles.server]
keep_cpus = ""
cpu = 32.0
memory = "62637731144"
new_work = "start"

[profiles.server.keep_free]
cpu = 0
memory = "2271834808"

[profiles.server.priority]

[dashboard]
enabled = true
listen = "127.0.0.1:7461"
lan = ""
token_file = "$AIRSPACE_STATE_DIR/dashboard.token"
session_absolute_timeout = "43200s"
session_idle_timeout = "3600s"
hosts = []

[ports]
range = "20000-29999"

[resources]
setup_timeout = "300s"
teardown_timeout = "120s"
idle_teardown = "600s"

[gate]
shard_target = "60s"
max_shards = 64
unknown_unit_duration = "5s"
default_timeout = "1800s"
guard = "report"
guard_max_units = 32
prove_runs = 3

[stop]
grace = "10s"

[sampler]
history_interval = "60s"
rotate_bytes = "64MiB"

[enforcement]
mode = "auto"
recheck = "30s"
conflicts = []

[route]
enabled = true
heavy = []
extra = []
skip = []

[client]
pass_env = []

[logs]
max_bytes = "1GiB"
```

## Old names

Old names still work. A file that states both the old and the new name of one profile setting is
refused. `aspc config set` changes whichever of the two the file already has.

| Old name | New name |
| --- | --- |
| `profiles.<name>.max_threads` | `profiles.<name>.cpu` |
| `profiles.<name>.margin` | `profiles.<name>.keep_free.memory` |
| `cpu.headroom_threads` | `profiles.<name>.keep_free.cpu` |

## Keys

Each line gives the meaning of one key. Defaults are in the table above, not repeated here.

### `[cpu]`
- `headroom_threads`: old name of `keep_free.cpu`. Stated here, it is the default `keep_free.cpu` of
  every profile. `--print-config` shows the value under each profile instead.
- `window`: averaging window for measured busy threads at admission. What a job used in it is taken
  off once the job has ended and none of its processes is left.
- `start_charge`: how long a new job is charged the threads it was granted and does not yet use. The
  charge then falls to nothing over half as long again. A job whose use cannot be read is charged
  its whole grant for 2 s. A shard whose units have all been measured before is charged the threads
  they used on average, not the whole grant, unless its step states `request.cpu`. A step keeps the
  full charge while none of its jobs has used 1.5 CPUs or more over one `window`, so one that used
  about one CPU and then uses two or more is charged in full at first. That lasts until its first job
  that used 1.5 CPUs or more ends. From then on its jobs, those already queued too, are charged the
  average of their units, which still holds the earlier, lower use. A step (a build too) that has used
  two CPUs and then uses more is likewise charged its old average until the measured busy time, an
  average over 2 s by default, shows the rest. Steps without `units` always keep the full charge.
- `max_jobs`: most jobs running at once; `auto` is `max(4, threads * 1.5)`.
- `crowded`: a percentage of processor pressure (the share of the last 10 s in which some task
  waited for a CPU). Above it, at most one job starts per sample. The same applies while a running
  job's processor use cannot be read.

### `[memory]`
- `mode`: what airspace does with its memory decisions. `hold`, the default, makes new starts wait
  and never stops or pauses running work. When no job runs, `hold` admits the first one. `shadow`
  records the decisions and acts on none. `enforce` also stops jobs under memory pressure. A
  profile's `memory` limit holds starts in `hold` only. With cgroup enforcement, a run with `--memory`
  keeps its stated-size cap. Other jobs get an estimate-based cap in `enforce` mode only, bounded by
  `unstated_ceiling` where it applies.
- `desktop_cushion`: memory kept free for the desktop; `auto` is `max(7% of RAM, min(2 GiB, RAM / 8))`.
- `growth_horizon`: how far ahead memory growth is forecast when deciding a start.
- `sample_interval`: memory sampling period while jobs start or run.
- `idle_sample_interval`: memory sampling period when nothing runs.
- `startup_settle`: time after a start before its memory debit is released, plus two fresh samples.
- `large_cutoff`: an estimate at or above this counts as a large start; `auto` is `max(13% of RAM, min(4 GiB, RAM / 4))`.
- `heavy`: a job whose memory estimate or stated size is at least this is heavy. `hold-heavy` holds
  it, and the disk guard spaces its start. `auto` is RAM divided by 64.
- `unknown_estimate`: estimate for a unit with no history; `auto` is `max(7% of RAM, min(1 GiB, RAM / 8))`.
- `estimate_percentile`: which percentile of past peaks becomes the estimate once enough runs exist.
- `estimate_margin`: percentage added on top of the estimate.
- `estimate_margin_min`: smallest margin added on top of the estimate.
- `history_runs`: how many past runs of a unit the estimate looks at.
- `min_runs_for_tail`: runs needed before the percentile is used instead of the largest observed peak.
- `cap_margin`: percentage added to a memory cap above the estimate, or above a run's `--memory` size.
- `cap_margin_min`: smallest margin added to a memory cap.
- `retry_factor`: multiplier applied to a cap when a shard is retried after hitting it.
- `cap_retries`: how many times a shard may be retried after hitting its memory cap.
- `unstated_ceiling`: the most memory a run without `--memory`, or a shard whose step states no memory, may use under cgroup enforcement. It defaults to 60% of RAM, and `"off"` removes it. If RAM minus the profile's `keep_free.memory` leaves a smaller positive amount, the ceiling drops to that amount. A job may also use up to 8 GiB of swap when the ceiling sets its limit, including when it ties the estimate-based cap. With the ceiling off, an estimate-based cap in enforce mode still sets swap to zero. `aspc config set memory.unstated_ceiling 24GiB` applies to jobs started afterwards. An edit by hand takes effect after a daemon restart.

### `[pressure]`
- `window`: length of one pressure reading window.
- `pause_some`: memory "some" pressure above this pauses new starts.
- `urgent_full`: memory "full" pressure above this moves to stopping.
- `stop_some`: memory "some" pressure above this, held for `stop_windows`, stops a job.
- `stop_windows`: consecutive windows of high pressure needed before a stop.
- `resume_some`: a window counts as calm only with memory "some" pressure below this.
- `resume_full`: and with memory "full" pressure below this. A missing or unreadable reading restarts the count of calm windows. Remove it before rolling back to a version without it.
- `resume_windows`: consecutive calm windows needed before starts resume.

### `[disk]`
The disk guard makes starts wait while the disk is stalled.

- `blocked`: a count of tasks blocked on the disk. That many on two samples in a row is a stall;
  `auto` is `max(4, threads / 4)`, rounded up.
- `full`: a percentage above 0% through 100%. It is the share of the last 10 s in which every task
  waited for the disk. That much is a stall.
- `heavy_gap`: while the disk is stalled, a second job that is heavy or of unknown size waits while
  one is still running, and such starts are at least this far apart.

A memory sample more than 1 s late is also a stall. The stall ends after 2 s with fewer blocked tasks
than half of `blocked`, rounded up, and a `full` reading under 8%.

### `[queue]`
- `backfill_age_limit`: how long a queued entry waits before it gets first claim on the threads,
  ports or resource it is blocked on. Entries it holds back wait with `age_limit`.
- `client_grace`: how long a waiting request survives after its caller disconnects.
- `ready_hold`: how long an admitted `run` request waits for its caller to attach stdio.
- `result_retention`: how long a finished gate's result is kept for `aspc attach`.
- `max_requeues`: how many times a shard stopped for pressure or lost may be queued again.

### `[profile]`
- `default`: the profile used at start and after a timed switch ends.

### `[profiles.<name>]`
`desk`, `server` and `gaming` are built in; a table with one of those names overrides it. A table
with any other name makes a new profile. It takes from `desk` each key it does not set.

- `cpu`: CPUs the jobs may use together, where one CPU is one hardware thread: a number (decimals
  allowed), a percentage such as `"50%"`, or `"auto"`, the threads left after `keep_free.cpu`.
- `memory`: memory the jobs may use together: a size, a percentage or `"auto"`, which is RAM less
  `keep_free.memory`. A percentage gives at least 1 GiB.
- `keep_free.cpu`: whole threads left for other use; `"auto"` is `max(1, threads / 16)`, and never
  more than `threads - 1`.
- `keep_free.memory`: memory kept free for other use; `"auto"` is `memory.desktop_cushion`.
- `keep_cpus`: CPU list kept free of airspace work by affinity; empty keeps none.
- `new_work`: `start` admits everything that fits; `hold-heavy` holds heavy jobs; `hold-all` holds
  every new start. A job is heavy when its memory estimate or stated size is at least
  `memory.heavy`, or its lowest thread count is at least a quarter of the host's threads, rounded
  up, and at least 2.
- `priority`: a map from a client name or repo base name to `low`, `normal` or `high`; empty here.

The built-in profiles:

| Profile | `cpu` | `memory` | `keep_free.cpu` | `keep_free.memory` | `new_work` |
| --- | --- | --- | --- | --- | --- |
| `desk` | `auto` | `auto` | `auto` | `auto` | `start` |
| `gaming` | 25% of threads, at least 1 | 25% of RAM, at least 1 GiB | as `desk` | as `desk` | `hold-heavy` |
| `server` | every thread | RAM less its `keep_free.memory` | 0 | half of `desk`'s | `start` |

With cgroup enforcement, a `cpu` limit that a profile states is written to the kernel for all jobs
together. `gaming` and `server` state one; `desk` does not until you set it. Without cgroup
enforcement it limits starts only, and `status` says so. A `memory` limit holds starts only. A
switch never stops running work.

### `[dashboard]`
- `enabled`: whether the dashboard HTTP front end starts.
- `listen`: the localhost address the dashboard listens on.
- `lan`: a second address for LAN access. Empty means off. The LAN listener uses plain HTTP, so login tokens and session cookies travel in cleartext.
- `token_file`: where the dashboard write token is stored. Defaults to the state directory. Rotating the token revokes browser sessions.
- `session_absolute_timeout`: maximum browser session lifetime after sign-in. Defaults to `12h`.
- `session_idle_timeout`: maximum time between authenticated browser requests. Defaults to `1h`. An open event stream or download does not extend the idle timeout.
- `hosts`: extra `name` or `name:port` values the dashboard accepts as `Host` and `Origin`. An entry may not be empty. Remove it before rolling back to a version without it.

The dashboard keeps up to 64 sessions in memory and evicts the oldest on sign-in when full. A same-origin `POST /logout` revokes the session in its cookie.

### `[ports]`
- `range`: TCP port range that port blocks are leased from.

### `[resources]`
- `setup_timeout`: longest a resource setup hook may run.
- `teardown_timeout`: longest a resource teardown hook may run.
- `idle_teardown`: how long an unused pooled instance is kept before teardown.

### `[gate]`
- `shard_target`: the most wall time a shard is planned to take when a gate is split. Batches are
  sized to the threads the profile allows, from 10 s up to this long.
- `max_shards`: most shards one step may split into; `auto` is twice the thread count.
- `unknown_unit_duration`: duration assumed for a unit with no history.
- `default_timeout`: per-shard-attempt timeout when a step sets none.
- `guard`: default runtime guard mode. `report` looks for units that fail only beside other work and lists them, `write` also adds them to `airspace.serial.toml`, and `off` runs nothing again.
- `guard_max_units`: most re-runs the guard may use on one failed shard. Each part of the shard and each unit run alone counts as one.
- `prove_runs`: default number of parallel runs in `aspc serial prove`.

### `[stop]`
- `grace`: time between SIGTERM and SIGKILL when stopping a job in advisory mode.

### `[sampler]`
- `history_interval`: period of the `utilisation.jsonl` samples.
- `rotate_bytes`: size at which an append-only log is rotated.

### `[enforcement]`
- `mode`: `auto` picks cgroup enforcement when available and no conflict is active; `advisory` and `cgroup` force one.
- `recheck`: how often the daemon re-evaluates whether it can upgrade to cgroup enforcement.
- `conflicts`: other schedulers that make airspace stay advisory while their socket accepts connections. None by default. Declare each with a name and the path of its socket:

```toml
[[enforcement.conflicts]]
name = "other-scheduler"
socket = "$XDG_RUNTIME_DIR/other-scheduler/daemon.sock"
```

### `[route]`
- `enabled`: whether the Claude Code hook rewrites heavy commands through `aspc run`.
- `heavy`: an empty list uses the built-in heavy-command list; a non-empty list replaces it.
- `extra`: commands to add to the routed list, each a program and optionally its first arguments, such as `task e2e`. An entry may not be empty. Remove it before rolling back to a version without it.
- `skip`: commands to take out of the routed list, written the same way; it wins over `heavy` and `extra`. An entry may not be empty. Remove it before rolling back to a version without it.

### `[client]`
- `pass_env`: names of the caller's variables passed to jobs, besides `HOME` and `PATH`. A name may not be empty, contain `=`, or start with `AIRSPACE_`. Remove it before rolling back to a version without it.

### `[logs]`
- `max_bytes`: largest stored log for one job; `"off"` removes the cap. `0` is refused. Remove it before rolling back to a version without it.
