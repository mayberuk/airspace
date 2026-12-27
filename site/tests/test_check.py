import hashlib
import json
import os
import shutil
import struct
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SITE = Path(__file__).resolve().parents[1]
LOCK_SHA = hashlib.sha256((SITE / "tools/htmlvalidate/package-lock.json").read_bytes()).hexdigest()
REAL_CACHE = Path(os.environ.get("AIRSPACE_SITE_CACHE") or SITE.parent / "target/site-cache").resolve()
BASE = "https://example.test/airspace/"

TITLES = {"": "Airspace schedules agent builds", "get-started/": "Install airspace and run a job"}
DESCRIPTIONS = {
    "": "Airspace is a Linux scheduler that runs agent builds and tests on measured idle capacity.",
    "get-started/": "Install airspace on a Linux machine, start the two user units and submit a first job.",
}
QUESTION = "Does it need root?"
ANSWER = "No. It runs as <code>airspaced</code> under your user."


def png(width, height):
    return b"\x89PNG\r\n\x1a\n" + struct.pack(">I4sII", 13, b"IHDR", width, height) + bytes(5)


def document(title, description, head, body):
    return f"""<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>{title}</title>
<meta name="description" content="{description}">
<meta property="og:title" content="{title}">
<meta property="og:description" content="{description}">
<meta property="og:image" content="{BASE}social.png">
<meta name="twitter:card" content="summary_large_image">
<link rel="stylesheet" href="/airspace/style.css">
{head}
</head>
<body>
<main>
{body}
</main>
</body>
</html>
"""


def page(path, body, head=""):
    discovery = f"""<meta property="og:url" content="{BASE}{path}">
<link rel="canonical" href="{BASE}{path}">
<link rel="alternate" type="text/markdown" href="{BASE}{path}index.md">
<link rel="describedby" href="{BASE}llms.txt">
{head}"""
    return document(TITLES[path], DESCRIPTIONS[path], discovery, body)


def ld_json(*nodes):
    graph = json.dumps({"@context": "https://schema.org", "@graph": list(nodes)})
    return f'<script type="application/ld+json">{graph}</script>'


APPLICATION = {"@type": "SoftwareApplication", "name": "airspace"}
FAQ = {
    "@type": "FAQPage",
    "mainEntity": [{"@type": "Question", "name": QUESTION, "acceptedAnswer": {"@type": "Answer", "text": ANSWER}}],
}


def site_files():
    home = page(
        "",
        f"""<h1>airspace</h1>
<p><a href="get-started/#install">Install</a> or <a href="#faq">read the questions</a>.</p>
<img src="photo.png" srcset="photo.png 1x, /airspace/photo.png 2x" alt="A terminal" width="10" height="10">
<h2 id="faq">Questions</h2>
<h3>{QUESTION}</h3>
<p>{ANSWER}</p>""",
        ld_json(APPLICATION, FAQ),
    )
    started = page("get-started/", '<h1>Install</h1>\n<h2 id="install">Steps</h2>\n<p><a href="../">Home</a></p>')
    missing = document(
        "Page not found on airspace",
        "There is no page at this address. Go to the home page to find the airspace documentation.",
        "",
        "<h1>Not found</h1>",
    )
    files = {
        "index.html": home,
        "get-started/index.html": started,
        "404.html": missing,
        "style.css": '@font-face { font-family: "a"; src: url("font.woff2"); }\n',
        "sitemap.xml": f"""<?xml version="1.0" encoding="UTF-8"?>
<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
<url><loc>{BASE}</loc></url>
<url><loc>{BASE}get-started/</loc></url>
</urlset>
""",
        "llms.txt": f"# airspace\n\n- [Home]({BASE}index.md)\n- [Install]({BASE}get-started/index.md)\n",
        "llms-full.txt": f"{BASE}\n\n# airspace\n\n{BASE}get-started/\n\n# Install\n",
        "index.md": "# airspace\n",
        "get-started/index.md": "# Install\n",
    }
    files = {name: text.encode() for name, text in files.items()}
    files["photo.png"] = png(10, 10)
    files["social.png"] = png(1200, 630)
    files["font.woff2"] = b"wOF2\0\0font"
    return files


class Sandbox(unittest.TestCase):
    """A copy of the checking scripts beside a synthetic manifest, and a synthetic built site."""

    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        self.site = self.root / "site"
        self.out = self.root / "out"
        shutil.copytree(SITE / "tools/htmlvalidate", self.site / "tools/htmlvalidate",
                        ignore=shutil.ignore_patterns("node_modules"))
        for name in ("check.sh", "tools/check_site.py"):
            shutil.copy(SITE / name, self.site / name)
        (self.site / "zola.toml").write_text(f'base_url = "{BASE}"\n')
        (self.site / "manifest.toml").write_text(
            '[[page]]\nid = "home"\npath = "/"\n[[page]]\nid = "get-started"\npath = "/get-started/"\n'
        )
        for name, data in site_files().items():
            self.write(name, data)

    def write(self, name, data):
        path = self.out / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data.encode() if isinstance(data, str) else data)

    def read(self, name):
        return (self.out / name).read_text()

    def edit(self, name, old, new, count=1):
        text = self.read(name)
        self.assertIn(old, text)
        self.write(name, text.replace(old, new, count))


class CheckSiteTests(Sandbox):
    def run_check(self):
        return subprocess.run(
            [sys.executable, "-B", str(self.site / "tools/check_site.py"), str(self.out)],
            capture_output=True, text=True, timeout=60,
        )

    def assert_problems(self, *expected):
        result = self.run_check()
        self.assertEqual(sorted(result.stderr.splitlines()), sorted(f"check: {line}" for line in expected))
        self.assertEqual(result.returncode, 1 if expected else 0)

    def assert_cases(self, cases):
        """Each case edits one file of a clean site and names every line that must follow."""
        for label, name, old, new, expected in cases:
            with self.subTest(label):
                original = (self.out / name).read_bytes()
                self.edit(name, old, new)
                self.assert_problems(*expected)
                self.write(name, original)

    def test_clean_site_prints_home_size_counting_each_file_once(self):
        result = self.run_check()
        files = site_files()
        size = sum(len(files[name]) for name in ("index.html", "style.css", "font.woff2", "photo.png"))
        self.assertEqual((result.returncode, result.stderr), (0, ""))
        self.assertEqual(result.stdout, f"check: home page loads {size:,} of 300,000 bytes\n")

    def test_preview_build_takes_its_base_from_the_home_canonical_link(self):
        for file in self.out.rglob("*"):
            if file.is_file():
                file.write_bytes(file.read_bytes().replace(BASE.encode(), b"http://127.0.0.1:8000/airspace/"))
        self.assert_problems()

    def test_broken_links(self):
        started = "get-started/index.html"
        nowhere = "#nope"
        self.assert_cases([
            ("missing file", started, 'href="../"', 'href="../gone/"',
             [f"{started}: ../gone/ points to a missing file"]),
            ("missing fragment", "index.html", "#install", "#absent",
             ["index.html: get-started/#absent points to a missing fragment"]),
            ("missing fragment on the page", "index.html", 'href="#faq"', f'href="{nowhere}"',
             [f"index.html: {nowhere} points to a missing fragment"]),
            ("srcset", "index.html", "/airspace/photo.png 2x", "/airspace/big.png 2x",
             ["index.html: /airspace/big.png points to a missing file"]),
            ("stylesheet url", "style.css", "font.woff2", "gone.woff2",
             ["style.css: gone.woff2 points to a missing file"]),
            ("style attribute", started, "<h1>", '<h1 style="background: url(gone.png)">',
             [f"{started}: gone.png points to a missing file"]),
            ("style element", started, "<h1>", "<style>h1 { background: url(gone.png) }</style><h1>",
             [f"{started}: gone.png points to a missing file"]),
            ("outside the prefix", started, 'href="../"', 'href="/other/"',
             [f"{started}: /other/ leaves the site's path prefix /airspace/"]),
        ])

    def test_resources_from_another_host(self):
        away = "https://cdn.test/x"
        head = '<link rel="stylesheet" href="/airspace/style.css">'
        self.assert_cases([
            ("stylesheet", "get-started/index.html", head, f'{head}<link rel="stylesheet" href="{away}.css">',
             [f"get-started/index.html: loads {away}.css from another host"]),
            ("script", "get-started/index.html", "</main>", f'<script src="{away}.js"></script></main>',
             [f"get-started/index.html: loads {away}.js from another host"]),
            ("image", "get-started/index.html", "</main>",
             '<img src="//cdn.test/x.png" alt="" width="1" height="1"></main>',
             ["get-started/index.html: loads //cdn.test/x.png from another host"]),
            ("font", "style.css", 'url("font.woff2")', f'url("font.woff2"), url({away}.woff2)',
             [f"style.css: loads {away}.woff2 from another host"]),
        ])

    def test_headings_language_main_and_images(self):
        name = "get-started/index.html"
        image = '<img src="../photo.png" alt="" width="1" height="1">'
        cases = [
            ("two h1", "<h2", "<h1>Again</h1><h2", ["has 2 h1 headings, not exactly one"]),
            ("no h1", "<h1>Install</h1>", "", ["has 0 h1 headings, not exactly one", "skips a heading level before an h2"]),
            ("skipped level", '<h2 id="install">Steps</h2>', '<h3 id="install">Steps</h3>',
             ["skips a heading level before an h3"]),
            ("no lang", ' lang="en"', "", ["has no lang on the html element"]),
            ("no main", "<main>", "<div>", ["has no main element"]),
        ]
        for attribute, without in (("alt", ' alt=""'), ("width", ' width="1"'), ("height", ' height="1"')):
            cases.append((f"image without {attribute}", "</main>", image.replace(without, "") + "</main>",
                          [f"image ../photo.png has no {attribute}"]))
        self.assert_cases(
            (label, name, old, new, [f"{name}: {line}" for line in lines]) for label, old, new, lines in cases
        )

    def test_title_and_description(self):
        name = "get-started/index.html"
        title = f"<title>{TITLES['get-started/']}</title>"
        description = f'<meta name="description" content="{DESCRIPTIONS["get-started/"]}">'

        def titled(length):
            return f"<title>{'t' * length}</title>"

        def described(length):
            return f'<meta name="description" content="{"d" * length}">'

        cases = [
            ("no title", title, "", ["title is missing"]),
            ("repeated title", title, f"<title>{TITLES['']}</title>", ["title repeats the one on index.html"]),
            ("two titles", title, title * 2, ["has more than one title"]),
            ("title of 9", title, titled(9), ["title is 9 characters, not 10 to 65"]),
            ("title of 10", title, titled(10), []),
            ("title of 65", title, titled(65), []),
            ("title of 66", title, titled(66), ["title is 66 characters, not 10 to 65"]),
            ("no description", description, "", ["description is missing"]),
            ("repeated description", description, description.replace(DESCRIPTIONS["get-started/"], DESCRIPTIONS[""]),
             ["description repeats the one on index.html"]),
            ("description of 69", description, described(69), ["description is 69 characters, not 70 to 160"]),
            ("description of 70", description, described(70), []),
            ("description of 160", description, described(160), []),
            ("description of 161", description, described(161), ["description is 161 characters, not 70 to 160"]),
        ]
        # Pages are read in path order, so the later of the two repeats is reported.
        self.assert_cases(
            (label, name, old, new, [
                f"index.html: {line.replace('index.html', name)}" if "repeats" in line else f"{name}: {line}"
                for line in lines
            ])
            for label, old, new, lines in cases
        )

    def test_canonical_and_social_metadata(self):
        name = "get-started/index.html"
        canonical = f'<link rel="canonical" href="{BASE}get-started/">'
        cases = [
            ("no canonical", canonical, "", [f"canonical link is missing, not {BASE}get-started/"]),
            ("another page's canonical", canonical, f'<link rel="canonical" href="{BASE}">',
             [f"canonical link is {BASE}, not {BASE}get-started/"]),
        ]
        for key in ("og:title", "og:description", "og:url", "og:image", "twitter:card"):
            cases.append((f"no {key}", f'"{key}"', '"unused"', [f"has no {key}"]))
        cases.append(("social image elsewhere", f'content="{BASE}social.png"', 'content="https://cdn.test/s.png"',
                      ["social image https://cdn.test/s.png is not a file on this site"]))
        cases.append(("dead social image", "social.png", "gone.png",
                      [f"{BASE}gone.png points to a missing file"]))
        self.assert_cases(
            (label, name, old, new, [f"{name}: {line}" for line in lines]) for label, old, new, lines in cases
        )

    def test_social_image_must_be_a_1200_by_630_png(self):
        for label, data in (("width", png(1199, 630)), ("height", png(1200, 631)),
                            ("format", b"GIF89a" + png(1200, 630)[6:])):
            with self.subTest(label):
                self.write("social.png", data)
                self.assert_problems(*(
                    f"{name}: social image {BASE}social.png is not a 1200x630 PNG"
                    for name in ("404.html", "get-started/index.html", "index.html")
                ))

    def test_markdown_and_index_links(self):
        name = "get-started/index.html"
        alternate = f'<link rel="alternate" type="text/markdown" href="{BASE}get-started/index.md">'
        described = f'<link rel="describedby" href="{BASE}llms.txt">'
        self.assert_cases([
            ("no alternate", name, alternate, "", [f"{name}: has no alternate Markdown link"]),
            ("dead alternate", name, "get-started/index.md", "get-started/gone.md",
             [f"{name}: {BASE}get-started/gone.md points to a missing file"]),
            ("alternate is the HTML page", name, "get-started/index.md", "get-started/",
             [f"{name}: alternate Markdown link {BASE}get-started/ is not this page's Markdown copy"]),
            ("alternate is another page's copy", name, alternate, alternate.replace("get-started/", ""),
             [f"{name}: alternate Markdown link {BASE}index.md is not this page's Markdown copy"]),
            ("no describedby", name, described, "", [f"{name}: has no describedby link"]),
            ("dead describedby", name, described, described.replace("llms.txt", "gone.txt"),
             [f"{name}: {BASE}gone.txt points to a missing file"]),
        ])

    def test_missing_not_found_page(self):
        (self.out / "404.html").unlink()
        self.assert_problems("404.html: is missing")

    def test_structured_data(self):
        start = self.read("index.html").index('<script type="application/ld+json">')
        end = self.read("index.html").index("</script>", start) + len("</script>")
        block = self.read("index.html")[start:end]
        unasked = json.loads(json.dumps(FAQ))
        unasked["mainEntity"][0]["name"] = "Is it free?"
        unanswered = json.loads(json.dumps(FAQ))
        unanswered["mainEntity"][0]["acceptedAnswer"]["text"] = "Yes, always."
        cases = [
            ("no application", ld_json(FAQ), ["structured data has no SoftwareApplication"]),
            ("question absent", ld_json(APPLICATION, unasked), ["FAQPage question is not on the page: Is it free?"]),
            ("answer absent", ld_json(APPLICATION, unanswered), ["FAQPage answer is not on the page: Yes, always."]),
        ]
        self.assert_cases(
            (label, "index.html", block, new, [f"index.html: {line}" for line in lines])
            for label, new, lines in cases
        )
        with self.subTest("does not parse"):
            self.edit("get-started/index.html", "</main>", '<script type="application/ld+json">{</script></main>')
            result = self.run_check()
            self.assertEqual(result.returncode, 1)
            self.assertRegex(result.stderr, r"^check: get-started/index\.html: structured data does not parse: .+\n$")

    def test_empty_structured_questions(self):
        question = {"@type": "Question", "name": QUESTION}
        for label, entities, expected in (
            ("no question", [], "FAQPage has no question"),
            ("no answer", [question], "FAQPage has an answer with no text"),
        ):
            with self.subTest(label):
                original = self.read("get-started/index.html")
                block = ld_json({"@type": "FAQPage", "mainEntity": entities})
                self.edit("get-started/index.html", "</main>", f"<p>{QUESTION}</p>{block}</main>")
                self.assert_problems(f"get-started/index.html: {expected}")
                self.write("get-started/index.html", original)

    def test_unreadable_sitemap_and_manifest(self):
        self.write("sitemap.xml", "<urlset>")
        result = self.run_check()
        self.assertEqual(result.returncode, 1)
        self.assertRegex(result.stderr, r"^check: sitemap\.xml: does not parse: .+\n$")
        (self.site / "manifest.toml").write_text("[[page]")
        result = self.run_check()
        self.assertEqual(result.returncode, 2)
        self.assertIn("check: cannot read zola.toml and manifest.toml", result.stderr)

    def test_manifest_page_missing_from_the_output(self):
        (self.out / "get-started/index.html").unlink()
        self.assert_problems(
            "get-started/index.html: manifest page is missing from the output",
            "index.html: get-started/#install points to a missing file",
            f"sitemap.xml: entry {BASE}get-started/ has no page",
        )

    def test_sitemap_and_llms_files(self):
        entry = f"<url><loc>{BASE}get-started/</loc></url>"
        self.assert_cases([
            ("sitemap entry with no page", "sitemap.xml", entry, f"{entry}<url><loc>{BASE}gone/</loc></url>",
             [f"sitemap.xml: entry {BASE}gone/ has no page"]),
            ("page not in sitemap", "sitemap.xml", entry, "", [f"sitemap.xml: does not list {BASE}get-started/"]),
            ("page not in llms.txt", "llms.txt", f"- [Install]({BASE}get-started/index.md)\n", "",
             [f"llms.txt: does not link {BASE}get-started/"]),
            ("dead llms.txt link", "llms.txt", "# airspace\n", f"# airspace\n[x]({BASE}gone.md)\n",
             [f"llms.txt: {BASE}gone.md points to a missing file"]),
            ("page only linked from llms-full.txt", "llms-full.txt", "# Install\n",
             f"[Install]({BASE}get-started/index.md)\n", [f"llms-full.txt: does not hold {BASE}get-started/"]),
            ("home not in llms-full.txt", "llms-full.txt", "# airspace\n", "",
             [f"llms-full.txt: does not hold {BASE}"]),
        ])
        for name in ("sitemap.xml", "llms.txt", "llms-full.txt"):
            with self.subTest(f"no {name}"):
                data = (self.out / name).read_bytes()
                (self.out / name).unlink()
                expected = [f"{name}: is missing"]
                if name == "llms.txt":
                    expected += [
                        f"{page}: {BASE}llms.txt points to a missing file"
                        for page in ("index.html", "get-started/index.html")
                    ]
                self.assert_problems(*expected)
                self.write(name, data)

    def test_home_budget_counts_every_way_of_loading(self):
        cases = [
            ("icon", "index.html", "</head>", '<link rel="icon" href="big.bin">\n</head>'),
            ("preload", "index.html", "</head>", '<link rel="preload" href="big.bin" as="fetch">\n</head>'),
            ("string import", "style.css", "@font-face", '@import "big.bin";\n@font-face'),
        ]
        self.write("big.bin", b"x" * 300_000)
        for label, name, old, new in cases:
            with self.subTest(label):
                original = (self.out / name).read_bytes()
                self.edit(name, old, new)
                result = self.run_check()
                self.assertRegex(result.stderr,
                                 r"^check: index\.html: loads [\d,]+ bytes, over the 300,000 byte budget\n$")
                self.write(name, original)

    def test_byte_budgets(self):
        files = site_files()
        shared = len(files["style.css"]) + len(files["font.woff2"])
        cases = [
            ("index.html", 300_000, shared + len(files["index.html"])),
            ("get-started/index.html", 600_000, shared + len(files["get-started/index.html"])),
        ]
        for name, budget, loaded in cases:
            if name == "index.html":
                blob, reference = "photo.png", None
            else:
                blob, reference = "big.js", '<script src="big.js"></script></main>'
                self.write("get-started/big.js", "")
                self.edit(name, "</main>", reference)
                loaded += len(reference) - len("</main>")
                blob = "get-started/big.js"
            for extra in (0, 1):
                with self.subTest(name, over=extra):
                    self.write(blob, b"x" * (budget - loaded + extra))
                    over = f"{name}: loads {budget + 1:,} bytes, over the {budget:,} byte budget"
                    self.assert_problems(*([over] if extra else []))
            self.write(blob, files.get(blob, b""))

    def test_private_paths(self):
        wrapped_path = "<wbr>".join(f'<span class="whole">{part}</span>' for part in ("/", "home/", "erin/", "logs"))
        cases = [
            ("home", "llms.txt", self.read("llms.txt") + "Logs are in /home/alice/logs.\n", "/home/alice"),
            ("mac", "llms-full.txt", self.read("llms-full.txt") + "`/Users/bob`\n", "/Users/bob"),
            ("root", "style.css", self.read("style.css") + "/* /root/work */\n", "/root/work"),
            ("escaped", "get-started/index.html",
             self.read("get-started/index.html").replace("Home</a>", "&#x2F;home&#x2F;carol</a>"), "/home/carol"),
            ("broken by line-break hints", "get-started/index.html",
             self.read("get-started/index.html").replace("Home</a>", "/<wbr>home/<wbr>dave</a>"), "/home/dave"),
            ("broken into inline code segments", "get-started/index.html",
             self.read("get-started/index.html").replace("Home</a>", f"Home</a><code>{wrapped_path}</code>"),
             "/home/erin"),
        ]
        for label, name, text, found in cases:
            with self.subTest(label):
                original = (self.out / name).read_bytes()
                self.write(name, text)
                self.assert_problems(f"{name}: holds the private path {found}")
                self.write(name, original)
        self.write("llms.txt", self.read("llms.txt") + "Use /home/<user> or https://example.org/home/page.\n")
        self.assert_problems()

    def test_no_built_site(self):
        (self.out / "index.html").unlink()
        result = self.run_check()
        self.assertEqual((result.returncode, result.stderr), (2, f"check: no built site at {self.out}\n"))


class CheckScriptTests(Sandbox):
    def setUp(self):
        super().setUp()
        self.cache = self.root / "cache"
        self.bin = self.root / "bin"
        self.bin.mkdir()

    def executable(self, path, script):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(f"#!/bin/sh\n{script}\n")
        path.chmod(0o755)

    def validator(self, outcome):
        expected = f"--config {self.site}/tools/htmlvalidate/htmlvalidate.json --ext html ."
        return f'[ "$*" = "{expected}" ] && [ "$PWD" = "{self.out}" ] || exit 70\n{outcome}'

    def installed_validator(self, outcome):
        self.executable(self.cache / f"htmlvalidate-{LOCK_SHA}/node_modules/.bin/html-validate",
                        self.validator(outcome))

    def run_script(self, *arguments, skip_unit=True, **environment):
        env = {**os.environ, "AIRSPACE_SITE_CACHE": str(self.cache), **environment}
        env.pop("AIRSPACE_SITE_SKIP_UNIT", None)
        if skip_unit:
            env["AIRSPACE_SITE_SKIP_UNIT"] = "1"
        return subprocess.run(
            ["/bin/sh", str(self.site / "check.sh"), *(arguments or [str(self.out)])],
            cwd=self.root, env=env, capture_output=True, text=True, timeout=200,
        )

    def fake_path(self):
        return f"{self.bin}{os.pathsep}{os.environ['PATH']}"

    def test_clean_site_passes_and_skips_the_unit_step_when_told(self):
        self.installed_validator("exit 0")
        (self.site / "tests").mkdir()
        (self.site / "tests/test_planted.py").write_text("raise SystemExit('unit step ran')\n")
        result = self.run_script("out")
        self.assertEqual((result.returncode, result.stderr), (0, ""))
        self.assertRegex(result.stdout, r"^check: home page loads [\d,]+ of 300,000 bytes\n$")

    def test_all_three_checks_run_when_each_fails(self):
        self.installed_validator("echo validator-report; exit 1")
        (self.site / "tests").mkdir()
        (self.site / "tests/test_planted.py").write_text(
            "import os, unittest\n"
            "class Planted(unittest.TestCase):\n"
            "    def test_fails(self):\n"
            "        self.fail('planted ' + os.environ.get('AIRSPACE_SITE_SKIP_UNIT', 'unset'))\n"
        )
        self.edit("get-started/index.html", 'href="../"', 'href="../gone/"')
        result = self.run_script(skip_unit=False)
        self.assertEqual(result.returncode, 1)
        # The nested run has to see the flag, or a test that starts check.sh would recurse.
        self.assertIn("AssertionError: planted 1", result.stderr)
        self.assertIn("check: get-started/index.html: ../gone/ points to a missing file\n", result.stderr)
        self.assertIn("validator-report\n", result.stdout)

    def test_unit_failure_alone_fails(self):
        self.installed_validator("exit 0")
        (self.site / "tests").mkdir()
        (self.site / "tests/test_planted.py").write_text(
            "import unittest\nclass Planted(unittest.TestCase):\n    def test_fails(self):\n        self.fail()\n"
        )
        self.assertEqual(self.run_script(skip_unit=False).returncode, 1)

    def test_html_validate_error_alone_fails(self):
        self.installed_validator("echo validator-report; exit 1")
        result = self.run_script()
        self.assertEqual(result.returncode, 1)
        self.assertIn("validator-report\n", result.stdout)

    def test_install_is_cached_by_lockfile_digest(self):
        log = self.root / "npm.log"
        validator = self.root / "validator"
        self.executable(validator, self.validator("exit 0"))
        self.executable(self.bin / "npm", f'echo "$*" >>"{log}"\n'
                        "[ -f package.json ] && [ -f package-lock.json ] || exit 70\n"
                        f'mkdir -p node_modules/.bin && cp "{validator}" node_modules/.bin/html-validate')
        for _ in range(2):
            self.assertEqual(self.run_script(PATH=self.fake_path()).returncode, 0)
        self.assertEqual(log.read_text(), "ci --ignore-scripts --no-audit --no-fund\n")
        self.assertEqual([path.name for path in self.cache.iterdir()], [f"htmlvalidate-{LOCK_SHA}"])
        self.assertFalse((self.site / "tools/htmlvalidate/node_modules").exists())

    def test_failed_install_outranks_site_problems(self):
        self.executable(self.bin / "npm", "exit 1")
        self.edit("get-started/index.html", 'href="../"', 'href="../gone/"')
        result = self.run_script(PATH=self.fake_path())
        self.assertEqual(result.returncode, 2)
        self.assertIn("check: cannot install html-validate\n", result.stderr)
        self.assertEqual(list(self.cache.iterdir()), [])

    def test_no_built_site_exits_2_before_any_check(self):
        (self.out / "index.html").unlink()
        result = self.run_script("out", skip_unit=False)
        self.assertEqual((result.returncode, result.stderr), (2, "check: no built site at out\n"))

    def test_wrong_argument_count(self):
        result = self.run_script("a", "b")
        self.assertEqual((result.returncode, result.stderr), (2, "usage: check.sh OUT_DIR\n"))

    def test_missing_node_or_npm(self):
        os.symlink(shutil.which("dirname"), self.bin / "dirname")
        for present in ((), ("node",), ("npm",)):
            with self.subTest(present=present):
                for name in present:
                    self.executable(self.bin / name, "exit 0")
                result = self.run_script(PATH=str(self.bin))
                self.assertEqual((result.returncode, result.stderr),
                                 (2, "check: needs node 22.22 or later and npm\n"))
                for name in present:
                    (self.bin / name).unlink()

    def test_node_version_floor(self):
        preload = self.root / "version.cjs"
        preload.write_text(
            "Object.defineProperty(process, 'versions', "
            "{ value: { ...process.versions, node: process.env.FAKE_NODE_VERSION } });\n"
        )
        (self.out / "index.html").unlink()
        old = "check: needs node 22.22 or later and npm\n"
        passed = "check: no built site at out\n"
        for version, message in (("22.21.9", old), ("21.99.0", old), ("22.22.0", passed), ("23.0.0", passed)):
            with self.subTest(version):
                result = self.run_script("out", NODE_OPTIONS=f"--require {preload}", FAKE_NODE_VERSION=version)
                self.assertEqual((result.returncode, result.stderr), (2, message))

    @unittest.skipUnless((REAL_CACHE / f"htmlvalidate-{LOCK_SHA}").is_dir(), "html-validate is not installed yet")
    def test_real_html_validate(self):
        clean = self.run_script(AIRSPACE_SITE_CACHE=str(REAL_CACHE))
        self.assertEqual(clean.returncode, 0, clean.stdout + clean.stderr)
        self.edit("get-started/index.html", "</main>", '<p id="install">Twice</p>\n</main>')
        result = self.run_script(AIRSPACE_SITE_CACHE=str(REAL_CACHE))
        self.assertEqual(result.returncode, 1)
        self.assertIn("no-dup-id", result.stdout)


if __name__ == "__main__":
    unittest.main()
