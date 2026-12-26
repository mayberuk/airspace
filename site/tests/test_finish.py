"""finish.py, run as a child process against a staged folder and a built site."""

import json
import pathlib
import subprocess
import sys
import tempfile
import unittest

FINISH = pathlib.Path(__file__).resolve().parents[1] / "tools" / "finish.py"
BASE = "https://example.test/site/"


def page(identifier, path, group):
    return {
        "id": identifier, "path": path, "source": "s", "group": group, "nav": identifier,
        "title": f"T {identifier}", "description": f"D {identifier}",
    }


# Manifest order, with a group that comes back after another one.
PAGES = [
    page("home", "/", "home"),
    page("how", "/how/", "learn"),
    page("gates", "/gates/", "use"),
    page("compare", "/compare/", "learn"),
]


class Finish(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        root = pathlib.Path(temporary.name)
        self.stage, self.out = root / "stage", root / "out"
        for entry in PAGES:
            folder = entry["path"].strip("/")
            (self.stage / "copies" / folder).mkdir(parents=True, exist_ok=True)
            (self.stage / "copies" / folder / "index.md").write_text(f"# {entry['title']}\n")
            (self.out / folder).mkdir(parents=True, exist_ok=True)
            (self.out / folder / "index.html").write_text("<p>page</p>")
        (self.stage / "copies.json").write_text(json.dumps({"base_url": BASE, "pages": PAGES}))

    def finish(self):
        return subprocess.run(
            [sys.executable, "-B", str(FINISH), "--stage", str(self.stage), "--out", str(self.out)],
            capture_output=True,
            text=True,
            timeout=30,
        )

    def test_copies_and_llms_files(self):
        result = self.finish()
        self.assertEqual((result.returncode, result.stderr), (0, ""))
        self.assertEqual((self.out / "gates" / "index.md").read_text(), "# T gates\n")
        self.assertEqual((self.out / "index.md").read_text(), "# T home\n")

        text = (self.out / "llms.txt").read_text()
        head, *groups = text.split("\n## ")
        self.assertTrue(head.startswith("# airspace\n\n> D home\n\n- "))
        self.assertIn("- Linux only.\n", head)
        self.assertEqual(
            [group.strip() for group in groups],
            [
                f"Home\n\n- [T home]({BASE}index.md): D home",
                f"Learn\n\n- [T how]({BASE}how/index.md): D how\n"
                f"- [T compare]({BASE}compare/index.md): D compare",
                f"Use\n\n- [T gates]({BASE}gates/index.md): D gates",
            ],
        )
        self.assertEqual(
            (self.out / "llms-full.txt").read_text(),
            f"{BASE}\n\n# T home\n\n{BASE}how/\n\n# T how\n\n"
            f"{BASE}gates/\n\n# T gates\n\n{BASE}compare/\n\n# T compare\n",
        )

    def test_page_zola_did_not_write_fails(self):
        (self.out / "gates" / "index.html").unlink()
        result = self.finish()
        self.assertEqual(
            (result.returncode, result.stderr), (1, "site: /gates/: Zola wrote no page\n")
        )


if __name__ == "__main__":
    unittest.main()
