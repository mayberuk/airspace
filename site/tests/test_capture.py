"""captures/capture.sh, run against stand-ins for the daemon, the client, the browser and node."""

import os
import pathlib
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import unittest

CAPTURES = pathlib.Path(__file__).resolve().parents[1] / "captures"
PORT = 7498
REAL_USER, REAL_HOST = "realperson", "realbox.lan"

DAEMON = """
import os, socket, time
with open(LOG + "/environment", "w") as out:
    out.write("".join(f"{k}={v}\\n" for k, v in os.environ.items()))
with open(LOG + "/pids", "a") as out:
    out.write(f"{os.getpid()}\\n")
listener = socket.socket(socket.AF_UNIX)
listener.bind(os.environ["AIRSPACE_SOCKET"])
print("dashboard http://127.0.0.1:7498", flush=True)
time.sleep(30)
"""

CLIENT = """
import json, os, sys, time
args = [a for a in sys.argv[1:] if a != "--no-local"]
flag = lambda name: os.path.exists(f"{LOG}/{name}")
planted = open(LOG + "/planted").read() if flag("planted") else ""
if args[:2] == ["--json", "status"]:
    host = open(LOG + "/host").read()
    rows = [] if flag("cancelled") else [
        {"id": "g1", "client": "claude-code", "state": "running"},
        {"id": "g2", "client": "codex", "state": "running"},
    ]
    running = [{"id": f"r{n}", "step": step} for n, step in enumerate(["e2e", "e2e", "integration"])]
    queued = [{"id": "q1", "need": {"kind": "resource", "name": "database"}}]
    print(json.dumps({
        "host": {"name": host, "threads": 32} if host else {"threads": 32},
        "holds": {"threads": [{"threads": 4}]}, "gates": rows,
        "running": running if rows else [], "queued": queued if rows else [],
    }))
elif args[:2] == ["gate", "check"]:
    open("airspace.serial.toml", "w").write("checks/unit/invoice-numbers.sh\\n")
    print("5/5 steps passed")
elif args[:2] in (["gate", "final"], ["gate", "e2e"]):
    with open(LOG + "/pids", "a") as out:
        out.write(f"{os.getpid()}\\n")
    time.sleep(30)
elif args == ["status"]:
    print("10 idle " + planted)
elif args[0] == "why":
    print("1 wait record")
elif args[0] == "cancel":
    open(LOG + "/cancelled", "w").close()
elif args == ["dashboard", "token"]:
    print("token")
"""

NODE = """
import os, sys
if sys.argv[1] == "-p":
    print(os.path.abspath(sys.argv[0]))
    raise SystemExit
open(sys.argv[sys.argv.index("--out") + 1], "wb").write(b"webp")
extra = open(LOG + "/page").read() if os.path.exists(LOG + "/page") else ""
print('<p aria-label="32 threads: 18 busy, 10 free.">' + extra + "</p>")
"""


def port_is_taken():
    with socket.socket() as probe:
        probe.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        try:
            probe.bind(("127.0.0.1", PORT))
        except OSError:
            return True
    return False


class Capture(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = pathlib.Path(temporary.name).resolve()
        self.captures = self.root / "site" / "captures"
        shutil.copytree(CAPTURES, self.captures, ignore=shutil.ignore_patterns("node_modules"))
        self.bin, self.tools, self.log = (self.root / name for name in ("bin", "tools", "log"))
        cache = self.root / "cache" / "captures"
        for folder in (self.bin, self.tools, self.log, cache / "node_modules" / "puppeteer-core"):
            folder.mkdir(parents=True)
        shutil.copy(CAPTURES / "package-lock.json", cache)
        self.python(self.bin / "airspaced", DAEMON)
        self.python(self.bin / "aspc", CLIENT)
        self.python(self.tools / "node", NODE)
        for name, body in (
            # Runs the last argument, the daemon, without the namespaces.
            ("unshare", 'eval "exec \\"\\${$#}\\""'),
            ("script", 'exec sh -c "${2#*&& }"'),
            ("id", f"echo {REAL_USER}"),
            ("uname", f"echo {REAL_HOST}"),
            ("npm", "exit 70"),
            ("flock", "exit 70"),
            ("curl", "exit 70"),
            ("chrome", "exit 70"),
        ):
            self.executable(self.tools / name, f"#!/bin/sh\n{body}\n")
        (self.log / "host").write_text("workstation")

    def executable(self, path, text):
        path.write_text(text)
        path.chmod(0o755)

    def python(self, path, body):
        self.executable(path, f"#!{sys.executable} -B\nLOG = {str(self.log)!r}\n{body}")

    def capture(self, **environment):
        env = {k: v for k, v in os.environ.items() if not k.startswith("AIRSPACE_")}
        env.update(
            PATH=f"{self.tools}{os.pathsep}{os.environ['PATH']}",
            HOME=str(self.root / "realhome"),
            CHROME=str(self.tools / "chrome"),
            AIRSPACE_SITE_CACHE=str(self.root / "cache"),
            **environment,
        )
        result = subprocess.run(
            ["sh", str(self.captures / "capture.sh"), str(self.bin)],
            env=env, capture_output=True, text=True, timeout=90,
        )
        demo = re.search(r"demo folder (/tmp/airspace-demo\.\w+)", result.stdout)
        if demo:
            self.addCleanup(shutil.rmtree, demo[1], ignore_errors=True)
        return result

    def assert_nothing_left_running(self):
        pids = [int(line) for line in (self.log / "pids").read_text().split()]
        self.assertTrue(pids)
        for pid in pids:
            with self.assertRaises(ProcessLookupError):
                os.kill(pid, 0)

    def outputs(self):
        site = self.captures.parent
        return sorted(str(p.relative_to(site)) for p in site.rglob("*") if p.is_file() and
                      p.relative_to(site).parts[0] in ("data", "static"))

    @unittest.skipIf(port_is_taken(), f"port {PORT} is in use")
    def test_writes_five_captures_from_a_private_daemon_and_stops_it(self):
        outside = str(self.root / "outside")
        result = self.capture(XDG_RUNTIME_DIR=outside, XDG_CONFIG_HOME=outside, TMPDIR=str(self.root))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.outputs(), sorted(
            [f"data/captures/{n}.{kind}" for n in ("guard", "status", "why") for kind in ("html", "txt")]
            + ["data/captures.toml", "static/img/now.webp", "static/img/now-phone.webp"]
        ))
        self.assertEqual((self.captures.parent / "data/captures.toml").read_text().count("\ncaption = "), 5)
        demo = re.search(r"demo folder (\S+)", result.stdout)[1]
        environment = dict(
            line.split("=", 1) for line in (self.log / "environment").read_text().splitlines()
        )
        for name in ("HOME", "XDG_CONFIG_HOME", "XDG_STATE_HOME", "XDG_RUNTIME_DIR", "TMPDIR",
                     "AIRSPACE_STATE_DIR", "AIRSPACE_SOCKET", "AIRSPACE_CONFIG"):
            self.assertTrue(environment[name].startswith(f"{demo}/"), f"{name}={environment[name]}")
        self.assert_nothing_left_running()

    @unittest.skipIf(port_is_taken(), f"port {PORT} is in use")
    def test_private_text_stops_the_run_and_keeps_the_previous_files(self):
        previous = self.captures.parent / "data" / "captures.toml"
        previous.parent.mkdir()
        previous.write_text("previous")
        cases = [
            ("planted", REAL_USER, "status"),
            ("planted", "realbox", "status"),
            ("page", str(self.root / "realhome"), "now"),
        ]
        for where, value, named in cases:
            with self.subTest(value=value):
                for name in ("planted", "page", "cancelled"):
                    (self.log / name).unlink(missing_ok=True)
                (self.log / where).write_text(value)
                result = self.capture()
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertIn(f"capture: private text in {named}\n", result.stderr)
                self.assertEqual((self.outputs(), previous.read_text()), (["data/captures.toml"], "previous"))
                self.assert_nothing_left_running()

    @unittest.skipIf(port_is_taken(), f"port {PORT} is in use")
    def test_daemon_that_is_not_the_demo_one_is_refused(self):
        (self.log / "host").write_text("another-host")
        result = self.capture()
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("capture: the demo daemon is not isolated\n", result.stderr)
        self.assertFalse((self.log / "cancelled").exists())
        self.assert_nothing_left_running()

    def test_refusals_start_nothing(self):
        def assert_refused(message, **environment):
            result = self.capture(**environment)
            self.assertEqual((result.returncode, result.stderr), (2, f"capture: {message}\n"))
            self.assertFalse((self.log / "pids").exists())

        with self.subTest("inside a job"):
            assert_refused("AIRSPACE_JOB_ID is set; run this outside an airspace job", AIRSPACE_JOB_ID="j1")
        with self.subTest("port taken"):
            with socket.socket() as holder:
                if not port_is_taken():
                    holder.bind(("127.0.0.1", PORT))
                    holder.listen()
                assert_refused(f"port {PORT} on 127.0.0.1 is taken")
        for name in ("airspaced", "aspc"):
            with self.subTest(missing=name):
                (self.bin / name).unlink()
                assert_refused(f"missing binary {name} in {self.bin}")


if __name__ == "__main__":
    unittest.main()
