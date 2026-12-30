"""Each test runs a real pytest session in a subprocess and plays the daemon's part."""

import os
import signal
import subprocess
import sys
import threading
import time
from pathlib import Path

import pytest

# Appends the worker that ran each test, so a test can count runs and workers.
CONFTEST = """
import os, time
import pytest

@pytest.fixture
def ran(request):
    def record(seconds=0.1):
        worker = os.environ.get("PYTEST_XDIST_WORKER", "none")
        with open(os.environ["RAN"], "a") as log:
            log.write(request.node.nodeid + " " + worker + "\\n")
        time.sleep(seconds)
    return record
"""


class Run:
    def __init__(self, root):
        self.root = root
        self.grow = root / "grow"
        self.grow.mkdir()
        self.log = root / "ran"
        self.log.write_text("")
        self.threads = 1
        self.done = threading.Event()
        self.reports = []
        (root / "conftest.py").write_text(CONFTEST)
        (root / "pytest.ini").write_text("[pytest]\n")

    def files(self, count=4, each=15, seconds=0.1):
        for file in range(count):
            (self.root / f"test_f{file}.py").write_text(
                "import pytest\n"
                f"@pytest.mark.parametrize('n', range({each}))\n"
                f"def test_it(n, ran):\n    ran({seconds})\n"
            )
        return count * each

    def write_count(self):
        temporary = self.grow / ".threads.tmp"
        temporary.write_text(f"{self.threads}\n")
        temporary.replace(self.grow / "threads")

    def read_report(self):
        report = self.grow / "addon"
        if report.exists():
            line = report.read_text().strip()
            if line and (not self.reports or self.reports[-1] != line):
                self.reports.append(line)

    def daemon(self, refresh, grant):
        first = True
        written = 0.0
        while not self.done.wait(0.05):
            self.read_report()
            if grant and grant[0](self):
                self.threads, grant = grant[1], None
                written = 0.0
            if (refresh or first) and time.monotonic() - written >= 1.0:
                self.write_count()
                written, first = time.monotonic(), False

    def start(self, *args, most=4, airspace=True, refresh=True, grant=None):
        env = {k: v for k, v in os.environ.items() if not k.startswith(("PYTEST_", "AIRSPACE_"))}
        env["RAN"] = str(self.log)
        if airspace:
            env["AIRSPACE_GROW_DIR"] = str(self.grow)
            env["AIRSPACE_THREADS_MAX"] = str(most)
        self.write_count()
        self.daemon_thread = threading.Thread(target=self.daemon, args=(refresh, grant))
        self.daemon_thread.start()
        self.process = subprocess.Popen(
            [sys.executable, "-m", "pytest", "-q", "-p", "no:cacheprovider", *args],
            cwd=self.root,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            start_new_session=True,
        )

    def wait(self, timeout=60):
        try:
            self.output = self.process.communicate(timeout=timeout)[0]
        finally:
            if self.process.poll() is None:
                os.killpg(self.process.pid, signal.SIGKILL)
            self.done.set()
            self.daemon_thread.join()
            self.read_report()
        return self.process.returncode

    def ran(self):
        return [tuple(line.rsplit(" ", 1)) for line in self.log.read_text().splitlines()]

    def workers(self):
        return {worker for _, worker in self.ran()}


@pytest.fixture
def run(tmp_path):
    return Run(tmp_path)


def after(count):
    return lambda run: len(run.ran()) >= count


def assert_each_once(run, total):
    names = [name for name, _ in run.ran()]
    assert len(names) == total and len(set(names)) == total, run.output


@pytest.mark.parametrize("dist", ["load", "worksteal", "loadfile", "loadscope"])
@pytest.mark.parametrize("to", [2, 4])
def test_grows_and_runs_every_test_once(run, dist, to):
    total = run.files(count=8, each=10)
    run.start("-n", "1", "--dist", dist, grant=(after(3), to))
    assert run.wait() == 0, run.output
    assert_each_once(run, total)
    assert len(run.workers()) == to, run.output
    assert f"ready {to}" in run.reports or f"full {to}" in run.reports, run.reports


def test_never_goes_above_the_most(run):
    total = run.files()
    run.start("-n", "1", most=2, grant=(after(3), 9))
    assert run.wait() == 0, run.output
    assert_each_once(run, total)
    assert len(run.workers()) == 2


@pytest.mark.parametrize("when", ["before", "after"])
def test_a_worker_that_crashes_is_still_replaced(run, when):
    total = run.files()
    # Collected first, so the first worker runs it before anything else.
    (run.root / "test_a_crash.py").write_text(
        "import os, time\n"
        "def test_crash(ran):\n"
        "    ran(0)\n"
        f"    time.sleep({0 if when == 'before' else 2.0})\n"
        "    os._exit(3)\n"
    )
    run.start("-n", "1", grant=(after(6 if when == "before" else 1), 2))
    assert run.wait() == 1, run.output
    assert "crashed while running" in run.output
    assert f"1 failed, {total} passed" in run.output
    assert run.ran()[0][0].startswith("test_a_crash.py")
    assert_each_once(run, total + 1)
    assert len(run.workers()) == 3, run.output
    assert not any(line.startswith("cannot") for line in run.reports), run.reports


def test_a_request_after_the_last_hand_out_adds_nothing(run):
    for n in range(2):
        (run.root / f"test_slow{n}.py").write_text("def test_it(ran):\n    ran(2.5)\n")
    run.start("-n", "2", grant=(after(2), 4))
    run.threads = 2
    assert run.wait() == 0, run.output
    assert len(run.workers()) == 2
    assert run.reports[-1] == "full 2", run.reports


def test_with_loadgroup_it_says_it_cannot_grow(run):
    total = run.files(each=3)
    run.start("-n", "1", "--dist", "loadgroup", grant=(after(3), 2))
    assert run.wait() == 0, run.output
    assert_each_once(run, total)
    assert run.reports == ["cannot this --dist mode cannot take more workers"]


def test_missing_private_parts_give_cannot_grow_and_a_normal_run(run):
    total = run.files()
    with open(run.root / "conftest.py", "a") as conftest:
        # The only starting worker is past the point where pytest-xdist needs it.
        conftest.write(
            "\ndef pytest_configure_node(node):\n    del type(node.nodemanager).setup_node\n"
        )
    run.start("-n", "1", grant=(after(3), 2))
    assert run.wait() == 0, run.output
    assert_each_once(run, total)
    assert len(run.workers()) == 1
    assert run.reports == ["cannot this pytest-xdist has no setup_node"]


def test_an_added_worker_that_cannot_start_leaves_the_run_passing(run):
    total = run.files()
    with open(run.root / "conftest.py", "a") as conftest:
        conftest.write(
            "\nif os.environ.get('PYTEST_XDIST_WORKER', 'gw0') != 'gw0':\n    os._exit(4)\n"
        )
    run.start("-n", "1", grant=(after(3), 2))
    assert run.wait() == 0, run.output
    assert_each_once(run, total)
    assert run.reports[-1].startswith("cannot an added worker"), run.reports


@pytest.mark.parametrize("dist", ["load", "worksteal", "loadfile"])
@pytest.mark.parametrize("args", [(), ("-x",)])
@pytest.mark.parametrize("fault", ["other tests", "collection error"])
def test_an_added_worker_that_collects_wrongly_leaves_the_run_passing(run, dist, fault, args):
    total = run.files(count=8)
    first = "os.environ.get('PYTEST_XDIST_WORKER', 'gw0') == 'gw0'"
    condition = f"if {first}:\n    " if fault == "other tests" else f"assert {first}\n"
    (run.root / "test_zz.py").write_text(f"import os\n{condition}def test_z(ran): ran()\n")
    run.start("-n", "1", "--dist", dist, *args, grant=(after(3), 2))
    assert run.wait() == 0, run.output
    assert_each_once(run, total + 1)
    assert run.reports[-1].startswith("cannot an added worker"), run.reports


# A controller this slow still has work to hand out when the dead worker's events reach it.
@pytest.mark.parametrize("args", [(), ("--max-worker-restart=0",)])
@pytest.mark.parametrize(
    "fault, controller",
    [
        ("dies", "idle"),
        ("dies", "busy"),
        ("fails", "idle"),
        ("fails", "busy"),
        ("dies in its loop", "busy"),
    ],
)
def test_an_added_worker_lost_after_collecting_loses_no_test(run, args, fault, controller):
    total = run.files(count=6, each=6, seconds=0.05)
    hooks = {
        "dies": "@pytest.hookimpl(trylast=True)\n"
        "def pytest_collection_finish():\n    if added: os._exit(3)\n",
        # Runs between the add-on's hook and pytest-xdist's.
        "dies in its loop": "class Loop:\n"
        "    def pytest_runtestloop(self):\n        if added: os._exit(3)\n"
        "def pytest_configure(config):\n    config.pluginmanager.register(Loop())\n",
        "fails": "def pytest_collection_modifyitems():\n    assert not added\n",
    }
    with open(run.root / "conftest.py", "a") as conftest:
        conftest.write("\nadded = os.environ.get('PYTEST_XDIST_WORKER', 'gw0') != 'gw0'\n")
        conftest.write(hooks[fault])
        if controller == "busy":
            conftest.write(
                "def pytest_runtest_logreport():\n"
                "    if 'PYTEST_XDIST_WORKER' not in os.environ: time.sleep(0.05)\n"
            )
    run.start("-n", "1", *args, grant=(after(3), 2))
    assert run.wait() == 0, run.output
    assert_each_once(run, total)
    assert run.reports[-1].startswith("cannot an added worker"), run.reports


@pytest.mark.parametrize("dist", ["load", "worksteal", "loadfile"])
@pytest.mark.parametrize("busy", ["starting", "collecting"])
def test_the_run_ends_without_waiting_for_an_added_worker(run, dist, busy):
    total = run.files(count=8, each=5)
    slow = "\nif os.environ.get('PYTEST_XDIST_WORKER', 'gw0') != 'gw0':\n    time.sleep(30)\n"
    if busy == "starting":
        with open(run.root / "conftest.py", "a") as conftest:
            conftest.write(slow)
    else:
        (run.root / "test_zz.py").write_text("import os, time" + slow)
    run.start("-n", "1", "--dist", dist, grant=(after(3), 2))
    assert run.wait() == 0, run.output
    assert time.time() - run.log.stat().st_mtime < 6
    assert_each_once(run, total)
    assert not any(line.startswith("cannot") for line in run.reports), run.reports
    assert ("ready 2" in run.reports) == (busy == "collecting"), run.reports


# pytest-xdist 3.2 hangs here with `loadfile`, with or without the add-on.
@pytest.mark.parametrize("dist", ["load", "worksteal"])
def test_another_worker_may_crash_while_an_added_one_starts(run, dist):
    total = run.files(count=8)
    with open(run.root / "conftest.py", "a") as conftest:
        conftest.write("\nif os.environ.get('PYTEST_XDIST_WORKER') == 'gw2':\n    time.sleep(3)\n")
    (run.root / "test_a_crash.py").write_text(
        "import os\ndef test_crash(ran):\n    ran(1.5)\n    os._exit(3)\n"
    )
    run.threads = 2
    run.start("-n", "2", "--dist", dist, grant=(after(1), 3))
    assert run.wait() == 1, run.output
    assert "INTERNALERROR" not in run.output
    assert_each_once(run, total + 1)


def test_without_xdist_workers_it_says_it_cannot_grow(run):
    total = run.files(each=2, seconds=0)
    run.start()
    assert run.wait() == 0, run.output
    assert_each_once(run, total)
    assert run.reports == ["cannot pytest-xdist is not running: pass -n"]


def test_a_count_that_stops_changing_means_the_most(run):
    total = run.files(count=4, each=25, seconds=0.1)
    run.start("-n", "1", most=3, refresh=False)
    assert run.wait() == 0, run.output
    assert_each_once(run, total)
    assert len(run.workers()) == 3, run.output


def test_without_airspace_nothing_happens(run):
    total = run.files()
    run.start("-n", "1", airspace=False, grant=(after(3), 4))
    assert run.wait() == 0, run.output
    assert_each_once(run, total)
    assert len(run.workers()) == 1
    assert run.reports == []


def test_a_pytest_started_by_a_test_stays_out(run):
    (run.root / "test_env.py").write_text(
        "import os\n"
        "def test_env():\n"
        "    assert 'AIRSPACE_GROW_DIR' not in os.environ\n"
        "    assert 'AIRSPACE_THREADS_MAX' not in os.environ\n"
    )
    run.start("-n", "1")
    assert run.wait() == 0, run.output


def test_x_still_stops_a_grown_run(run):
    total = run.files(count=4, each=25)
    (run.root / "test_a_fail.py").write_text(
        "def test_fail(ran):\n    ran(1.5)\n    assert False\n"
    )
    run.start("-x", "-n", "1", grant=(after(1), 2))
    assert run.wait() != 0
    assert "stopping after 1 failures" in run.output
    assert len(run.workers()) == 2
    assert len(run.ran()) < total


def test_ctrl_c_still_stops_a_grown_run(run):
    run.files(count=4, each=100)
    run.start("-n", "1", grant=(after(3), 2))
    deadline = time.monotonic() + 30
    while len(run.workers()) < 2 and time.monotonic() < deadline:
        time.sleep(0.05)
    assert len(run.workers()) == 2
    os.killpg(run.process.pid, signal.SIGINT)
    assert run.wait(timeout=20) == 2, run.output
    assert len(run.ran()) < 400
