import json
import re
import struct
import sys
import tomllib
from html import unescape
from html.parser import HTMLParser
from pathlib import Path
from typing import NamedTuple
from urllib.parse import unquote, urljoin, urlsplit
from xml.etree import ElementTree

SITE = Path(__file__).resolve().parents[1]

# Uncompressed bytes on disk, counting the page and every file it loads once.
HOME_BUDGET = 300_000
PAGE_BUDGET = 600_000
TITLE_LENGTH = range(10, 66)
DESCRIPTION_LENGTH = range(70, 161)
SOCIAL_IMAGE_SIZE = (1200, 630)

LOADING_RELS = {"stylesheet", "preload", "modulepreload", "prefetch", "icon", "apple-touch-icon", "manifest"}
BLOCK_TAGS = set(
    "address article aside blockquote br caption dd details dialog div dl dt figcaption figure footer "
    "h1 h2 h3 h4 h5 h6 header hr li main nav ol p pre section summary table tbody td th thead tr ul".split()
)
CSS_COMMENT = re.compile(r"/\*.*?\*/", re.DOTALL)
CSS_REFERENCE = re.compile(
    r"""url\(\s*(?:"([^"]*)"|'([^']*)'|([^)\s"']+))\s*\)|@import\s+(?:"([^"]*)"|'([^']*)')""",
    re.IGNORECASE,
)
SRCSET_URL = re.compile(r"[\s,]*(\S*[^\s,])(?:\s+[^,]*)?")
MARKDOWN_LINK = re.compile(r"\]\(\s*<?([^)\s>]+)>?[^)]*\)|<(https?://[^>\s]+)>")
PRIVATE_PATH = re.compile(r"(?<![\w.-])/(?:home|Users|root)/[A-Za-z0-9_][\w.-]*")


def css_references(css):
    return [
        next(group for group in match.groups() if group is not None)
        for match in CSS_REFERENCE.finditer(CSS_COMMENT.sub(" ", css))
    ]


def normalise(text):
    return " ".join(text.split())


class Page(HTMLParser):
    def __init__(self, source):
        super().__init__()
        self.lang = ""
        self.has_main = False
        self.headings = []
        self.titles = []
        self.metas = {}
        self.links = {}
        self.ids = set()
        self.images = []
        self.structured = []
        # (url, whether the browser fetches it to show the page)
        self.references = []
        self._text = []
        self._raw = None
        self._buffer = []
        self._in_head = False
        self._svg_depth = 0
        self.feed(source)
        self.close()

    @property
    def text(self):
        return normalise("".join(self._text))

    def handle_starttag(self, tag, attributes):
        values = {name: value or "" for name, value in attributes}
        if values.get("id"):
            self.ids.add(values["id"])
        if tag == "a" and values.get("name"):
            self.ids.add(values["name"])
        if tag in BLOCK_TAGS:
            self._text.append(" ")

        if tag == "html":
            self.lang = values.get("lang", "").strip()
        elif tag == "head":
            self._in_head = True
        elif tag == "body":
            self._in_head = False
        elif tag == "main":
            self.has_main = True
        elif tag == "svg":
            self._svg_depth += 1
        elif tag == "img":
            self.images.append(values)
        elif tag == "meta":
            key = values.get("property") or values.get("name")
            if key:
                self.metas.setdefault(key.lower(), []).append(values.get("content", ""))
        elif re.fullmatch(r"h[1-6]", tag):
            self.headings.append(int(tag[1]))

        if tag in ("script", "style", "template") or (tag == "title" and not self._svg_depth):
            self._raw = (tag, values.get("type", "").lower())
            self._buffer = []

        rels = values.get("rel", "").lower().split()
        for rel in rels if tag == "link" else []:
            if rel in ("canonical", "alternate", "describedby") and "href" in values:
                if rel != "alternate" or values.get("type") == "text/markdown":
                    self.links.setdefault(rel, []).append(values["href"])
        for name in ("href", "xlink:href"):
            if name in values and tag != "base":
                loads = bool(LOADING_RELS.intersection(rels)) if tag == "link" else tag not in ("a", "area")
                # A preconnect names an origin, not a file.
                if not {"preconnect", "dns-prefetch"}.intersection(rels):
                    self.references.append((values[name], loads))
        for name in ("src", "poster"):
            if values.get(name):
                self.references.append((values[name], True))
        for url in SRCSET_URL.findall(values.get("srcset", "")):
            self.references.append((url, True))
        self.references += [(url, True) for url in css_references(values.get("style", ""))]

    def handle_endtag(self, tag):
        if tag in BLOCK_TAGS:
            self._text.append(" ")
        if tag == "head":
            self._in_head = False
        elif tag == "svg" and self._svg_depth:
            self._svg_depth -= 1
        if self._raw and tag == self._raw[0]:
            content = "".join(self._buffer)
            if tag == "title":
                self.titles.append(normalise(content))
            elif tag == "style":
                self.references += [(url, True) for url in css_references(content)]
            elif tag == "script" and self._raw[1] == "application/ld+json":
                self.structured.append(content)
            self._raw = None

    def handle_data(self, data):
        if self._raw:
            self._buffer.append(data)
        elif not self._in_head:
            self._text.append(data)


class Target(NamedTuple):
    file: Path | None = None
    problem: str | None = None
    fragment: str = ""
    other_host: bool = False


class Checker:
    def __init__(self, out, public_url, manifest):
        self.out = out.resolve()
        self.manifest = manifest
        self.problems = {}
        self._pages = {}
        home = self.page(self.out / "index.html")
        canonical = next(iter(home.links.get("canonical", [])), "")
        parts = urlsplit(canonical)
        usable = parts.scheme in ("http", "https") and parts.netloc and parts.path.endswith("/")
        self.base = canonical if usable and not parts.query and not parts.fragment else public_url
        # The built base comes last so that it wins when both share a host.
        self.hosts = {
            urlsplit(url).netloc: urlsplit(url).path.rstrip("/") + "/" for url in (public_url, self.base)
        }

    def report(self, file, problem):
        name = file.relative_to(self.out).as_posix() if isinstance(file, Path) else file
        self.problems[f"check: {name}: {problem}"] = None

    def page(self, file):
        if file not in self._pages:
            self._pages[file] = Page(file.read_text(encoding="utf-8", errors="replace"))
        return self._pages[file]

    def url_of(self, file):
        path = file.relative_to(self.out).as_posix()
        if path == "index.html" or path.endswith("/index.html"):
            path = path.removesuffix("index.html")
        return urljoin(self.base, "./" + path)

    def resolve(self, url, at):
        absolute = urljoin(at, url.strip())
        parts = urlsplit(absolute)
        if parts.scheme not in ("http", "https"):
            return Target()
        other_host = parts.netloc != urlsplit(self.base).netloc
        prefix = self.hosts.get(parts.netloc)
        if prefix is None:
            return Target(other_host=True)
        path = parts.path or "/"
        if path + "/" == prefix:
            path = prefix
        if not path.startswith(prefix):
            return Target(problem=f"{url} leaves the site's path prefix {prefix}", other_host=other_host)
        rest = unquote(path[len(prefix):])
        file = self.out / rest
        if not rest or rest.endswith("/") or file.is_dir():
            file = file / "index.html"
        file = file.resolve()
        if not file.is_relative_to(self.out) or not file.is_file():
            return Target(problem=f"{url} points to a missing file", other_host=other_host)
        return Target(file=file, fragment=unquote(parts.fragment), other_host=other_host)

    def follow(self, source, url, loads):
        """Report what is wrong with one reference and return the local file it loads."""
        target = self.resolve(url, self.url_of(source))
        if loads and target.other_host:
            self.report(source, f"loads {url} from another host")
        elif target.problem:
            self.report(source, target.problem)
        elif target.file and target.fragment:
            # "#top" and text fragments scroll without needing an element.
            if target.fragment != "top" and not target.fragment.startswith(":~:"):
                if target.file.suffix in (".html", ".svg") and target.fragment not in self.page(target.file).ids:
                    self.report(source, f"{url} points to a missing fragment")
        return target.file if loads and not target.other_host else None

    def loaded_by(self, file):
        if file.suffix == ".css":
            css = file.read_text(encoding="utf-8", errors="replace")
            references = [(url, True) for url in css_references(css)]
        elif file.suffix == ".html":
            references = self.page(file).references
        else:
            return []
        return [loaded for url, loads in references if (loaded := self.follow(file, url, loads))]

    def check_weight(self, page):
        seen = {page}
        queue = [page]
        while queue:
            for loaded in self.loaded_by(queue.pop()):
                # A loaded page, such as a frame, is measured on its own.
                if loaded not in seen and loaded.suffix != ".html":
                    seen.add(loaded)
                    queue.append(loaded)
        size = sum(file.stat().st_size for file in seen)
        home = page == self.out / "index.html"
        budget = HOME_BUDGET if home else PAGE_BUDGET
        if size > budget:
            self.report(page, f"loads {size:,} bytes, over the {budget:,} byte budget")
        return size

    def check_structure(self, file, page):
        if not page.lang:
            self.report(file, "has no lang on the html element")
        if not page.has_main:
            self.report(file, "has no main element")
        if page.headings.count(1) != 1:
            self.report(file, f"has {page.headings.count(1)} h1 headings, not exactly one")
        previous = 0
        for level in page.headings:
            if level > previous + 1:
                self.report(file, f"skips a heading level before an h{level}")
            previous = level
        for image in page.images:
            missing = [name for name in ("alt", "width", "height") if name not in image]
            if missing:
                self.report(file, f"image {image.get('src', '')} has no {', '.join(missing)}")

    def check_text_metadata(self, file, label, values, allowed, seen):
        values = [normalise(value) for value in values]
        if len(values) != 1 or not values[0]:
            self.report(file, f"{label} is missing" if not any(values) else f"has more than one {label}")
            return
        value = values[0]
        if len(value) not in allowed:
            self.report(file, f"{label} is {len(value)} characters, not {allowed.start} to {allowed.stop - 1}")
        if value in seen:
            self.report(file, f"{label} repeats the one on {seen[value].relative_to(self.out).as_posix()}")
        seen.setdefault(value, file)

    def check_social(self, file, page, not_found):
        required = ["og:title", "og:description", "og:image", "twitter:card"]
        if not not_found:
            required.append("og:url")
        for key in required:
            if not any(page.metas.get(key, [])):
                self.report(file, f"has no {key}")
        for url in filter(None, page.metas.get("og:image", [])):
            target = self.resolve(url, self.url_of(file))
            if target.problem:
                self.report(file, target.problem)
            elif target.file is None or target.other_host:
                self.report(file, f"social image {url} is not a file on this site")
            else:
                with target.file.open("rb") as image:
                    head = image.read(24)
                png = head[:8] == b"\x89PNG\r\n\x1a\n" and head[12:16] == b"IHDR" and len(head) == 24
                if not png or struct.unpack(">II", head[16:]) != SOCIAL_IMAGE_SIZE:
                    self.report(file, f"social image {url} is not a 1200x630 PNG")

    def check_discovery(self, file, page):
        canonical = page.links.get("canonical", [])
        own = self.url_of(file)
        if canonical != [own]:
            self.report(file, f"canonical link is {', '.join(canonical) or 'missing'}, not {own}")
        for rel, label in (("alternate", "alternate Markdown link"), ("describedby", "describedby link")):
            if not page.links.get(rel):
                self.report(file, f"has no {label}")
            for url in page.links.get(rel, []):
                target = self.resolve(url, own)
                if target.other_host or (target.file is None and not target.problem):
                    self.report(file, f"{label} {url} is not a file on this site")
                elif rel == "alternate" and target.file and target.file != file.with_suffix(".md"):
                    self.report(file, f"{label} {url} is not this page's Markdown copy")

    def check_structured_data(self, file, page):
        types = set()
        questions = []
        for block in page.structured:
            try:
                data = json.loads(block)
            except ValueError as error:
                self.report(file, f"structured data does not parse: {error}")
                continue
            stack = [data]
            while stack:
                node = stack.pop()
                if isinstance(node, list):
                    stack += reversed(node)
                elif isinstance(node, dict):
                    stack += reversed(list(node.values()))
                    kinds = node.get("@type")
                    kinds = [kind for kind in (kinds if isinstance(kinds, list) else [kinds]) if isinstance(kind, str)]
                    types.update(kinds)
                    if "FAQPage" in kinds:
                        entities = node.get("mainEntity") or []
                        entities = entities if isinstance(entities, list) else [entities]
                        if not entities:
                            self.report(file, "FAQPage has no question")
                        questions += entities
        if file == self.out / "index.html" and "SoftwareApplication" not in types:
            self.report(file, "structured data has no SoftwareApplication")
        for entity in questions:
            entity = entity if isinstance(entity, dict) else {}
            answer = entity.get("acceptedAnswer")
            answer = answer[0] if isinstance(answer, list) and answer else answer
            answer = answer.get("text") if isinstance(answer, dict) else None
            for label, text in (("question", entity.get("name")), ("answer", answer)):
                if not isinstance(text, str) or not text.strip():
                    article = "an" if label == "answer" else "a"
                    self.report(file, f"FAQPage has {article} {label} with no text")
                # The text may be plain or carry HTML; either form has to be readable on the page.
                else:
                    plain, rendered = normalise(text), Page(text).text
                    if plain not in page.text and not (rendered and rendered in page.text):
                        self.report(file, f"FAQPage {label} is not on the page: {plain[:60]}")

    def check_pages(self):
        titles = {}
        descriptions = {}
        home_size = 0
        for file in sorted(self.out.rglob("*.html")):
            page = self.page(file)
            not_found = file == self.out / "404.html"
            for url, loads in page.references:
                self.follow(file, url, loads)
            self.check_structure(file, page)
            self.check_text_metadata(file, "title", page.titles, TITLE_LENGTH, titles)
            self.check_text_metadata(
                file, "description", page.metas.get("description", []), DESCRIPTION_LENGTH, descriptions
            )
            self.check_social(file, page, not_found)
            if not not_found:
                self.check_discovery(file, page)
            self.check_structured_data(file, page)
            size = self.check_weight(file)
            if file == self.out / "index.html":
                home_size = size
        for file in sorted(self.out.rglob("*.css")):
            self.loaded_by(file)
        return home_size

    def check_manifest(self):
        pages = []
        for entry in self.manifest:
            file = self.out / entry["path"].strip("/") / "index.html"
            if file.is_file():
                pages.append(file)
            else:
                self.report(file, "manifest page is missing from the output")
        not_found = self.out / "404.html"
        if not not_found.is_file():
            self.report(not_found, "is missing")
        self.check_sitemap(pages)
        self.check_llms(pages)

    def check_sitemap(self, pages):
        sitemap = self.out / "sitemap.xml"
        if not sitemap.is_file():
            self.report(sitemap, "is missing")
            return
        try:
            root = ElementTree.parse(sitemap).getroot()
        except ElementTree.ParseError as error:
            self.report(sitemap, f"does not parse: {error}")
            return
        listed = set()
        for location in root.iter():
            if location.tag.rpartition("}")[2] != "loc":
                continue
            url = (location.text or "").strip()
            target = self.resolve(url, self.base)
            if target.file is None or target.other_host or target.file.suffix != ".html":
                self.report(sitemap, f"entry {url} has no page")
            listed.add(target.file)
        for file in pages:
            if file not in listed:
                self.report(sitemap, f"does not list {self.url_of(file)}")

    def check_llms(self, pages):
        index = self.out / "llms.txt"
        if not index.is_file():
            self.report(index, "is missing")
        else:
            listed = set()
            for match in MARKDOWN_LINK.finditer(index.read_text(encoding="utf-8", errors="replace")):
                url = match[1] or match[2]
                target = self.resolve(url, self.url_of(index))
                if target.problem:
                    self.report(index, target.problem)
                listed.add(target.file)
            for file in pages:
                if not listed & {file, file.with_suffix(".md")}:
                    self.report(index, f"does not link {self.url_of(file)}")

        full = self.out / "llms-full.txt"
        if not full.is_file():
            self.report(full, "is missing")
            return
        text = full.read_text(encoding="utf-8", errors="replace")
        for file in pages:
            # The page's address is not enough: other pages link to it.
            copy = file.with_suffix(".md")
            body = copy.read_text(encoding="utf-8", errors="replace").strip() if copy.is_file() else ""
            if not body or body not in text:
                self.report(full, f"does not hold {self.url_of(file)}")

    def check_private_paths(self):
        for file in sorted(path for path in self.out.rglob("*") if path.is_file()):
            data = file.read_bytes()
            if b"\0" in data:
                continue
            try:
                text = data.decode("utf-8")
            except UnicodeDecodeError:
                continue
            # Line-break hints inside a path would hide it from the pattern.
            text = text.replace("<wbr>", "")
            if file.suffix == ".html":
                text = re.sub(r'<span class="whole">([^<]*)</span>', r"\1", text)
            # Template escaping writes "/" as a character reference.
            if file.suffix in (".html", ".xml", ".svg"):
                text = unescape(text)
            for found in dict.fromkeys(PRIVATE_PATH.findall(text)):
                self.report(file, f"holds the private path {found}")


def main(arguments):
    if len(arguments) != 1:
        print("usage: check_site.py OUT_DIR", file=sys.stderr)
        return 2
    out = Path(arguments[0])
    if not (out / "index.html").is_file():
        print(f"check: no built site at {arguments[0]}", file=sys.stderr)
        return 2
    try:
        public_url = tomllib.loads((SITE / "zola.toml").read_text(encoding="utf-8"))["base_url"]
        manifest = tomllib.loads((SITE / "manifest.toml").read_text(encoding="utf-8"))["page"]
    except (OSError, ValueError, KeyError) as error:
        print(f"check: cannot read zola.toml and manifest.toml in {SITE}: {error!r}", file=sys.stderr)
        return 2

    checker = Checker(out, public_url.rstrip("/") + "/", manifest)
    home_size = checker.check_pages()
    checker.check_manifest()
    checker.check_private_paths()
    for problem in checker.problems:
        print(problem, file=sys.stderr)
    if checker.problems:
        return 1
    print(f"check: home page loads {home_size:,} of {HOME_BUDGET:,} bytes")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
