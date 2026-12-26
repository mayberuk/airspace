"""Adds the Markdown copy of each page, llms.txt and llms-full.txt to the built site."""

import argparse
import json
import pathlib
import shutil
import sys

from sitelib import GROUPS, Page, write

PLATFORM_LIMITS = (
    "Linux only.",
    "The two services run as systemd user units and need systemd 254 or later.",
    "Where control group (cgroup) enforcement is not available, enforcement is advisory.",
    "By default memory decisions are recorded, not acted on.",
)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--stage", required=True, type=pathlib.Path)
    parser.add_argument("--out", required=True, type=pathlib.Path)
    args = parser.parse_args()

    staged = json.loads((args.stage / "copies.json").read_text(encoding="utf-8"))
    base_url = staged["base_url"]
    pages = [Page(**entry) for entry in staged["pages"]]

    unrendered = [
        page for page in pages if not page.copy_file(args.out).with_name("index.html").is_file()
    ]
    for page in unrendered:
        print(f"site: {page.path}: Zola wrote no page", file=sys.stderr)
    if unrendered:
        return 1

    full = []
    for page in pages:
        source = page.copy_file(args.stage / "copies")
        shutil.copyfile(source, page.copy_file(args.out))
        full.append(f"{page.url(base_url)}\n\n{source.read_text(encoding='utf-8')}")
    write(args.out / "llms-full.txt", "\n".join(full))

    description = next(page.description for page in pages if page.id == "home")
    lines = ["# airspace", "", f"> {description}", ""]
    lines += [f"- {limit}" for limit in PLATFORM_LIMITS]
    for group in dict.fromkeys(page.group for page in pages):
        lines += ["", f"## {GROUPS[group]}", ""]
        lines += [
            f"- [{page.title}]({page.copy_url(base_url)}): {page.description}"
            for page in pages
            if page.group == group
        ]
    write(args.out / "llms.txt", "\n".join(lines) + "\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
