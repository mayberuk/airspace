Choose airspace when several agents share one Linux machine and you want their builds and tests to share its measured free capacity, with a reason recorded for each wait.

- **One heavy command at a time is enough.** Use `flock`. If one runner's worker cap keeps the machine usable, keep that setting.
- **You need macOS, Windows or more machines.** Look at a cross-platform or distributed queue below.
- **You want to split slow tests on a shared host.** airspace uses idle threads across the machine, can rerun failures alone and keep a [serial lane](page:gates#serial-lane), and can allocate resources such as a database or a block of ports per shard.

## Tools for agent commands

| Tool | When to use it |
|---|---|
| [Takt](https://takt.now/overview/) | Queue jobs on Linux, macOS or Windows and send work to other machines. |
| [Robosled](https://github.com/robosled/robosled) | Schedule by learned memory use without a daemon, including on macOS or WSL2. |
| [Sluice](https://josegarrido.dev/en/sluice-shared-queue-so-your-agents-stop-repeating-tests/) | Reuse results when Linux agents run the same check on the same files. |
| [turnstile](https://turnstile.marginalutility.dev) | Coordinate builds and tests by memory on a Mac, with a menu bar app. |
| [xq](https://claudepluginhub.com/marketplaces/freddi-kit-xq) | Queue builds and give each Xcode simulator to one job at a time on a Mac. |

## General tools

| Tool | When to use it |
|---|---|
| [pueue](https://github.com/Nukesor/pueue) | Queue, pause and resume commands, with a queue that survives crashes. |
| [flock](https://man7.org/linux/man-pages/man1/flock.1.html) | Let one shell command at a time hold a file lock. |
| [systemd-run](https://www.freedesktop.org/software/systemd/man/latest/systemd-run.html) | Start a command in a temporary systemd unit with its own limits. |
| [nextest test groups](https://nexte.st/docs/configuration/test-groups/) | Cap how many tests of a group run at once in one Rust test run. |
| [pytest-xdist](https://pytest-xdist.readthedocs.io/en/stable/distribution.html) | Spread tests across workers in one pytest run. |
| [Turborepo](https://turborepo.com/docs/reference/run) | Cache task results and run work for affected packages. |
| [Nx Cloud](https://nx.dev/docs/features/ci-features/distribute-task-execution) | Distribute continuous integration tasks across machines. |
| [Bazel remote execution](https://bazel.build/remote/rbe) | Run Bazel builds and tests across machines. |

## Docker and Kubernetes limits

[Docker](https://docs.docker.com/engine/containers/resource_constraints/) can cap the CPUs and memory of a container. By default a container has no such cap. [Kubernetes](https://kubernetes.io/docs/concepts/configuration/manage-resources-containers/) takes a request and a limit for each container: it uses the request to choose a machine, and the limit is enforced on that machine.

Use them when each job needs its own image, file system or network, or when work must be placed across several machines. airspace does none of that. It runs ordinary commands as your user on one machine, starts them on the capacity it measures as free, and limits them with the [machine limits](page:limits) you set.

The words are close: `cpu`, `memory`, `request` and `limit`. Sizes such as `8GiB` and `8Gi` are both accepted. The `m` suffix for a thousandth of a CPU is not: write `0.4`.

A container that a test starts through a Docker daemon is outside every airspace limit, so give it limits of its own.

## How this was checked

This comparison uses the linked project documentation as of 26 December 2026, and the Docker and Kubernetes pages as of 28 December 2026. We did not run or benchmark the tools. Send corrections to the [airspace issue tracker](https://github.com/mayberuk/airspace/issues).

## Using them together

airspace runs commands, so your test runner stays. A step can call pytest, nextest, Turborepo or Bazel, and airspace decides when it starts and how many threads it is told it has:

@cmd(run-pytest)

@cmd(run-test)

A runner that starts its own workers can take airspace’s thread count through the [step command’s `{threads}` placeholder](page:contract#airspacetoml-schema-version-1).

`flock` still helps for a lock that has nothing to do with scheduling, and `systemd-run` for limits on programs airspace did not start.
