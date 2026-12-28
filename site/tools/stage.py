"""Assembles the Zola root from site/, docs/, the dashboard fonts and the icons."""

import argparse
import collections
import dataclasses
import html
import json
import pathlib
import posixpath
import re
import shutil
import sys
import tomllib

from sitelib import GROUPS, Page, write

# Every `aspc` subcommand. The command data names only the ones a page quotes, so it cannot
# serve as this list.
SUBCOMMANDS = (
    "run gate attach cancel status queue why check lint serial profile hold release limit "
    "config dashboard top repro report import upgrade doctor hook version state setup mcp"
).split()

SPELLED_COMMAND = re.compile(
    r"\baspc(?:\s+--[\w-]+(?:[= ](?!-)\S+)?)*\s+(?:" + "|".join(SUBCOMMANDS) + r")(?![\w-])"
)
FENCE = re.compile(r"^\s*(`{3,}|~{3,})(.*)$")
HEADING = re.compile(r"^(#{1,6})[ \t]+(.*?)(?:[ \t]+#+)?[ \t]*$")
BLOCK_TOKEN = re.compile(r"^(\s*)@(cmd|capture|shot|include)\(([^)]*)\)\s*$")
AVAILABILITY = re.compile(r"@(if-available\(([\w-]+(?:[ \t]+[\w-]+)*)\)|else|endif)")
INLINE_TOKEN = re.compile(r"@(cmd|capture|shot|include)\(([^)\n]*)\)")
CODE_SPAN = re.compile(r"(?<!`)(`+)(?!`)(.+?)(?<!`)\1(?!`)", re.DOTALL)
PAGE_LINK = re.compile(r"\]\(page:([^)\s#]*)(#[^)\s]*)?")
LINK_TARGET = re.compile(
    r"(\]\(\s*|^ {0,3}\[[^\]\n]+\]:[ \t]+)(<[^>\n]*>|(?:[^()\s]|\([^()\s]*\))+)", re.MULTILINE
)
CAPTURE_KINDS = {"capture": "terminal", "shot": "image"}
TOKEN_NOUNS = {"cmd": "command", "capture": "capture", "shot": "capture"}

FONTS = "crates/airspace-web/assets/fonts"
ICONS = "packaging/icons"
# The files the templates link to; a glob alone would not notice one going missing.
REQUIRED = (
    f"{FONTS}/inter-latin.woff2",
    f"{FONTS}/jetbrains-mono-latin.woff2",
    f"{ICONS}/airspace-32.png",
    f"{ICONS}/airspace-32.svg",
    f"{ICONS}/airspace-32-light.svg",
)


def strings(names: str) -> dict:
    return dict.fromkeys(names.split(), str)


# The shape of `[words]` in data/home.toml. The home page's template reads these keys by name, so a
# key it does not know would show nothing: it is refused, as is one that is missing.
LINKS = [strings("label url")]
WORDS = {
    "nav": {**strings("skip label github star star_rest"), "links": LINKS},
    "hero": strings("agent_lead agent_button key"),
    "sim": strings(
        "figure picture controls pause deciders with without add desk working gaming away command yours"
    ),
    "strips": strings("two all two_picture all_picture two_still all_still key ask command"),
    "project": {
        **strings("examples parts file_name copy command passed prompt_button more more_url"),
        "example": [strings("id name units apis file")],
        "why": strings("db quick unit api gate"),
    },
    "board": {
        **strings("label command command_rest prompt_button"),
        "row": [{**strings("job repo"), "states": list}],
    },
    "presets": {
        **strings("group name_label placeholder cores path use ask prompt_button"),
        "preset": [{**strings("id label name cpu memory says command flags"), "cores": int}],
    },
    "measured": {"scenes": list},
    "bare": {
        **strings("us us_share rest note"),
        "files": [{**strings("lang file"), "tone": int, "grow": int}],
    },
    "close": strings("airfield star"),
    "footer": {"license": str, "links": LINKS},
    "prompts": dict.fromkeys(("machine", "project", "limits", "slow"), strings("title text")),
}


def word_problems(value, shape, name: str):
    """(key to find in the file, problem) for each place `value` does not have `shape`."""
    last = name.rsplit(".", 1)[-1]
    if isinstance(shape, dict) and isinstance(value, dict):
        for key in value:
            if key not in shape:
                yield key, f"unknown key '{name}.{key}'"
        for key, inner in shape.items():
            if key in value:
                yield from word_problems(value[key], inner, f"{name}.{key}")
            else:
                yield last, f"missing key '{name}.{key}'"
    elif isinstance(shape, list) and isinstance(value, list):
        for item in value:
            yield from word_problems(item, shape[0], name)
    elif not isinstance(value, shape if isinstance(shape, type) else type(shape)):
        kind = shape if isinstance(shape, type) else type(shape)
        yield last, f"'{name}' must be a {kind.__name__}"


def blocks(text: str):
    """Splits Markdown into (first line, kind, text); joining the texts with newlines restores it."""
    pending: list[str] = []
    start = 1
    fence = ""
    kind = "text"

    for number, line in enumerate(text.split("\n"), 1):
        match = FENCE.match(line)
        if fence:
            pending.append(line)
            if match and match[1].startswith(fence) and not match[2].strip():
                yield start, "fence", "\n".join(pending)
                pending, fence = [], ""
            continue
        # A backtick in the info string makes the line inline code, not a fence.
        opens = match and not (match[1][0] == "`" and "`" in match[2])
        if opens:
            kind = "fence"
        elif BLOCK_TOKEN.match(line):
            kind = "token"
        elif AVAILABILITY.fullmatch(line.strip()):
            kind = "availability"
        elif HEADING.match(line):
            kind = "heading"
        elif not line.strip():
            kind = "blank"
        else:
            kind = "text"
        if pending and kind != "text":
            yield start, "text", "\n".join(pending)
            pending = []
        if not pending:
            start = number
        if opens:
            fence = match[1]
            pending.append(line)
        elif kind == "text":
            pending.append(line)
        else:
            yield number, kind, line
    if pending:
        yield start, "fence" if fence else "text", "\n".join(pending)


def outside_code(pattern: re.Pattern, text: str, replace) -> str:
    """`pattern.sub` that leaves alone any match starting inside a code span."""
    spans = [match.span() for match in CODE_SPAN.finditer(text)]

    def guarded(match):
        if any(begin <= match.start() < end for begin, end in spans):
            return match[0]
        return replace(match)

    return pattern.sub(guarded, text)


def line_of(text: str, offset: int) -> int:
    return text.count("\n", 0, offset)


def fenced(body: str, info: str) -> str:
    longest = max((len(run) for run in re.findall(r"`+", body)), default=0)
    fence = "`" * max(3, longest + 1)
    return f"{fence}{info}\n{body}\n{fence}"


def toml_lines(lines: list[str]):
    """(number, key, line) for each line that is not a comment, with the key it belongs to."""
    key = quoted = ""
    for number, line in enumerate(lines, 1):
        if not quoted:
            if line.lstrip().startswith("#"):
                continue
            assigned = re.match(r"\s*([\w-]+)\s*=", line)
            key = assigned[1] if assigned else key
        yield number, key, line
        for mark in re.findall(r"\"\"\"|'''", line):
            quoted = "" if mark == quoted else quoted or mark


def anchor(heading: str, used: set[str]) -> str:
    """GitHub's anchor for a heading, so that links written for GitHub work on the site."""
    text = re.sub(r"!?\[([^\]]*)\]\([^)]*\)", r"\1", heading)
    slug = "".join(c for c in text.lower() if c.isalnum() or c in " -_").replace(" ", "-")
    candidate, repeat = slug, 0
    while candidate in used:
        repeat += 1
        candidate = f"{slug}-{repeat}"
    used.add(candidate)
    return candidate


@dataclasses.dataclass
class Stage:
    site: pathlib.Path
    repo: pathlib.Path
    out: pathlib.Path
    base_url: str
    repo_url: str = ""
    pages: list[Page] = dataclasses.field(default_factory=list)
    commands: dict = dataclasses.field(default_factory=dict)
    captures: dict = dataclasses.field(default_factory=dict)
    intros: dict = dataclasses.field(default_factory=dict)
    errors: list[str] = dataclasses.field(default_factory=list)

    def name(self, path: pathlib.Path) -> str:
        return str(path.relative_to(self.repo) if path.is_relative_to(self.repo) else path)

    def error(self, path: pathlib.Path, line: int, problem: str) -> None:
        message = f"site: {self.name(path)}:{line}: {problem}"
        if message not in self.errors:
            self.errors.append(message)

    def read_toml(self, path: pathlib.Path, *, required: bool = True) -> dict:
        if not path.is_file():
            if required:
                self.errors.append(f"site: {self.name(path)}: missing source file")
            return {}
        try:
            return tomllib.loads(path.read_text(encoding="utf-8"))
        except tomllib.TOMLDecodeError as problem:
            # Only newer Pythons give the line as an attribute; every version puts it in the text.
            found = re.search(r"at line (\d+)", str(problem))
            self.error(path, int(found[1]) if found else 1, str(problem))
            return {}

    def fill(self, value):
        if isinstance(value, str):
            return value.replace("{base_url}", self.base_url)
        if isinstance(value, list):
            return [self.fill(item) for item in value]
        if isinstance(value, dict):
            return {key: self.fill(item) for key, item in value.items()}
        return value

    def table(self, path: pathlib.Path, key: str, *, required: bool = True) -> dict:
        """The `[[key]]` entries of a data file by id."""
        entries = {}
        for number, entry in enumerate(self.read_toml(path, required=required).get(key, []), 1):
            identifier = entry.get("id")
            if not identifier or identifier in entries:
                problem = f"duplicate {key} id '{identifier}'" if identifier else f"{key} without id"
                self.error(path, self.entry_line(path, key, number, "id"), problem)
                continue
            entries[identifier] = self.fill(entry)
        return entries

    def entry_line(self, path: pathlib.Path, key: str, number: int, field: str = "") -> int:
        lines = path.read_text(encoding="utf-8").split("\n")
        headers = [i for i, line in enumerate(lines) if line.strip() == f"[[{key}]]"]
        if number > len(headers):
            return 1
        begin = headers[number - 1]
        end = headers[number] if number < len(headers) else len(lines)
        for index in range(begin, end):
            if field and re.match(rf"\s*{field}\s*=", lines[index]):
                return index + 1
        return begin + 1

    def load_manifest(self) -> None:
        path = self.site / "manifest.toml"
        ids, paths = set(), set()
        names = [field.name for field in dataclasses.fields(Page)]
        for number, entry in enumerate(self.read_toml(path).get("page", []), 1):

            def fail(problem, field):
                self.error(path, self.entry_line(path, "page", number, field), problem)

            missing = [name for name in names if not entry.get(name)]
            if missing:
                fail(f"page is missing {', '.join(missing)}", "id")
                continue
            page = Page(**{name: entry[name] for name in names})
            if page.id in ids:
                fail(f"duplicate page id '{page.id}'", "id")
                continue
            if page.path in paths:
                fail(f"duplicate page path '{page.path}'", "path")
                continue
            ids.add(page.id)
            paths.add(page.path)
            if not re.fullmatch(r"/(?:[a-z0-9-]+/)*", page.path):
                fail(f"page path '{page.path}' must look like /name/", "path")
            elif page.group not in GROUPS:
                fail(f"unknown group '{page.group}'", "group")
            elif page.id != "home" and not self.source_of(page).is_file():
                fail(f"page '{page.id}' has no source file: {page.source}", "source")
            else:
                self.pages.append(page)
                self.intros[page.id] = entry.get("intro", "").strip()

    def source_of(self, page: Page) -> pathlib.Path:
        if page.source.startswith("repo:"):
            return self.repo / page.source.removeprefix("repo:")
        return self.site / page.source

    def page_url(self, identifier: str, fragment: str, copy: bool, fail) -> str:
        for page in self.pages:
            if page.id == identifier:
                url = page.copy_url(self.base_url) if copy else page.url(self.base_url)
                return url + fragment
        fail(f"unknown page '{identifier}'")
        return ""

    def figure(self, kind: str, identifier: str, copy: bool, fail, *, disclose: bool = False) -> str:
        entry = self.captures.get(identifier)
        if entry is None:
            fail(f"unknown capture '{identifier}'")
            return ""
        if entry.get("kind") != CAPTURE_KINDS[kind]:
            fail(f"@{kind}({identifier}) needs a capture of kind '{CAPTURE_KINDS[kind]}'")
            return ""
        caption = entry.get("caption", "")
        alt = entry.get("alt", "")
        if kind == "shot":
            if not (entry.get("width") and entry.get("height")):
                fail(f"capture '{identifier}' needs a width and a height")
                return ""
            image = self.site / "static" / "img" / f"{identifier}.webp"
            if not image.is_file():
                fail(f"missing capture file {self.name(image)}")
                return ""
            url = f"{self.base_url}img/{identifier}.webp"
            if copy:
                return f"![{alt}]({url})\n\n{caption}"
            return (
                f'<figure class="capture capture-image" data-capture="{html.escape(identifier)}">\n'
                f'<img src="{html.escape(url)}" alt="{html.escape(alt)}" '
                f'width="{int(entry["width"])}" height="{int(entry["height"])}" '
                'loading="lazy">\n'
                f"<figcaption>{html.escape(caption)}</figcaption>\n</figure>"
            )
        base = self.site / "data" / entry.get("file", f"captures/{identifier}")
        source = base.with_name(base.name + (".txt" if copy else ".html"))
        if not source.is_file():
            fail(f"missing capture file {self.name(source)}")
            return ""
        body = source.read_text(encoding="utf-8").rstrip("\n")
        if copy:
            return f"{caption}\n\n{fenced(body, 'text')}"
        # A blank line would end the HTML block, so the newlines travel as character references.
        body = body.replace("\n", "&#10;")
        if disclose:
            return (
                f'<details class="capture capture-terminal" data-capture="{html.escape(identifier)}">\n'
                '<summary>Full terminal output</summary>\n'
                f'<pre tabindex="0" role="group" aria-label="Terminal output"><code>{body}</code></pre>\n'
                '</details>'
            )
        excerpt = entry.get("excerpt", "")
        lead = ""
        if excerpt:
            text = base.with_name(base.name + ".txt")
            # An excerpt that has drifted from the recorded output would misquote the product.
            if not text.is_file() or excerpt not in text.read_text(encoding="utf-8"):
                fail(f"capture '{identifier}' has an excerpt that its text output does not contain")
                return ""
            lead = (
                '<p class="capture-label">Excerpt</p>\n'
                f'<p class="capture-excerpt"><code>{html.escape(excerpt)}</code></p>\n'
                '<p class="capture-label">Full output, scroll sideways for long lines</p>\n'
            )
        return (
            f'<figure class="capture capture-terminal" data-capture="{html.escape(identifier)}" '
            f'aria-label="{html.escape(alt)}">\n'
            f'{lead}<pre tabindex="0"><code>{body}</code></pre>\n'
            f"<figcaption>{html.escape(caption)}</figcaption>\n</figure>"
        )

    def command(self, identifier: str, fail) -> str:
        entry = self.commands.get(identifier)
        if entry is None:
            fail(f"unknown command '{identifier}'")
            return ""
        if entry.get("status") != "available":
            fail(f"command '{identifier}' is unavailable here")
            return ""
        return entry["run"]

    def available_blocks(self, text: str, report):
        branches = []
        for start, kind, block in blocks(text):
            if kind != "availability":
                if all(active for _, active, _ in branches):
                    yield start, kind, block
                continue
            action, identifiers = AVAILABILITY.fullmatch(block.strip()).groups()
            if identifiers is not None:
                names = identifiers.split()
                for name in names:
                    if name not in self.commands:
                        report(start - 1, block.strip(), f"unknown command '{name}'")
                active = all(self.commands.get(name, {}).get("status") == "available" for name in names)
                branches.append((start, active, False))
            elif not branches:
                report(start - 1, block.strip(), f"@{action} without @if-available")
            elif action == "endif":
                branches.pop()
            elif branches[-1][2]:
                report(start - 1, block.strip(), "second @else in @if-available")
            else:
                line, active, _ = branches[-1]
                branches[-1] = (line, not active, True)
        for line, _, _ in branches:
            report(line - 1, "@if-available", "@if-available without @endif")

    def expand(self, text: str, copy: bool, report, *, allow_include: bool = True) -> str:
        """Expands the tokens and `page:` links of page text.

        `report(line, needle, problem)` takes the line within `text`, counted from 0.
        """
        for match in SPELLED_COMMAND.finditer(text):
            words = " ".join(match[0].split())
            report(
                line_of(text, match.start()),
                match[0].split("\n")[0],
                f"'{words}' is spelled out; write it as @cmd(id)",
            )
        done = []
        for start, kind, block in self.available_blocks(text, report):
            if kind == "fence":
                done.append(block)
                continue
            if kind == "token":
                indent, token, identifier = BLOCK_TOKEN.match(block).groups()

                def fail(problem):
                    report(start - 1, block.strip(), problem)

                if token == "include":
                    if not allow_include:
                        fail("shared text cannot include other shared text")
                        continue
                    path = self.site / "content" / "shared" / f"{identifier}.md"
                    if not re.fullmatch(r"[a-z0-9-]+", identifier) or not path.is_file():
                        fail(f"unknown shared text '{identifier}'")
                        continue
                    body = self.expand(
                        path.read_text(encoding="utf-8").rstrip("\n"),
                        copy,
                        lambda line, _needle, problem: self.error(path, line + 1, problem),
                        allow_include=False,
                    )
                elif token == "cmd":
                    run = self.command(identifier, fail)
                    if not run:
                        continue
                    body = fenced(run, "sh")
                else:
                    body = f"\n{self.figure(token, identifier, copy, fail)}\n"
                done.append("\n".join(indent + line if line else "" for line in body.split("\n")))
                continue

            def inline(match):
                def fail(problem):
                    report(start - 1 + line_of(match.string, match.start()), match[0], problem)

                token, identifier = match.groups()
                if token == "include":
                    fail(f"@{token}({identifier}) must be alone on its line")
                    return match[0]
                known = self.commands if token == "cmd" else self.captures
                if identifier not in known:
                    fail(f"unknown {TOKEN_NOUNS[token]} '{identifier}'")
                elif token != "cmd":
                    fail(f"@{token}({identifier}) must be alone on its line")
                else:
                    run = self.command(identifier, fail)
                    return f"`{run}`" if run else ""
                return match[0]

            def link(match):
                def fail(problem):
                    report(start - 1 + line_of(match.string, match.start()), match[0], problem)

                return "](" + self.page_url(match[1], match[2] or "", copy, fail)

            block = outside_code(PAGE_LINK, block, link)
            done.append(outside_code(INLINE_TOKEN, block, inline))
        return "\n".join(done)

    def document(self, page: Page, copy: bool) -> str:
        """A repository document as page text: no title, GitHub anchors, links that resolve."""
        source = page.source.removeprefix("repo:")
        rendered = {
            p.source.removeprefix("repo:"): p for p in self.pages if p.source.startswith("repo:")
        }

        def target(match):
            url = match[2].strip("<>")
            if url.startswith(("#", "//")) or re.match(r"[A-Za-z][A-Za-z0-9+.-]*:", url):
                return match[0]
            path, mark, fragment = url.partition("#")
            if path.startswith("/"):
                path = path.lstrip("/")
            else:
                path = posixpath.join(posixpath.dirname(source), path)
            path = posixpath.normpath(path)
            if path in rendered:
                other = rendered[path]
                url = other.copy_url(self.base_url) if copy else other.url(self.base_url)
            else:
                url = f"{self.repo_url}/blob/main/{path}"
            return match[1] + url + mark + fragment

        done, used, titled = [], set(), False
        for _, kind, block in blocks(self.source_of(page).read_text(encoding="utf-8")):
            if kind == "heading":
                marks, title = HEADING.match(block).groups()
                slug = anchor(title, used)
                if marks == "#" and not titled:
                    titled = True
                    continue
                block = f"{marks} {outside_code(LINK_TARGET, title, target)}"
                if not copy:
                    block += f" {{#{slug}}}"
            elif kind != "fence":
                block = outside_code(LINK_TARGET, block, target)
            done.append(block)
        if intro := self.intros.get(page.id):
            manifest = self.site / "manifest.toml"

            def report(_line, needle, problem):
                lines = manifest.read_text(encoding="utf-8").split("\n")
                found = (number for number, line in enumerate(lines, 1) if needle in line)
                self.error(manifest, next(found, 1), problem)

            done.insert(0, self.expand(intro, copy, report) + "\n")
        return "\n".join(done)

    def body(self, page: Page, copy: bool) -> str:
        if page.source.startswith("repo:"):
            return self.document(page, copy)
        path = self.source_of(page)

        def report(line, _needle, problem):
            self.error(path, line + 1, problem)

        return self.expand(path.read_text(encoding="utf-8"), copy, report)

    def home(self) -> tuple[dict, str]:
        """The home page data for its template, and the body of its Markdown copy."""
        path = self.site / "data" / "home.toml"
        data = self.fill(self.read_toml(path))
        lines = path.read_text(encoding="utf-8").split("\n") if path.is_file() else []
        seen: collections.Counter = collections.Counter()

        # TOML parsing drops positions, so the line is found by searching the file again.
        def report(needle, problem, occurrence=None, keys=()):
            if keys:
                # A whole quoted value: "stat" is also part of "status", and ids repeat across keys.
                pattern = rf"([\"']){re.escape(needle)}\1"
            else:
                pattern = re.escape(needle) + (r"(?![\w-])" if re.search(r"[\w-]$", needle) else "")
            found = [
                number
                for number, key, line in toml_lines(lines)
                if (not keys or key in keys) and re.search(pattern, line)
            ]
            if occurrence is None:
                occurrence = seen[needle, problem]
                seen[needle, problem] += 1
            self.error(path, found[min(occurrence, len(found) - 1)] if found else 1, problem)

        def text(value):
            def field(copy):
                return self.expand(
                    value.strip("\n"), copy, lambda _, needle, problem: report(needle, problem)
                )

            before = dict(seen)
            page_text = field(False)
            # The copy meets the same mistakes again, so it has to count them from the same place.
            seen.clear()
            seen.update(before)
            return page_text, field(True)

        def command(identifier):
            return self.command(
                identifier,
                lambda problem: report(identifier, problem, keys=("commands",)),
            )

        def link(value):
            match = re.fullmatch(r"page:([^#]*)(#.*)?", value)
            if not match:
                return value, value
            return tuple(
                self.page_url(
                    match[1],
                    match[2] or "",
                    copy,
                    lambda problem: report(value, problem, 0, ("link",)),
                )
                for copy in (False, True)
            )

        page = {"hero": {}, "sections": [], "faq": []}
        copy: list[str] = []
        if not data:
            return page, ""
        # The page's words outside the sections. They stay out of the Markdown copy.
        if "words" in data:
            for needle, problem in word_problems(data["words"], WORDS, "words"):
                report(needle, problem)
            page["words"] = data["words"]
        hero = data.get("hero", {})
        for key in ("title", "lede", "action"):
            page["hero"][key], in_copy = text(hero.get(key, ""))
            copy.append(f"## {in_copy}" if key == "title" else in_copy)

        for section in data.get("section", []):
            title, title_copy = text(section.get("title", ""))
            body, body_copy = text(section.get("body", ""))
            entry = {"id": section.get("id", ""), "title": title, "body": body}
            copy += [f"## {title_copy}", body_copy]
            entry["items"] = []
            for item in section.get("item", []):
                item_title, item_title_copy = text(item.get("title", ""))
                item_body, item_body_copy = text(item.get("body", ""))
                url, url_copy = link(item.get("link", ""))
                entry["items"].append({"title": item_title, "body": item_body, "link": url})
                heading = f"[{item_title_copy}]({url_copy})" if url else item_title_copy
                copy += [f"### {heading}", item_body_copy]
            entry["commands"] = [
                run for name in section.get("commands", []) if (run := command(name))
            ]
            copy += [fenced(run, "sh") for run in entry["commands"]]
            entry["captures"] = []
            for name in section.get("captures", []):
                kind = "shot" if self.captures.get(name, {}).get("kind") == "image" else "capture"
                for in_copy in (False, True):
                    figure = self.figure(
                        kind, name, in_copy, lambda problem: report(name, problem, 0, ("captures",)),
                        disclose=True,
                    )
                    (copy if in_copy else entry["captures"]).append(figure)
            page["sections"].append(entry)

        if data.get("faq"):
            copy.append("## Questions")
        for faq in data.get("faq", []):
            question, question_copy = text(faq.get("question", ""))
            answer, answer_copy = text(faq.get("answer", ""))
            page["faq"].append({"question": question, "answer": answer})
            copy += [f"### {question_copy}", answer_copy]
        return page, "\n\n".join(part for part in copy if part)

    def breadcrumbs(self, page: Page) -> list[dict]:
        trail = sorted(
            (p for p in self.pages if page.path.startswith(p.path)), key=lambda p: len(p.path)
        )
        return [
            {"position": number, "name": p.nav, "url": p.url(self.base_url)}
            for number, p in enumerate(trail, 1)
        ]

    def front_matter(self, page: Page) -> str:
        source = self.source_of(page)
        if page.id == "home":
            source = self.site / "data" / "home.toml"

        def quoted(value):
            return json.dumps(value, ensure_ascii=False)

        return (
            "+++\n"
            f"title = {quoted(page.title)}\n"
            f"description = {quoted(page.description)}\n"
            "[extra]\n"
            f"id = {quoted(page.id)}\n"
            f"group = {quoted(page.group)}\n"
            f"nav = {quoted(page.nav)}\n"
            f"source_url = {quoted(f'{self.repo_url}/blob/main/{self.name(source)}')}\n"
            "+++\n"
        )

    def copy_static(self) -> None:
        static = self.out / "static"
        if (self.site / "static").is_dir():
            shutil.copytree(self.site / "static", static, dirs_exist_ok=True)
        for required in REQUIRED:
            if not (self.repo / required).is_file():
                self.errors.append(f"site: {required}: missing source file")
        for folder, target, patterns in (
            (FONTS, "fonts", ("*",)),
            (ICONS, "icons", ("*.svg", "*.png")),
        ):
            (static / target).mkdir(parents=True, exist_ok=True)
            for pattern in patterns:
                for source in (self.repo / folder).glob(pattern):
                    shutil.copy(source, static / target / source.name)

    def build(self) -> None:
        config = self.read_toml(self.site / "zola.toml")
        self.repo_url = config.get("extra", {}).get("repo", "").rstrip("/")
        self.load_manifest()
        self.commands = self.table(self.site / "data" / "commands.toml", "command")
        self.captures = self.table(
            self.site / "data" / "captures.toml", "capture", required=False
        )

        index = []
        for page in self.pages:
            if page.id == "home":
                data, in_copy = self.home()
                write(self.out / "data" / "home.json", json.dumps(data, ensure_ascii=False))
                body = ""
            else:
                body, in_copy = self.body(page, False), self.body(page, True)
            section = page.path == "/" or any(
                other.path != page.path and other.path.startswith(page.path)
                for other in self.pages
            )
            stem = page.path.strip("/")
            if section:
                target = self.out / "content" / stem / "_index.md"
            else:
                target = self.out / "content" / f"{stem}.md"
            write(target, self.front_matter(page) + body)
            write(
                page.copy_file(self.out / "copies"),
                f"# {page.title}\n\n> {page.description}\n\n{in_copy.strip()}\n",
            )
            index.append(dataclasses.asdict(page))

        write(
            self.out / "copies.json",
            json.dumps({"base_url": self.base_url, "pages": index}, ensure_ascii=False),
        )
        write(
            self.out / "data" / "site.json",
            json.dumps(
                {
                    "pages": [
                        {**dataclasses.asdict(p), "url": p.url(self.base_url)} for p in self.pages
                    ],
                    "crumbs": {p.id: self.breadcrumbs(p) for p in self.pages},
                },
                ensure_ascii=False,
            ),
        )
        shutil.copy(self.site / "zola.toml", self.out / "zola.toml")
        shutil.copytree(self.site / "templates", self.out / "templates", dirs_exist_ok=True)
        self.copy_static()


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("--site", "--repo", "--out"):
        parser.add_argument(name, required=True, type=lambda value: pathlib.Path(value).resolve())
    parser.add_argument("--base-url", required=True)
    args = parser.parse_args()

    stage = Stage(args.site, args.repo, args.out, args.base_url.rstrip("/") + "/")
    stage.build()
    for message in stage.errors:
        print(message, file=sys.stderr)
    return 1 if stage.errors else 0


if __name__ == "__main__":
    sys.exit(main())
