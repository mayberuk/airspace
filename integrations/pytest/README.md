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

- It starts workers with pytest-xdist's own code, and hands one over to pytest-xdist only once it
  has collected the same tests and reached its test loop. One that fails before then is dropped and
  the run goes on without it; after that it counts like any other worker.
- It never removes a worker that joined and never goes above the number in `AIRSPACE_THREADS_MAX`.
- It adds local workers only.
- It removes `AIRSPACE_GROW_DIR` and `AIRSPACE_THREADS_MAX` from the environment, so a pytest
  started by a test does not use them.
- When it cannot add workers it tells airspace why and the run goes on with the workers it has.
- When airspace stops answering for 5 seconds, it goes to the number in `AIRSPACE_THREADS_MAX`.

## Where it grows

| pytest-xdist mode | Grows |
| --- | --- |
| `--dist load` (what `-n` uses), `loadscope`, `loadfile`, `worksteal` | yes |
| `--dist loadgroup` | no |
| `--dist each`, `no`, or no `-n` | no |

It needs pytest-xdist 3.2 or later and is tested with 3.2.0 on pytest 7.0.0 and 3.9.0 on pytest
9.2.0. Versions between those are not tested.

A step that cannot grow starts with its full number of threads. One exception: when the mode is set
outside `airspace.toml`, such as in `pytest.ini`, and an earlier run in another mode showed that the
step can grow, a run can still start narrow. Its first parts are then started again with the full
number if the step is `rerunnable`, and stay narrow if not.

## Limits

- It uses private parts of pytest-xdist, so a new pytest-xdist release can stop it growing.
  The run still passes, and airspace starts the step with its full width again.
- An added worker loads `conftest.py` and collects while tests already run, so that code must not
  reset anything the running tests share.
- A run that ends while an added worker is still starting gives it 1 second to leave, then kills it.
  With pytest-cov it can leave a `.coverage.*` file behind.
- A worker that another plugin's `pytest_runtestloop` hook stops counts as a crashed worker.
- For a worker that never joins, `pytest_configure_node` runs but `pytest_testnodeready` and
  `pytest_testnodedown` do not.
- `PYTEST_XDIST_WORKER_COUNT` and `workercount` keep the starting number of workers.
- Added workers get new worker ids (`gw4` after four workers). A resource that is set up once
  per starting worker id has to exist for the added ids too.

## Tests

```sh
pip install -e ./integrations/pytest
pytest integrations/pytest/tests
```
