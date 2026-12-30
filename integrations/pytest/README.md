# pytest-airspace

A pytest plugin that lets a test run under [airspace](../../README.md) start with a few
pytest-xdist workers and add more while it runs, when airspace grants more threads.

## Use

Install it next to pytest and pytest-xdist, in the environment the tests run in:

```sh
pip install ./integrations/pytest
```

Then let the step grow in `airspace.toml`:

```toml
[steps.test]
run = "pytest -n {threads}"
threads = "1..8"
grow = true
```

Outside airspace the plugin does nothing.

## What it does

- It adds workers the way pytest-xdist replaces a crashed one. It never removes a worker and
  never goes above the number in `AIRSPACE_THREADS_MAX`.
- It works with `--dist load`, `loadscope`, `loadfile`, `loadgroup` and `worksteal`, and with
  local workers only.
- It removes `AIRSPACE_GROW_DIR` and `AIRSPACE_THREADS_MAX` from the environment, so a pytest
  started by a test does not use them.
- When it cannot add workers it tells airspace why and the run goes on as it started.
- When airspace stops answering for 5 seconds, it goes to the number in `AIRSPACE_THREADS_MAX`.

## Limits

- It uses private parts of pytest-xdist, so a new pytest-xdist release can stop it growing.
  The run still passes, and airspace starts the step with its full width again.
- `PYTEST_XDIST_WORKER_COUNT` and `workercount` keep the starting number of workers.
- Added workers get new worker ids (`gw4` after four workers). A resource that is set up once
  per starting worker id has to exist for the added ids too.

## Tests

```sh
pip install -e ./integrations/pytest
pytest integrations/pytest/tests
```
