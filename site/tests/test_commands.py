import importlib.util
import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest import mock

SITE = Path(__file__).resolve().parents[1]

FAKE_ASPC = """#!/bin/sh
echo "$*" >>"$(dirname "$0")/calls"
case "$*" in
    "run --help") echo "Usage: aspc run [--mem <SIZE>] [--label <NAME>] -- <COMMAND>" ;;
    "serial prove --help") echo "      --runs <N>  how many times" >&2 ;;
    "slow --help") exec sleep 30 ;;
    *) echo "unrecognized subcommand" >&2; exit 2 ;;
esac
"""


def entry(id, run, verb=None, status="available"):
    fields = {"id": id, "run": run, "verb": verb, "status": status}
    return "[[command]]\n" + "".join(f"{key} = '''{value}'''\n" for key, value in fields.items() if value is not None)


class CheckCommandsTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        (self.root / "site/tools").mkdir(parents=True)
        (self.root / "site/data").mkdir()
        for name in ("check-commands.sh", "tools/check_commands.py"):
            shutil.copy(SITE / name, self.root / "site" / name)
        self.aspc = self.root / "aspc"
        self.aspc.write_text(FAKE_ASPC)
        self.aspc.chmod(0o755)

    def run_check(self, *entries, arguments=("./aspc",)):
        (self.root / "site/data/commands.toml").write_text("".join(entries))
        return subprocess.run(
            ["/bin/sh", str(self.root / "site/check-commands.sh"), *arguments],
            cwd=self.root, env=dict(os.environ), capture_output=True, text=True, timeout=60,
        )

    def calls(self):
        log = self.root / "calls"
        return log.read_text().splitlines() if log.exists() else []

    def assert_problems(self, entries, *expected):
        result = self.run_check(*entries)
        self.assertEqual(result.stderr.splitlines(), [f"commands: {line}" for line in expected])
        self.assertEqual(result.returncode, 1 if expected else 0)

    def test_clean_data_asks_only_for_help_and_lists_planned_entries(self):
        result = self.run_check(
            entry("run-mem", "aspc run --mem=8GiB -- cargo build --release", "run"),
            entry("prove", "aspc serial prove --runs 3", "serial prove"),
            entry("later", "aspc later --soon", "later", status="planned"),
            entry("install", "sh install.sh --prefix /opt"),
        )
        self.assertEqual((result.returncode, result.stderr), (0, ""))
        self.assertEqual(result.stdout, "commands: later: planned, skipped\ncommands: 3 checked, 1 skipped\n")
        self.assertEqual(self.calls(), ["run --help", "serial prove --help"])

    def test_only_flags_of_the_aspc_invocation_are_checked(self):
        self.assert_problems([
            entry("wrapped", "env --ignore-environment aspc run --label a -- make --jobs 2", "run"),
            entry("piped", "aspc run --mem 1GiB | grep --count x", "run"),
            entry("chained", "aspc run --mem 1GiB && ls --all", "run"),
            entry("quoted", 'aspc run --label "x --not-a-flag"', "run"),
        ])

    def test_unlisted_flags(self):
        self.assert_problems(
            [
                entry("run-gpu", "aspc run --gpu 1 -- true", "run"),
                entry("prefix", "aspc run --me 1GiB -- true", "run"),
            ],
            "run-gpu: `aspc run --help` does not list --gpu",
            "prefix: `aspc run --help` does not list --me",
        )
        self.assertTrue(all(call.endswith("--help") for call in self.calls()), self.calls())

    def test_bad_entries(self):
        cases = [
            ("repeated id", [entry("a", "aspc run", "run")] * 2, "a: repeated id"),
            ("unknown status", [entry("a", "aspc run", "run", status="soon")], "a: unknown status 'soon'"),
            ("no verb", [entry("a", "aspc status")], "a: runs aspc but has no verb"),
            ("unknown verb", [entry("a", "aspc nope", "nope")], "a: `aspc nope --help` exited 2"),
            ("option in verb", [entry("a", "aspc run -- rm x", "run -- rm x")],
             "a: verb 'run -- rm x' must hold subcommand names only"),
            ("no id", ['[[command]]\nrun = "true"\nstatus = "available"\n'], "entry 1: has no id"),
            ("no run", ['[[command]]\nid = "a"\nstatus = "available"\n'], "a: has no run"),
        ]
        for label, entries, expected in cases:
            with self.subTest(label):
                self.assert_problems(entries, expected)
        self.assertTrue(all(call.endswith("--help") for call in self.calls()), self.calls())

    def test_unreadable_run_data_and_binary(self):
        result = self.run_check(entry("a", 'aspc run "open', "run"))
        self.assertEqual((result.returncode, result.stderr), (1, "commands: a: cannot read run: No closing quotation\n"))
        self.aspc.write_text("#!/no/such/interpreter\n")
        result = self.run_check(entry("a", "aspc run", "run"))
        self.assertEqual(result.returncode, 1)
        self.assertRegex(result.stderr, r"^commands: a: `aspc run --help` did not start: .+\n$")
        result = self.run_check()
        self.assertEqual(result.returncode, 1)
        self.assertRegex(result.stderr, r"^commands: .+commands\.toml lists no command\n$")
        result = self.run_check("[[command]")
        self.assertEqual(result.returncode, 2)
        self.assertRegex(result.stderr, r"^commands: cannot read .+commands\.toml: .+\n$")

    def test_released_checks_planned_entries(self):
        planned = entry("later", "aspc later", "later", status="planned")
        result = self.run_check(planned, arguments=("./aspc", "--released"))
        self.assertEqual((result.returncode, result.stderr), (1, "commands: later: `aspc later --help` exited 2\n"))
        self.assertEqual(self.calls(), ["later --help"])

    def test_help_that_hangs_is_cut_off(self):
        spec = importlib.util.spec_from_file_location("check_commands", SITE / "tools/check_commands.py")
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        self.assertEqual(module.HELP_TIMEOUT_SECONDS, 10)
        with mock.patch.object(module, "HELP_TIMEOUT_SECONDS", 0.2):
            problems = module.help_problems(str(self.aspc), {"run": "aspc slow", "verb": "slow"})
        self.assertEqual(problems, ["`aspc slow --help` took longer than 0.2 seconds"])

    def test_wrong_usage_and_missing_binary(self):
        usage = "usage: check-commands.sh ASPC [--released]\n"
        for arguments, message in (
            ((), usage),
            (("./aspc", "extra"), usage),
            (("--relased",), usage),
            (("./absent",), "commands: no aspc binary at ./absent\n"),
        ):
            with self.subTest(arguments=arguments):
                result = self.run_check(entry("a", "aspc run", "run"), arguments=arguments)
                self.assertEqual((result.returncode, result.stderr), (2, message))
        self.assertEqual(self.calls(), [])


if __name__ == "__main__":
    unittest.main()
