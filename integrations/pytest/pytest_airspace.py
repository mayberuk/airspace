"""Adds pytest-xdist workers to a running session when airspace grants more threads.

It rests on private parts of pytest-xdist. pytest-xdist learns of an added worker only once that
worker has collected the same tests and reached its test loop, so one that fails before then cannot
change the run.
"""

import os
import subprocess
import threading
import time

import pytest

DIR_VAR = "AIRSPACE_GROW_DIR"
MOST_VAR = "AIRSPACE_THREADS_MAX"
# airspace rewrites the count every second; this long unchanged means no daemon is answering.
STALE_SECONDS = 5.0
POLL_SECONDS = 0.2
# pytest-xdist itself waits 10 s at the end for each worker that is still starting.
LEAVE_SECONDS = 1.0
# `each` runs every test on every worker, so one more worker would be one more whole run.
# With `loadgroup` the scheduler's test ids differ from the collected ones.
DISTS = ("load", "loadscope", "loadfile", "worksteal")
ADDED_KEY = "airspace_added"


def pytest_configure(config):
    # Removed in workers and controller alike, so a pytest started by a test stays out.
    folder = os.environ.pop(DIR_VAR, None)
    most = os.environ.pop(MOST_VAR, None)
    if folder and not hasattr(config, "workerinput"):
        config.pluginmanager.register(Grower(config, folder, most), "airspace-grower")


@pytest.hookimpl(tryfirst=True)
def pytest_runtestloop(session):
    if getattr(session.config, "workerinput", {}).get(ADDED_KEY):
        # Says that every collection hook has passed. It borrows an event pytest-xdist knows,
        # because an unknown one counts as a crash.
        plugins = session.config.pluginmanager.get_plugins()
        worker = next(part for part in plugins if type(part).__name__ == "WorkerInteractor")
        worker.sendevent("unscheduled", indices=[])


class Added:
    """An added worker: `starting`, then `joined` to the run or `refused`."""

    def __init__(self):
        self.state = "starting"
        self.node = None
        self.info = None
        self.collected = None


class Grower:
    def __init__(self, config, folder, most):
        self.config = config
        self.folder = folder
        self.most = most
        self.session = None
        self.broken = False
        self.said = None
        self.initial = 0
        self.added = []
        self.adding = False
        self.up = 0
        self.want = 0
        self.seen = None
        self.seen_at = time.monotonic()
        self.stop = threading.Event()

    @pytest.hookimpl(tryfirst=True)
    def pytest_runtestloop(self):
        try:
            self.start()
        except Exception as error:
            self.cannot(repr(error))

    @pytest.hookimpl(tryfirst=True)
    def pytest_sessionfinish(self):
        self.stop.set()
        try:
            self.leave()
        except Exception as error:
            self.cannot(repr(error))

    def start(self):
        session = self.config.pluginmanager.getplugin("dsession")
        if session is None:
            return self.cannot("pytest-xdist is not running: pass -n")
        if self.config.getvalue("dist") not in DISTS:
            return self.cannot("this --dist mode cannot take more workers")
        for part in (
            "queue",
            "nodemanager",
            "shuttingdown",
            "_active_nodes",
            "worker_workerready",
            "worker_collectionfinish",
        ):
            if not hasattr(session, part):
                return self.cannot("this pytest-xdist has no " + part)
        if not hasattr(session.nodemanager, "setup_node"):
            return self.cannot("this pytest-xdist has no setup_node")
        specs = session.nodemanager.specs
        if not all(spec.popen and isinstance(spec._spec, str) for spec in specs):
            return self.cannot("only local workers can be added")
        self.most = int(self.most)
        self.session = session
        self.initial = self.want = len(specs)
        session.worker_airspace_grow = self.grow
        session.worker_airspace_added = self.on_added
        self.say("ready", self.initial)
        threading.Thread(target=self.watch, name="airspace-grow", daemon=True).start()

    def watch(self):
        while not self.stop.wait(POLL_SECONDS):
            # The session's own loop runs `grow`, so the scheduler is touched by one thread.
            self.session.queue.put(("airspace_grow", {}))

    def granted(self):
        now = time.monotonic()
        try:
            path = os.path.join(self.folder, "threads")
            with open(path, "rb") as file:
                found = os.fstat(file.fileno())
                text = file.read(32)
            stamp = (found.st_ino, found.st_mtime_ns)
            if stamp != self.seen:
                self.seen, self.seen_at = stamp, now
                self.want = min(int(text), self.most)
        except (OSError, ValueError):
            pass
        return self.most if now - self.seen_at >= STALE_SECONDS else self.want

    def grow(self):
        if self.broken:
            return
        try:
            want = self.granted()
            sched = self.session.sched
            # A worker added before the first hand-out would be counted as one of the first.
            if sched.collection is None:
                self.say("ready", max(self.initial, want))
            elif self.full(sched):
                self.say("full", self.initial + self.up)
            else:
                while self.initial + len(self.added) < want:
                    self.add()
                self.say("ready", self.initial + self.up)
        except Exception as error:
            self.cannot(repr(error))

    def full(self, sched):
        """Whether one more worker would find nothing to do."""
        if self.ending():
            return True
        if hasattr(sched, "workqueue"):
            return not sched.workqueue
        if sched.pending:
            return False
        if hasattr(sched, "steal_requested_from_node"):
            # A worker keeps two tests, so only a third can be taken from it.
            return all(len(tests) < 3 for tests in sched.node2pending.values())
        return True

    def ending(self):
        return self.session.shuttingdown or getattr(self.session, "shouldstop", False)

    def add(self):
        import execnet

        worker = Added()

        def receive(event):
            self.session.queue.put(("airspace_added", {"worker": worker, "event": event}))

        # A copy, because the group writes the new worker's id into the spec.
        spec = execnet.XSpec(self.session.nodemanager.specs[0]._spec)
        self.added.append(worker)
        self.adding = True
        try:
            worker.node = self.session.nodemanager.setup_node(spec, receive)
        finally:
            self.adding = False

    @pytest.hookimpl(optionalhook=True)
    def pytest_configure_node(self, node):
        if self.adding:
            node.workerinput[ADDED_KEY] = True

    def on_added(self, worker, event):
        name, values = event
        if worker.state == "joined":
            return getattr(self.session, "worker_" + name)(**values)
        if worker.state == "refused":
            return
        try:
            proven = self.is_proven(worker, name, values)
        except Exception as error:
            return self.refuse(worker, repr(error))
        if proven:
            self.join(worker)

    def is_proven(self, worker, name, values):
        if name == "workerready":
            worker.info = values["workerinfo"]
            # Counted before it has collected: airspace takes a count that stays short for a fault.
            self.up += 1
        elif name == "collectionfinish":
            worker.collected = values
            if list(values["ids"]) != list(self.session.sched.collection):
                self.refuse(worker, "an added worker collected other tests")
        elif name == "unscheduled":
            # A dead worker's last events may still wait in the queue behind this one.
            if self.ending() or worker.node.shutting_down:
                self.refuse(worker, "an added worker stopped while starting")
            else:
                return True
        elif name == "collectreport" and values["rep"].failed:
            self.refuse(worker, "an added worker could not collect the tests")
        elif name in ("errordown", "workerfinished", "internal_error"):
            self.refuse(worker, "an added worker stopped while starting")
        return False

    def join(self, worker):
        worker.state = "joined"
        self.session._active_nodes.add(worker.node)
        self.session.worker_workerready(node=worker.node, workerinfo=worker.info)
        self.session.worker_collectionfinish(**worker.collected)

    def refuse(self, worker, why):
        worker.state = "refused"
        worker.node.shutdown()
        # A worker cut off by the end of the run says nothing about whether the step can grow.
        if not self.ending():
            self.cannot(why)

    def leave(self):
        """Ends the workers that never joined, which have run no test."""
        ends = [w.node.gateway for w in self.added if w.node and w.state != "joined"]
        for gateway in ends:
            gateway.exit()
        until = time.monotonic() + LEAVE_SECONDS
        for gateway in ends:
            try:
                gateway._io.popen.wait(max(0.0, until - time.monotonic()))
            except subprocess.TimeoutExpired:
                gateway._io.kill()

    def cannot(self, why):
        self.broken = True
        self.say("cannot", " ".join(why.split())[:100])

    def say(self, word, value):
        line = "{} {}\n".format(word, value)
        if line == self.said:
            return
        try:
            temporary = os.path.join(self.folder, ".addon.tmp")
            with open(temporary, "w", encoding="utf-8", errors="replace") as file:
                file.write(line)
            os.replace(temporary, os.path.join(self.folder, "addon"))
            self.said = line
        except OSError:
            pass
