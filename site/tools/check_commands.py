import re
import shlex
import shutil
import subprocess
import sys
import tomllib
from pathlib import Path

DATA = Path(__file__).resolve().parents[1] / "data" / "commands.toml"
USAGE = "usage: check-commands.sh ASPC [--released]"
STATUSES = ("available", "planned")
HELP_TIMEOUT_SECONDS = 10


def aspc_words(run):
    """The words of the first `aspc` invocation in `run`, or None when there is none."""
    lexer = shlex.shlex(run, posix=True, punctuation_chars=True)
    lexer.whitespace_split = True
    words = list(lexer)
    for start, word in enumerate(words):
        if word == "aspc" or word.endswith("/aspc"):
            break
    else:
        return None
    invocation = []
    for word in words[start:]:
        if word == "--" or set(word) <= set(lexer.punctuation_chars):
            break
        invocation.append(word)
    return invocation


def help_problems(aspc, entry):
    try:
        words = aspc_words(entry["run"])
    except ValueError as error:
        return [f"cannot read run: {error}"]
    verb = entry.get("verb", "")
    if not verb:
        return [] if words is None else ["runs aspc but has no verb"]
    path = verb.split()
    # A "--" or an option here could turn the appended --help into an argument of a real job.
    if any(word.startswith("-") for word in path):
        return [f"verb {verb!r} must hold subcommand names only"]
    try:
        result = subprocess.run(
            [aspc, *path, "--help"],
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            errors="replace",
            timeout=HELP_TIMEOUT_SECONDS,
        )
    except subprocess.TimeoutExpired:
        return [f"`aspc {verb} --help` took longer than {HELP_TIMEOUT_SECONDS} seconds"]
    except OSError as error:
        return [f"`aspc {verb} --help` did not start: {error}"]
    if result.returncode != 0:
        return [f"`aspc {verb} --help` exited {result.returncode}"]
    help_text = result.stdout + result.stderr
    flags = dict.fromkeys(
        word.split("=", 1)[0] for word in words or [] if word.startswith("--")
    )
    return [
        f"`aspc {verb} --help` does not list {flag}"
        for flag in flags
        if not re.search(rf"(?<![\w-]){re.escape(flag)}(?![\w-])", help_text)
    ]


def main(arguments):
    released = "--released" in arguments
    paths = [argument for argument in arguments if argument != "--released"]
    if len(paths) != 1 or paths[0].startswith("-"):
        print(USAGE, file=sys.stderr)
        return 2
    aspc = shutil.which(paths[0])
    if aspc is None:
        print(f"commands: no aspc binary at {paths[0]}", file=sys.stderr)
        return 2
    try:
        entries = tomllib.loads(DATA.read_text(encoding="utf-8")).get("command", [])
    except (OSError, ValueError) as error:
        print(f"commands: cannot read {DATA}: {error}", file=sys.stderr)
        return 2
    if not entries:
        print(f"commands: {DATA} lists no command", file=sys.stderr)
        return 1

    seen = set()
    failed = False
    checked = skipped = 0
    for number, entry in enumerate(entries, 1):
        name = entry.get("id") or f"entry {number}"
        status = entry.get("status")
        problems = []
        if not entry.get("id"):
            problems.append("has no id")
        elif name in seen:
            problems.append("repeated id")
        seen.add(name)
        if status not in STATUSES:
            problems.append(f"unknown status {status!r}")
        if not entry.get("run"):
            problems.append("has no run")
        elif status == "planned" and not released:
            print(f"commands: {name}: planned, skipped")
            skipped += 1
        else:
            problems += help_problems(aspc, entry)
            checked += 1
        for problem in problems:
            print(f"commands: {name}: {problem}", file=sys.stderr)
            failed = True
    if failed:
        return 1
    print(f"commands: {checked} checked, {skipped} skipped")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
