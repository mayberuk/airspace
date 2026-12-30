"""Adds pytest-xdist workers to a running session when airspace grants more threads.

It rests on private parts of pytest-xdist. Any error ends the growing, never the test run.
"""

import os
import threading
import time
from types import SimpleNamespace

import pytest

DIR_VAR = "AIRSPACE_GROW_DIR"
MOST_VAR = "AIRSPACE_THREADS_MAX"
# airspace rewrites the count every second; this long unchanged means no daemon is answering.
STALE_SECONDS = 5.0
POLL_SECONDS = 0.2
# `each` runs every test on every worker, so one more worker would be one more whole run.
DISTS = ("load", "loadscope", "loadfile", "loadgroup", "worksteal")


def pytest_configure(config):
    # Removed in workers and controller alike, so a pytest started by a test stays out.
    folder = os.environ.pop(DIR_VAR, None)
    most = os.environ.pop(MOST_VAR, None)
    if folder and not hasattr(config, "workerinput"):
        config.pluginmanager.register(Grower(config, folder, most), "airspace-grower")


class Grower:
    def __init__(self, config, folder, most):
        self.config = config
        self.folder = folder
        self.most = most
        self.session = None
        self.broken = False
        self.said = None
        self.initial = 0
        self.added = set()
        self.joined = set()
        self.collected = set()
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

    def pytest_sessionfinish(self):
        self.stop.set()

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
            "_clone_node",
            "worker_errordown",
            "worker_collectionfinish",
            "worker_collectreport",
            "worker_workerready",
        ):
            if not hasattr(session, part):
                return self.cannot("this pytest-xdist has no " + part)
        specs = session.nodemanager.specs
        if not all(spec.popen and isinstance(spec._spec, str) for spec in specs):
            return self.cannot("only local workers can be added")
        self.most = int(self.most)
        self.session = session
        self.initial = self.want = len(specs)
        self.wrap(session)
        session.worker_airspace_grow = self.grow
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
                self.say("full", self.initial + len(self.joined))
            else:
                while self.initial + len(self.added) < want:
                    self.add()
                self.say("ready", self.initial + len(self.joined))
        except Exception as error:
            self.cannot(repr(error))

    def full(self, sched):
        """Whether one more worker would find nothing to do."""
        if self.session.shuttingdown or getattr(self.session, "shouldstop", False):
            return True
        if hasattr(sched, "workqueue"):
            return not sched.workqueue
        if sched.pending:
            return False
        if hasattr(sched, "steal_requested_from_node"):
            # A worker keeps two tests, so only a third can be taken from it.
            return all(len(tests) < 3 for tests in sched.node2pending.values())
        return True

    def add(self):
        import execnet

        # A copy, because `_clone_node` gives the spec it is handed a new id.
        spec = execnet.XSpec(self.session.nodemanager.specs[0]._spec)
        stand_in = SimpleNamespace(gateway=SimpleNamespace(spec=spec))
        self.added.add(self.session._clone_node(stand_in))

    def wrap(self, session):
        """Keeps an added worker that fails before it has collected from failing the run."""
        errordown = session.worker_errordown
        collectionfinish = session.worker_collectionfinish
        collectreport = session.worker_collectreport
        ready = session.worker_workerready

        def new(node):
            return node in self.added and node not in self.collected

        def on_errordown(node, error=None):
            if new(node):
                session._active_nodes.discard(node)
                return self.retire(node, "an added worker stopped while starting")
            return errordown(node=node, error=error)

        def on_collectreport(node, rep):
            if new(node) and rep.failed:
                return self.cannot("an added worker could not collect the tests")
            return collectreport(node=node, rep=rep)

        def on_collectionfinish(node, ids, **more):
            if new(node) and list(ids) != list(session.sched.collection):
                return self.retire(node, "an added worker collected other tests")
            if new(node):
                if session.shuttingdown:
                    return node.shutdown()
                session.sched.add_node(node)
            self.collected.add(node)
            return collectionfinish(node=node, ids=ids, **more)

        def on_ready(node, workerinfo):
            if not new(node) or session.shuttingdown:
                return ready(node=node, workerinfo=workerinfo)
            # The scheduler hands tests to every worker it knows, so it learns of this one only
            # once the same tests were collected.
            node.workerinfo = dict(workerinfo, id=node.gateway.id, spec=node.gateway.spec)
            self.config.hook.pytest_testnodeready(node=node)

        session.worker_workerready = on_ready
        session.worker_errordown = on_errordown
        session.worker_collectreport = on_collectreport
        session.worker_collectionfinish = on_collectionfinish

    def retire(self, node, why):
        node.shutdown()
        self.cannot(why)

    @pytest.hookimpl(optionalhook=True)
    def pytest_testnodeready(self, node):
        if node in self.added:
            self.joined.add(node)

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
