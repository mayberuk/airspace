"""build.sh and zola.sh, run as child processes.

`WholeSite` builds the real tree with the pinned Zola, so its first run downloads it.
"""

import html
import html.parser
import json
import os
import pathlib
import re
import shutil
import subprocess
import sys
import tempfile
import tomllib
import unittest

REPO = pathlib.Path(__file__).resolve().parents[2]
BUILD = REPO / "site" / "build.sh"
ZOLA = REPO / "site" / "tools" / "zola.sh"
BASE = "https://preview.test/airspace/"
sys.path.insert(0, str(REPO / "site" / "tools"))
from check_site import Page, normalise

# The approved page's title and headings.
HEADINGS = (
    "The test scheduler for agentic devs.",
    "“Only use two workers.”",
    "Tell it once what your tests need.",
    "Is it stuck, or just waiting?",
    "Get your machine back when you want it.",
    "Your test run asked for eight cores. It’s using one.",
    "You won’t notice it running.",
    "Go ahead, start another agent.",
)
OVERRIDES = ("ZOLA", "AIRSPACE_SITE_URL", "AIRSPACE_SITE_CACHE", "AIRSPACE_SITE_ZOLA_URL")


def run(*command, env=None, path_first=None):
    environment = {k: v for k, v in os.environ.items() if k not in OVERRIDES}
    environment.update(env or {})
    if path_first:
        environment["PATH"] = f"{path_first}{os.pathsep}{environment['PATH']}"
    return subprocess.run(
        ["sh", *map(str, command)], capture_output=True, text=True, env=environment, timeout=120
    )


def home_data():
    return tomllib.loads((REPO / "site/data/home.toml").read_text(encoding="utf-8"))


def site_copy(case):
    """A copy of everything the build reads, and the environment to build it with."""
    repo = temporary(case) / "repo"
    for part in ("site", "docs", "crates/airspace-web/assets/fonts", "packaging/icons"):
        shutil.copytree(REPO / part, repo / part, ignore=shutil.ignore_patterns("node_modules"))
    env = {
        "AIRSPACE_SITE_URL": BASE.rstrip("/"),
        "AIRSPACE_SITE_CACHE": os.environ.get("AIRSPACE_SITE_CACHE", str(REPO / "target/site-cache")),
    }
    if "ZOLA" in os.environ:
        env["ZOLA"] = os.environ["ZOLA"]
    return repo, env


def temporary(case):
    folder = tempfile.TemporaryDirectory()
    case.addCleanup(folder.cleanup)
    return pathlib.Path(folder.name).resolve()


def script(path, body):
    path.write_text(f"#!/bin/sh\n{body}\n")
    path.chmod(0o755)
    return path


class Refusals(unittest.TestCase):
    def test_usage(self):
        result = run(BUILD)
        self.assertEqual(
            (result.returncode, result.stderr), (2, "usage: sh site/build.sh OUT_DIR\n")
        )

    def test_foreign_folder_is_left_alone(self):
        out = temporary(self)
        (out / "keep.txt").write_text("mine")
        result = run(BUILD, out)
        self.assertEqual(
            (result.returncode, result.stderr),
            (2, f"site: OUT_DIR is not empty and was not built by this script: {out}\n"),
        )
        self.assertEqual([p.name for p in out.iterdir()], ["keep.txt"])
        self.assertEqual((out / "keep.txt").read_text(), "mine")

    def test_folder_holding_only_hidden_entries_is_left_alone(self):
        out = temporary(self)
        (out / ".env").write_text("mine")
        result = run(BUILD, out)
        self.assertEqual(result.returncode, 2)
        self.assertEqual((out / ".env").read_text(), "mine")

    def test_failed_build_can_be_run_again(self):
        folder = temporary(self)
        for label, status in (("Zola fails", 1), ("the finishing step fails", 0)):
            with self.subTest(label):
                zola = script(
                    folder / f"zola-{status}",
                    '[ "$1" = --version ] && { echo "zola 0.23.6"; exit 0; }\n'
                    'while [ "$1" != --output-dir ]; do shift; done\n'
                    f'mkdir -p "$2" && echo partial >"$2/partial.html"\nexit {status}',
                )
                out = folder / f"out-{status}"
                for attempt in (1, 2):
                    result = run(BUILD, out, env={"ZOLA": str(zola)})
                    self.assertEqual(result.returncode, 1, f"attempt {attempt}: {result.stderr}")

    def test_linked_marker_is_not_written_through(self):
        folder = temporary(self)
        zola = script(
            folder / "zola", '[ "$1" = --version ] && { echo "zola 0.23.6"; exit 0; }\nexit 1'
        )
        (folder / "keep.txt").write_text("mine")
        out = folder / "out"
        out.mkdir()
        (out / ".airspace-site").symlink_to(folder / "keep.txt")
        result = run(BUILD, out, env={"ZOLA": str(zola)})
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertEqual((folder / "keep.txt").read_text(), "mine")
        self.assertFalse((out / ".airspace-site").is_symlink())
        self.assertTrue((out / ".airspace-site").is_file())

    def test_repository_and_its_parents_are_refused(self):
        for out in (REPO, REPO.parent, pathlib.Path("/"), REPO / "site" / ".."):
            with self.subTest(out=out):
                result = run(BUILD, out)
                self.assertEqual(
                    (result.returncode, result.stderr),
                    (2, f"site: OUT_DIR is the repository root or above it: {out}\n"),
                )

    def test_a_file_is_refused(self):
        out = temporary(self) / "file"
        out.write_text("mine")
        result = run(BUILD, out)
        self.assertEqual(
            (result.returncode, result.stderr), (2, f"site: OUT_DIR is not a folder: {out}\n")
        )
        self.assertEqual(out.read_text(), "mine")


class PinnedZola(unittest.TestCase):
    def test_wrong_digest_keeps_nothing(self):
        folder = temporary(self)
        archive = folder / "bad.tar.gz"
        archive.write_bytes(b"not zola")
        cache = folder / "cache"
        result = run(
            ZOLA,
            env={
                "AIRSPACE_SITE_CACHE": str(cache),
                "AIRSPACE_SITE_ZOLA_URL": archive.as_uri(),
            },
        )
        machine = os.uname().machine
        self.assertEqual(
            (result.returncode, result.stderr, result.stdout),
            (
                1,
                f"site: checksum mismatch for zola-v0.23.6-{machine}-unknown-linux-gnu.tar.gz\n",
                "",
            ),
        )
        self.assertFalse(cache.exists())

    def test_failed_download_keeps_nothing(self):
        folder = temporary(self)
        url = (folder / "absent.tar.gz").as_uri()
        cache = folder / "cache"
        result = run(
            ZOLA, env={"AIRSPACE_SITE_CACHE": str(cache), "AIRSPACE_SITE_ZOLA_URL": url}
        )
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stderr.splitlines()[-1], f"site: cannot download {url}")
        self.assertFalse(cache.exists())

    def test_other_systems_are_refused(self):
        folder = temporary(self)
        script(folder / "uname", 'case $1 in -s) echo Darwin ;; -m) echo arm64 ;; esac')
        result = run(ZOLA, env={"AIRSPACE_SITE_CACHE": str(folder / "c")}, path_first=folder)
        self.assertEqual(
            (result.returncode, result.stderr),
            (2, "site: no pinned Zola for Darwin arm64; set ZOLA to a 0.23.6 binary\n"),
        )

    def test_local_binary_needs_the_pinned_version(self):
        folder = temporary(self)
        right = script(folder / "right", "echo 'zola 0.23.6'")
        result = run(ZOLA, env={"ZOLA": str(right)})
        self.assertEqual((result.returncode, result.stdout), (0, f"{right}\n"))
        wrong = script(folder / "wrong", "echo 'zola 0.23.60'")
        result = run(ZOLA, env={"ZOLA": str(wrong)})
        self.assertEqual(
            (result.returncode, result.stdout, result.stderr),
            (2, "", f"site: ZOLA is not a 0.23.6 binary: {wrong}\n"),
        )


def build_with_install(case, status):
    """The built home page, with the installer's status in commands.toml set to `status`."""
    repo, env = site_copy(case)
    data = repo / "site/data/commands.toml"
    entries = data.read_text(encoding="utf-8").split("[[command]]\n")
    for number, entry in enumerate(entries):
        if entry.startswith(('id = "install"\n', 'id = "install-')):
            entries[number] = re.sub('status = "[a-z]+"', f'status = "{status}"', entry)
    data.write_text("[[command]]\n".join(entries), encoding="utf-8")
    out = repo.parent / "out"
    result = run(repo / "site/build.sh", out, env=env)
    case.assertEqual(result.returncode, 0, result.stderr)
    return (out / "index.html").read_text(encoding="utf-8")


class HomePage(unittest.TestCase):
    def test_a_released_installer_puts_its_command_in_both_places(self):
        source = build_with_install(self, "available")
        commands = tomllib.loads((REPO / "site/data/commands.toml").read_text(encoding="utf-8"))["command"]
        install = next(c["run"] for c in commands if c["id"] == "install")
        shown = f'data-copy="install"><code>{install.replace("{base_url}", BASE)}</code>'
        self.assertEqual(html.unescape(source).count(shown), 2)
        self.assertNotIn('class="install"', source)

    def test_a_planned_installer_is_a_link_to_the_install_page_in_both_places(self):
        source = build_with_install(self, "planned")
        links = re.findall(rf'<span class="install"><a [^>]*href="{BASE}get-started/"', source)
        self.assertEqual(len(links), 2)
        self.assertNotIn('data-copy="install"', source)

    def test_every_board_text_fits_its_tiles(self):
        # page.js pads each state to 31 tiles on a wide board and 15 on a narrow one.
        for row in home_data()["words"]["board"]["row"]:
            for _, wide, narrow in row["states"]:
                self.assertLessEqual(len(wide), 31, wide)
                self.assertLessEqual(len(narrow), 15, narrow)

    def test_every_command_the_page_spells_is_listed_as_available(self):
        commands = tomllib.loads((REPO / "site/data/commands.toml").read_text(encoding="utf-8"))["command"]
        verbs = {c["verb"] for c in commands if c["status"] == "available" and "verb" in c}
        shown = json.dumps(home_data(), ensure_ascii=False)
        shown += (REPO / "site/static/js/page.js").read_text(encoding="utf-8")
        spelled = [found.strip() for found in re.findall(r"\baspc ((?:[a-z]+ ?)+)", shown)]
        self.assertGreater(len(spelled), 8)
        for words in spelled:
            self.assertTrue(any(words == verb or words.startswith(f"{verb} ") for verb in verbs), words)


def stub_tests(repo, declaration):
    """One file behind each of a declaration's unit patterns, which `aspc check` wants to find."""
    for step in tomllib.loads(declaration)["steps"].values():
        for pattern in step.get("units", []):
            if pattern.startswith("go:"):
                package = repo / pattern.removeprefix("go:").removesuffix("/...") / "a"
                package.mkdir(parents=True)
                (package / "a.go").write_text("package a\n")
                (repo / "go.mod").write_text("module example\n\ngo 1.22\n")
            else:
                unit = repo / pattern.replace("**/", "").replace("*", "a")
                unit.parent.mkdir(parents=True, exist_ok=True)
                unit.write_text("")


class ExampleProjects(unittest.TestCase):
    def test_every_example_airspace_toml_passes_aspc_check(self):
        aspc = os.environ.get("AIRSPACE_ASPC", str(REPO / "target/debug/aspc"))
        self.assertTrue(
            os.access(aspc, os.X_OK),
            f"no aspc at {aspc}: run `cargo build -p aspc`, or set AIRSPACE_ASPC",
        )
        for example in home_data()["words"]["project"]["example"]:
            with self.subTest(example["name"]):
                folder = temporary(self)
                repo = folder / example["name"]
                repo.mkdir()
                (repo / "airspace.toml").write_text(example["file"])
                stub_tests(repo, example["file"])
                subprocess.run(["git", "init", "--quiet", str(repo)], check=True, timeout=30)
                env = {
                    **os.environ,
                    "AIRSPACE_STATE_DIR": str(folder / "state"),
                    "AIRSPACE_SOCKET": str(folder / "socket"),
                    "AIRSPACE_CONFIG": str(folder / "machine.toml"),
                }
                result = subprocess.run(
                    [aspc, "check", "--repo", str(repo)],
                    capture_output=True, text=True, env=env, timeout=60,
                )
                self.assertEqual(result.returncode, 0, result.stderr)


class Links(html.parser.HTMLParser):
    def __init__(self):
        super().__init__()
        self.body_page = None
        self.text = []

    def handle_starttag(self, tag, attrs):
        if tag == "body":
            self.body_page = dict(attrs).get("data-page")

    def handle_data(self, data):
        self.text.append(data)


class Marks(html.parser.HTMLParser):
    """The header's current links."""

    def __init__(self, text):
        super().__init__()
        self.current = []
        self.inside = []
        self.feed(text)

    def handle_starttag(self, tag, attrs):
        values = dict(attrs)
        classes = (values.get("class") or "").split()
        if tag in ("nav", "ul") and "site-nav" in classes:
            self.inside.append("site-nav")
        if tag == "a" and self.inside == ["site-nav"] and values.get("aria-current"):
            self.current.append((values["href"], values["aria-current"]))

    def handle_endtag(self, tag):
        if tag == "nav":
            self.inside = []


class WholeSite(unittest.TestCase):
    """A copy of the real tree, with a line added to a document and a token added to a page."""

    @classmethod
    def setUpClass(cls):
        folder = tempfile.TemporaryDirectory()
        cls.addClassCleanup(folder.cleanup)
        repo = pathlib.Path(folder.name).resolve() / "repo"
        for part in ("site", "docs", "crates/airspace-web/assets/fonts", "packaging/icons"):
            shutil.copytree(
                REPO / part, repo / part, ignore=shutil.ignore_patterns("node_modules")
            )
        with (repo / "docs/contract.md").open("a") as document:
            document.write("\nAdded line {{ units }} {% raw %} {# note #}.\n")
            document.write("\nKept in `/var/lib/airspace-example/nested/settings.toml`.\n")
        with (repo / "site/content/get-started.md").open("a") as source:
            source.write("\n@cmd(run-mem)\n")
        cls.out = repo.parent / "out"
        cls.out.mkdir()
        cls.manifest = tomllib.loads((repo / "site/manifest.toml").read_text())["page"]
        env = {
            "AIRSPACE_SITE_URL": BASE.rstrip("/"),
            "AIRSPACE_SITE_CACHE": os.environ.get(
                "AIRSPACE_SITE_CACHE", str(REPO / "target/site-cache")
            ),
        }
        if "ZOLA" in os.environ:
            env["ZOLA"] = os.environ["ZOLA"]
        cls.results = [run(repo / "site/build.sh", cls.out, env=env) for _ in range(2)]

    def setUp(self):
        for result in self.results:
            self.assertEqual(result.returncode, 0, result.stderr)

    def parse(self, name):
        parser = Links()
        parser.feed((self.out / name).read_text(encoding="utf-8"))
        return parser

    def test_every_manifest_entry_has_a_page_and_a_copy(self):
        for entry in self.manifest:
            with self.subTest(entry["id"]):
                folder = entry["path"].strip("/")
                self.assertEqual(
                    self.parse(pathlib.Path(folder, "index.html")).body_page, entry["id"]
                )
                copy = (self.out / folder / "index.md").read_text()
                self.assertTrue(copy.startswith(f"# {entry['title']}\n\n> "))
        for name in ("sitemap.xml", "404.html", "llms.txt", "llms-full.txt", ".airspace-site"):
            self.assertTrue((self.out / name).is_file(), name)
        self.assertFalse((self.out / "robots.txt").exists())

    def test_document_changes_and_braces_come_through(self):
        line = "Added line {{ units }} {% raw %} {# note #}."
        self.assertIn(line, "".join(self.parse("reference/contract/index.html").text))
        self.assertIn(line, (self.out / "reference/contract/index.md").read_text())

    def test_hyphenated_command_words_are_kept_whole(self):
        checked = set()
        for page in self.out.rglob("index.html"):
            html = page.read_text()
            for code in re.findall(r'<div class="command"><pre[^>]*><code[^>]*>(.*?)</code>', html, re.DOTALL):
                kept = re.findall(r'<span class="whole">([^<]*)</span>', code)
                words = [word for word in re.split(r"[\s/]+", re.sub(r"<[^>]*>", "", code)) if "-" in word]
                self.assertEqual(kept, words, page)
                checked.update(words)
        self.assertLessEqual({"--enable", "--no-ci-fence"}, checked)

    def test_command_reaches_page_and_copy(self):
        command = "aspc run --memory 8GiB -- cargo build"
        self.assertIn(command, "".join(self.parse("get-started/index.html").text))
        self.assertIn(f"```sh\n{command}\n```", (self.out / "get-started/index.md").read_text())

    def test_first_install_uses_source_while_the_release_installer_is_planned(self):
        for suffix in ("html", "md"):
            with self.subTest(suffix):
                if suffix == "html":
                    start = "".join(self.parse("get-started/index.html").text)
                    home = "".join(self.parse("index.html").text)
                else:
                    start = (self.out / "get-started/index.md").read_text()
                    home = (self.out / "index.md").read_text()
                self.assertNotIn("curl -fsSL", start + home)
                self.assertNotIn("aspc setup", start)
                self.assertNotIn("signed-in GitHub CLI", start)
                steps = ("Requirements", "Download the source", "Inspect the scripts",
                         "Verify the source (optional)", "Build and install")
                offsets = [start.index(heading) for heading in steps]
                self.assertEqual(offsets, sorted(offsets))
                self.assertIn("packaging/install.sh --enable", start)

    def test_memory_explanation_reaches_get_started_and_its_markdown_copy(self):
        explanation = (REPO / "site/content/shared/memory-limits.md").read_text()
        paragraphs = explanation.strip().split("\n\n")[:-1]
        rendered = "".join(self.parse("get-started/index.html").text)
        copy = (self.out / "get-started/index.md").read_text()
        self.assertIn("\n\n".join(paragraphs), copy)
        for paragraph in paragraphs:
            self.assertIn(paragraph.replace("`", ""), rendered)
        self.assertIn(f"]({BASE}memory/index.md)", copy)

    def marks(self, name):
        return Marks((self.out / name).read_text(encoding="utf-8"))

    def test_header_marks_the_page_or_the_section_holding_it(self):
        for name, current in (
            ("how-it-works/index.html", [(f"{BASE}how-it-works/", "page")]),
            ("reference/index.html", [(f"{BASE}reference/", "page")]),
            ("reference/contract/index.html", [(f"{BASE}reference/", "true")]),
            ("gates/index.html", []),
            ("index.html", []),
        ):
            with self.subTest(name):
                self.assertEqual(self.marks(name).current, current)

    def test_long_inline_paths_may_break_after_a_slash(self):
        parts = ("/", "var/", "lib/", "airspace-example/", "nested/", "settings.toml")
        self.assertIn(
            "<wbr>".join(f'<span class="whole">{part}</span>' for part in parts),
            (self.out / "reference/contract/index.html").read_text(),
        )

    def home(self):
        return Page((self.out / "index.html").read_text(encoding="utf-8"))

    def test_home_shows_every_section_and_prompt_without_scripts(self):
        home, data = self.home(), home_data()
        self.assertEqual(home.headings, [1, 2, 2, 2, 2, 2, 2, 2])
        for heading in HEADINGS:
            self.assertIn(heading, home.text)
        for section in data["section"]:
            self.assertIn(normalise(re.sub(r"\*\*|<[^>]*>|\\(?=\*)", "", section["body"])), home.text, section["id"])
        for name, prompt in data["words"]["prompts"].items():
            self.assertIn(normalise(prompt["text"].replace("{base_url}", BASE)), home.text, name)
        for example in data["words"]["project"]["example"]:
            self.assertIn(normalise(example["file"]), home.text, example["id"])
        for row in data["words"]["board"]["row"]:
            self.assertIn(row["states"][0][1], home.text)
        source = (self.out / "index.html").read_text(encoding="utf-8")
        self.assertEqual(len(re.findall(r'<svg class="still[ "]', source)), 3)

    def test_every_page_the_header_names_is_also_linked_from_the_footer(self):
        source = (self.out / "index.html").read_text(encoding="utf-8")
        header = re.search(r'<span class="links">(.*?)</span>', source, re.S)[1]
        footer = re.search(r"<footer>(.*?)</footer>", source, re.S)[1]
        named = set(re.findall(r'href="([^"]+)"', header))
        self.assertTrue(named)
        self.assertLessEqual(named, set(re.findall(r'href="([^"]+)"', footer)))

    def test_the_home_scripts_parse_as_one_shared_scope(self):
        # Classic scripts share top-level names, so one declared twice stops the later file.
        joined = temporary(self) / "home.js"
        joined.write_text("".join((self.out / "js" / f"{n}.js").read_text(encoding="utf-8")
                                  for n in ("flight", "page", "scene")), encoding="utf-8")
        result = subprocess.run(["node", "--check", str(joined)], capture_output=True, text=True, timeout=60)
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_the_count_beside_each_still_strip_is_its_pictures_hollow_squares(self):
        source = (self.out / "index.html").read_text(encoding="utf-8")
        said = re.findall(r'<span id="say-(?:two|all)">(\d+) squares left empty\.</span>', source)
        strips = re.findall(r'<svg class="still" .*?</svg>', source, re.S)
        self.assertEqual(len(strips), 2)
        hollow = [re.search(r'fill="none".*? d="([^"]*)"', s, re.S) for s in strips]
        self.assertEqual([int(n) for n in said], [path[1].count("M") for path in hollow])

    def test_the_measured_figures_asterisk_has_its_note_in_the_page_and_the_copy(self):
        for name in ("index.html", "index.md"):
            built = (self.out / name).read_text(encoding="utf-8")
            self.assertIn("* Measured over", built, name)

    def test_without_scripts_no_slider_is_offered(self):
        source = (self.out / "index.html").read_text(encoding="utf-8")
        self.assertNotIn('role="slider"', source)

    def test_home_loads_nothing_from_another_site_and_only_its_own_scripts(self):
        scripts = [url for url, loads in self.home().references if loads and url.endswith(".js")]
        self.assertEqual(scripts, [f"{BASE}js/{name}.js" for name in ("flight", "page", "scene")])
        for url, loads in self.home().references:
            if loads:
                self.assertTrue(url.startswith(BASE), url)

    def test_preview_url_replaces_the_public_one(self):
        self.assertIn(f"<loc>{BASE}</loc>", (self.out / "sitemap.xml").read_text())
        self.assertIn(f"({BASE}index.md)", (self.out / "llms.txt").read_text())

    def test_structured_data(self):
        def data(name):
            text = (self.out / name).read_text()
            return [
                json.loads(part.split("</script>")[0])
                for part in text.split('<script type="application/ld+json">')[1:]
            ]

        (application,) = data("index.html")
        self.assertEqual(application["@type"], "SoftwareApplication")
        self.assertEqual(application["operatingSystem"], "Linux")
        self.assertEqual(application["applicationCategory"], "DeveloperApplication")
        self.assertEqual(application["offers"]["price"], "0")
        (crumbs,) = data("reference/contract/index.html")
        self.assertEqual(
            [(c["position"], c["item"]) for c in crumbs["itemListElement"]],
            [(1, BASE), (2, f"{BASE}reference/"), (3, f"{BASE}reference/contract/")],
        )


if __name__ == "__main__":
    unittest.main()
