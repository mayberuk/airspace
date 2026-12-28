"""stage.py, run as a child process against a small tree."""

import json
import pathlib
import re
import subprocess
import sys
import tempfile
import unittest

STAGE = pathlib.Path(__file__).resolve().parents[1] / "tools" / "stage.py"
CLI = pathlib.Path(__file__).resolve().parents[2] / "crates" / "aspc" / "src" / "cli.rs"
BASE = "https://example.test/site/"
REPO = "https://forge.test/me/proj"


def page(identifier, path, source, group="use"):
    return (
        f'[[page]]\nid = "{identifier}"\npath = "{path}"\nsource = "{source}"\n'
        f'group = "{group}"\nnav = "{identifier}"\ntitle = "Title of {identifier}"\n'
        f'description = "About {identifier}"\n'
    )


MANIFEST = "".join(
    [
        page("home", "/", "data/home.toml", "home"),
        page("start", "/start/", "content/start.md", "start"),
        page("gates", "/gates/", "content/gates.md"),
        page("reference", "/reference/", "content/reference.md", "reference"),
        page("contract", "/reference/contract/", "repo:docs/contract.md", "reference"),
        page("machine", "/reference/machine/", "repo:docs/machine.md", "reference"),
    ]
)

FILES = {
    "site/zola.toml": f'base_url = "{BASE}"\n[extra]\nrepo = "{REPO}"\n',
    "site/manifest.toml": MANIFEST,
    "site/data/commands.toml": (
        '[[command]]\nid = "status"\nrun = "aspc status"\nverb = "status"\nstatus = "available"\n'
        '[[command]]\nid = "install"\nrun = "curl {base_url}install.sh"\nstatus = "available"\n'
    ),
    "site/data/captures.toml": (
        '[[capture]]\nid = "queue"\nkind = "terminal"\nfile = "captures/queue"\n'
        'caption = "The queue"\nalt = "Two waiting jobs"\n'
        '[[capture]]\nid = "now"\nkind = "image"\ncaption = "The Now page"\n'
        'alt = "Dashboard with one running job"\nwidth = 800\nheight = 500\n'
    ),
    "site/data/captures/queue.html": '<span class="t-run">one</span>\n\ntwo {{ kept }}\n',
    "site/data/captures/queue.txt": "one\n\ntwo {{ kept }}\n",
    "site/static/img/now.webp": "image",
    "site/data/home.toml": (
        '[hero]\ntitle = "Hero"\nlede = "See [gates](page:gates#serial-lane)."\n'
        'action = "[Get started](page:start)"\n'
        '[[section]]\nid = "one"\ntitle = "Section"\nbody = "Run @cmd(status) first."\n'
        'commands = ["install"]\ncaptures = ["queue"]\n'
        '[[section.item]]\ntitle = "Item"\nbody = "Body"\nlink = "page:start"\n'
        '[[faq]]\nquestion = "Why?"\nanswer = "@cmd(status)"\n'
    ),
    "site/content/start.md": (
        "Start with @cmd(status) now.\n\n@cmd(install)\n\n@capture(queue)\n\n@shot(now)\n\n"
        "Read [the serial lane](page:gates#serial-lane).\n\n"
        "```text\n@cmd(nope) [x](page:nope)\n```\n\nWrite `[x](page:nope)` to link.\n"
    ),
    "site/content/gates.md": "Gates.\n",
    "site/content/reference.md": "Reference.\n",
    "docs/contract.md": (
        "# Contract\n\nLiteral `{{` and `}}`, @cmd(nope) and aspc status stay.\n\n"
        "## Names, paths and environment\n\n## Exit `codes`\n\n## Exit codes\n\n"
        "## Contract\n\n"
        "[machine](machine.md#defaults), [lint](../crates/lint.rs), [same](#exit-codes),\n"
        "[issue](https://forge.test/issues/7), [root](/DESIGN.md), [ref].\n\n"
        "[ref]: ../README.md\n\n"
        "```sh\n# Not a heading\n[machine](machine.md)\n```\n"
    ),
    "docs/machine.md": "# Machine config\n\n## Defaults\n\nSee [contract](contract.md).\n",
    "site/templates/index.html": "x",
    "crates/airspace-web/assets/fonts/inter-latin.woff2": "font",
    "crates/airspace-web/assets/fonts/jetbrains-mono-latin.woff2": "font",
    "crates/airspace-web/assets/fonts/OFL-Inter.txt": "licence",
    "packaging/icons/airspace-32.png": "png",
    "packaging/icons/airspace-32.svg": "svg",
    "packaging/icons/airspace-32-light.svg": "svg",
    "packaging/icons/render.sh": "not an icon",
}


class StageCase(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.repo = pathlib.Path(temporary.name).resolve() / "repo"
        self.out = self.repo.parent / "stage"
        for name, text in FILES.items():
            self.put(name, text)

    def put(self, name, text):
        path = self.repo / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")

    def stage(self):
        return subprocess.run(
            [
                sys.executable, "-B", str(STAGE),
                "--site", str(self.repo / "site"), "--repo", str(self.repo),
                "--out", str(self.out), "--base-url", BASE,
            ],
            capture_output=True,
            text=True,
            timeout=30,
        )

    def staged(self):
        result = self.stage()
        self.assertEqual((result.returncode, result.stderr), (0, ""))

    def read(self, name):
        return (self.out / name).read_text(encoding="utf-8")


class Tokens(StageCase):
    def setUp(self):
        super().setUp()
        self.staged()

    def test_page(self):
        text = self.read("content/start.md")
        self.assertIn("Start with `aspc status` now.\n", text)
        self.assertIn(f"\n```sh\ncurl {BASE}install.sh\n```\n", text)
        self.assertIn(
            '<figure class="capture capture-terminal" data-capture="queue" '
            'aria-label="Two waiting jobs">\n'
            '<pre tabindex="0"><code><span class="t-run">one</span>&#10;&#10;two {{ kept }}'
            "</code></pre>\n<figcaption>The queue</figcaption>\n</figure>\n\n",
            text,
        )
        self.assertIn(
            f'<img src="{BASE}img/now.webp" alt="Dashboard with one running job" '
            'width="800" height="500" loading="lazy">\n<figcaption>The Now page</figcaption>',
            text,
        )
        self.assertIn(f"[the serial lane]({BASE}gates/#serial-lane)", text)
        self.assertIn("```text\n@cmd(nope) [x](page:nope)\n```", text)
        self.assertIn("`[x](page:nope)`", text)

    def test_markdown_copy(self):
        text = self.read("copies/start/index.md")
        self.assertTrue(text.startswith("# Title of start\n\n> About start\n\nStart with "))
        self.assertIn("Start with `aspc status` now.\n", text)
        self.assertIn(f"\n```sh\ncurl {BASE}install.sh\n```\n", text)
        self.assertIn("The queue\n\n```text\none\n\ntwo {{ kept }}\n```", text)
        self.assertIn(f"![Dashboard with one running job]({BASE}img/now.webp)\n\nThe Now page", text)
        self.assertIn(f"[the serial lane]({BASE}gates/index.md#serial-lane)", text)

    def test_home(self):
        home = json.loads(self.read("data/home.json"))
        section = home["sections"][0]
        self.assertEqual(home["hero"]["action"], f"[Get started]({BASE}start/)")
        self.assertEqual(home["hero"]["lede"], f"See [gates]({BASE}gates/#serial-lane).")
        self.assertEqual(section["body"], "Run `aspc status` first.")
        self.assertEqual(section["commands"], [f"curl {BASE}install.sh"])
        self.assertEqual(section["items"][0]["link"], f"{BASE}start/")
        self.assertIn(
            '<details class="capture capture-terminal" data-capture="queue">\n'
            '<summary>Full terminal output</summary>\n'
            '<pre tabindex="0" role="group" aria-label="Terminal output">',
            section["captures"][0],
        )
        self.assertEqual(home["faq"][0]["answer"], "```sh\naspc status\n```")
        copy = self.read("copies/index.md")
        for expected in (
            "# Title of home\n\n> About home\n\n## Hero\n\n",
            f"See [gates]({BASE}gates/index.md#serial-lane).",
            f"[Get started]({BASE}start/index.md)",
            "## Section\n\nRun `aspc status` first.",
            f"### [Item]({BASE}start/index.md)\n\nBody",
            f"```sh\ncurl {BASE}install.sh\n```",
            "The queue\n\n```text\none\n",
            "### Why?\n\n```sh\naspc status\n```",
        ):
            self.assertIn(expected, copy)

    def test_layout_and_front_matter(self):
        self.assertEqual(
            sorted(
                str(p.relative_to(self.out / "content"))
                for p in (self.out / "content").rglob("*.md")
            ),
            [
                "_index.md", "gates.md", "reference/_index.md", "reference/contract.md",
                "reference/machine.md", "start.md",
            ],
        )
        front = self.read("content/reference/contract.md").split("+++\n")[1]
        self.assertIn('id = "contract"\ngroup = "reference"\nnav = "contract"\n', front)
        self.assertIn(f'source_url = "{REPO}/blob/main/docs/contract.md"', front)
        self.assertEqual(
            sorted(p.name for p in (self.out / "static" / "icons").iterdir()),
            ["airspace-32-light.svg", "airspace-32.png", "airspace-32.svg"],
        )
        self.assertTrue((self.out / "static" / "fonts" / "OFL-Inter.txt").is_file())


class Availability(StageCase):
    def plan_install(self):
        data = FILES["site/data/commands.toml"].removesuffix('status = "available"\n')
        self.put("site/data/commands.toml", data + 'status = "planned"\n')

    def test_planned_text_uses_fallback_and_returns_when_available(self):
        self.put(
            "site/content/gates.md",
            "@if-available(status install)\n\n@cmd(install)\n\n"
            "@if-available(status)\n\nCheck with @cmd(status).\n\n@endif\n\n"
            "@else\n\nBuild from source.\n\n@endif\n",
        )
        self.put("site/content/start.md", "@cmd(status)\n")
        self.put("site/data/home.toml", FILES["site/data/home.toml"].replace('["install"]', '[]'))
        self.plan_install()
        for available in (False, True):
            if available:
                self.put("site/data/commands.toml", FILES["site/data/commands.toml"])
            self.staged()
            for path in ("content/gates.md", "copies/gates/index.md"):
                result = self.read(path)
                self.assertEqual(f"curl {BASE}install.sh" in result, available)
                self.assertEqual("Check with `aspc status`." in result, available)
                self.assertEqual("Build from source." in result, not available)

    def test_unguarded_planned_command_fails_in_prose_blocks_and_home_data(self):
        self.plan_install()
        self.put("site/content/gates.md", "Try @cmd(install).\n")
        result = self.stage()
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stderr.splitlines(), [
            "site: site/data/home.toml:9: command 'install' is unavailable here",
            "site: site/content/start.md:3: command 'install' is unavailable here",
            "site: site/content/gates.md:1: command 'install' is unavailable here",
        ])


class Words(StageCase):
    """`[words]` is checked against the shape the templates read, using the real page's words."""

    def home(self, old="", new=""):
        real = (STAGE.parents[1] / "data" / "home.toml").read_text(encoding="utf-8")
        words = real[real.index("[words.nav]"):]
        self.assertIn(old, words)
        self.put("site/data/home.toml", FILES["site/data/home.toml"] + words.replace(old, new, 1))

    def test_words_reach_the_template_and_stay_out_of_the_copy(self):
        self.home()
        self.staged()
        words = json.loads(self.read("data/home.json"))["words"]
        self.assertEqual(words["nav"]["links"][0], {"label": "Install", "url": f"{BASE}get-started/"})
        self.assertIn(f"Read {BASE}llms.txt,", words["prompts"]["machine"]["text"])
        self.assertNotIn("Or let your agent do it.", self.read("copies/index.md"))

    def test_an_unknown_misspelled_missing_or_mistyped_key_fails(self):
        cases = [
            ('github = "GitHub"', 'github = "GitHub"\nextra = "x"', ["unknown key 'words.nav.extra'"]),
            ('agent_lead =', 'agent_led =',
             ["unknown key 'words.hero.agent_led'", "missing key 'words.hero.agent_lead'"]),
            ("[words.sim]", "[words.simm]",
             ["unknown key 'words.simm'", "missing key 'words.sim'"]),
            ('{ job = "checkout",', '{ jbo = "checkout",',
             ["unknown key 'words.board.row.jbo'", "missing key 'words.board.row.job'"]),
            ("cores = 7", 'cores = "7"', ["'words.presets.preset.cores' must be a int"]),
        ]
        for old, new, problems in cases:
            with self.subTest(new):
                self.home(old, new)
                result = self.stage()
                self.assertEqual(result.returncode, 1)
                found = [line.split(": ", 2)[2] for line in result.stderr.splitlines()]
                self.assertEqual(found, problems)


class RepositoryDocuments(StageCase):
    def setUp(self):
        super().setUp()
        self.staged()

    def test_page(self):
        body = self.read("content/reference/contract.md").split("+++\n", 2)[2]
        self.assertEqual([line for line in body.splitlines() if line.startswith("# C")], [])
        self.assertIn("Literal `{{` and `}}`, @cmd(nope) and aspc status stay.", body)
        self.assertIn("## Names, paths and environment {#names-paths-and-environment}", body)
        self.assertIn("## Exit `codes` {#exit-codes}", body)
        self.assertIn("## Exit codes {#exit-codes-1}", body)
        self.assertIn("## Contract {#contract-1}", body)
        self.assertIn(f"[machine]({BASE}reference/machine/#defaults)", body)
        self.assertIn(f"[lint]({REPO}/blob/main/crates/lint.rs)", body)
        self.assertIn("[same](#exit-codes)", body)
        self.assertIn("[issue](https://forge.test/issues/7)", body)
        self.assertIn(f"[root]({REPO}/blob/main/DESIGN.md)", body)
        self.assertIn(f"\n[ref]: {REPO}/blob/main/README.md\n", body)
        self.assertIn("```sh\n# Not a heading\n[machine](machine.md)\n```", body)

    def test_markdown_copy(self):
        text = self.read("copies/reference/contract/index.md")
        self.assertIn(f"[machine]({BASE}reference/machine/index.md#defaults)", text)
        self.assertIn("## Exit codes\n", text)
        self.assertNotIn("{#", text)


class Errors(StageCase):
    def assert_errors(self, *expected):
        result = self.stage()
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stderr.splitlines(), list(expected))

    def test_each_page_text_error_is_reported_with_its_line(self):
        cases = {
            "@cmd(nope)": "unknown command 'nope'",
            "Run @cmd(nope) now.": "unknown command 'nope'",
            "A paragraph\nwith @cmd(nope) on its second line.": "unknown command 'nope'",
            "A paragraph\nwith [x](page:nope) on its second line.": "unknown page 'nope'",
            "@capture(nope)": "unknown capture 'nope'",
            "See @shot(nope) here.": "unknown capture 'nope'",
            "See @capture(queue) here.": "@capture(queue) must be alone on its line",
            "@shot(queue)": "@shot(queue) needs a capture of kind 'image'",
            "[x](page:nope)": "unknown page 'nope'",
            "Run `aspc run -- make`.": "'aspc run' is spelled out; write it as @cmd(id)",
            "Run aspc --json status.": "'aspc --json status' is spelled out; write it as @cmd(id)",
            "Run aspc --socket /tmp/s queue.": (
                "'aspc --socket /tmp/s queue' is spelled out; write it as @cmd(id)"
            ),
            "```sh\naspc why 3\n```": "'aspc why' is spelled out; write it as @cmd(id)",
        }
        for text, problem in cases.items():
            with self.subTest(text):
                self.put("site/content/gates.md", f"First.\n\n{text}\n")
                line = 4 if text.startswith(("```", "A paragraph")) else 3
                self.assert_errors(f"site: site/content/gates.md:{line}: {problem}")

    def test_every_aspc_subcommand_counts_as_spelled_out(self):
        body = re.search(r"pub enum Command \{\n(.*?)\n\}", CLI.read_text(), re.DOTALL)[1]
        names = [
            re.sub(r"(?<!^)(?=[A-Z])", "-", variant).lower()
            for variant in re.findall(r"^    ([A-Z]\w*)", body, re.MULTILINE)
        ]
        self.assertGreater(len(names), 20)
        self.put("site/content/gates.md", "".join(f"Run aspc {name}.\n\n" for name in names))
        self.assert_errors(*(
            f"site: site/content/gates.md:{2 * index + 1}: "
            f"'aspc {name}' is spelled out; write it as @cmd(id)"
            for index, name in enumerate(names)
        ))

    def test_prose_naming_the_program_is_not_a_command(self):
        self.put("site/content/gates.md", "`aspc` is the client; aspc running locally is fine.\n")
        self.staged()

    def test_two_errors_in_one_run(self):
        self.put("site/content/start.md", "@cmd(one)\n")
        self.put("site/content/gates.md", "Text.\n@cmd(two)\n")
        self.assert_errors(
            "site: site/content/start.md:1: unknown command 'one'",
            "site: site/content/gates.md:2: unknown command 'two'",
        )

    def test_home_errors_name_the_line(self):
        home = FILES["site/data/home.toml"]
        cases = [
            ('action = "[Get started](page:start)"', 'action = "[Get started](page:nope)"', 4, "unknown page 'nope'"),
            ('commands = ["install"]', 'commands = ["nope"]', 9, "unknown command 'nope'"),
            ('captures = ["queue"]', 'captures = ["nope"]', 10, "unknown capture 'nope'"),
            ('link = "page:start"', 'link = "page:nope"', 14, "unknown page 'nope'"),
            (
                'title = "Hero"', 'title = "aspc top"', 2,
                "'aspc top' is spelled out; write it as @cmd(id)",
            ),
            # Each of these also appears, as part of a longer text, on an earlier line.
            ('commands = ["install"]', 'commands = ["stat"]', 9, "unknown command 'stat'"),
            ('action = "[Get started](page:start)"', 'action = "[m](page:gat)"', 4, "unknown page 'gat'"),
            ('commands = ["install"]', '#was ["nope"]\ncommands = ["nope"]', 10, "unknown command 'nope'"),
        ]
        for old, new, line, problem in cases:
            with self.subTest(new):
                self.put("site/data/home.toml", home.replace(old, new))
                self.assert_errors(f"site: site/data/home.toml:{line}: {problem}")

    def test_an_unknown_command_that_is_also_a_section_id_names_its_own_line(self):
        home = FILES["site/data/home.toml"].replace('id = "one"', 'id = "nope"')
        self.put("site/data/home.toml", home.replace('commands = ["install"]', 'commands = [\n  "nope",\n]'))
        self.assert_errors("site: site/data/home.toml:10: unknown command 'nope'")

    def test_the_same_home_error_twice_is_reported_twice(self):
        home = FILES["site/data/home.toml"].replace('"[Get started](page:start)"', '"@cmd(nope)"')
        self.put("site/data/home.toml", home.replace('"Hero"', '"@cmd(nope)"'))
        self.assert_errors(
            "site: site/data/home.toml:2: unknown command 'nope'",
            "site: site/data/home.toml:4: unknown command 'nope'",
        )

    def test_data_file_errors(self):
        commands = FILES["site/data/commands.toml"]
        cases = [
            (commands + '[[command]]\nid = "status"\n', 11, "duplicate command id 'status'"),
            (commands + '[[command]]\nrun = "x"\n', 10, "command without id"),
        ]
        for text, line, problem in cases:
            with self.subTest(problem):
                self.put("site/data/commands.toml", text)
                self.assert_errors(f"site: site/data/commands.toml:{line}: {problem}")

    def test_unreadable_toml_is_reported_alone(self):
        self.put("site/data/home.toml", "[hero]\ntitle = \n")
        result = self.stage()
        self.assertEqual(result.returncode, 1)
        (line,) = result.stderr.splitlines()
        self.assertTrue(line.startswith("site: site/data/home.toml:2: Invalid value"), line)

    def test_manifest_errors(self):
        last = len(MANIFEST.splitlines())
        cases = [
            (page("gates", "/other/", "content/gates.md"), 2, "duplicate page id 'gates'"),
            (page("other", "/gates/", "content/gates.md"), 3, "duplicate page path '/gates/'"),
            (
                page("other", "/other/", "content/none.md"), 4,
                "page 'other' has no source file: content/none.md",
            ),
            (
                page("other", "/other/", "repo:docs/none.md"), 4,
                "page 'other' has no source file: repo:docs/none.md",
            ),
        ]
        cases += [
            (
                page("other", "/other/", "content/gates.md").replace('nav = "other"\n', ""), 2,
                "page is missing nav",
            ),
            (
                page("other", "Other", "content/gates.md"), 3,
                "page path 'Other' must look like /name/",
            ),
            (
                page("other", "/other/", "content/gates.md", "misc"), 5,
                "unknown group 'misc'",
            ),
        ]
        for extra, offset, problem in cases:
            with self.subTest(problem):
                self.put("site/manifest.toml", MANIFEST + extra)
                self.assert_errors(f"site: site/manifest.toml:{last + offset}: {problem}")

    def test_missing_source_files_are_named(self):
        cases = {
            "packaging/icons/airspace-32.svg": "packaging/icons/airspace-32.svg",
            "crates/airspace-web/assets/fonts/inter-latin.woff2": (
                "crates/airspace-web/assets/fonts/inter-latin.woff2"
            ),
        }
        for name, shown in cases.items():
            with self.subTest(name):
                (self.repo / name).unlink()
                self.assert_errors(f"site: {shown}: missing source file")
                self.put(name, "back")

    def test_image_capture_needs_its_size(self):
        captures = FILES["site/data/captures.toml"].replace("height = 500\n", "")
        self.put("site/data/captures.toml", captures)
        self.assert_errors(
            "site: site/content/start.md:7: capture 'now' needs a width and a height"
        )

    def test_missing_capture_file_is_named(self):
        (self.repo / "site/data/captures/queue.txt").unlink()
        self.put("site/data/home.toml", FILES["site/data/home.toml"].replace('["queue"]', "[]"))
        self.assert_errors(
            "site: site/content/start.md:5: missing capture file site/data/captures/queue.txt"
        )


if __name__ == "__main__":
    unittest.main()
