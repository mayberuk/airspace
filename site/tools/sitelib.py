"""What the steps before and after Zola share."""

import dataclasses
import pathlib

GROUPS = {
    "home": "Home",
    "start": "Start",
    "use": "Use",
    "learn": "Learn",
    "reference": "Reference",
}


@dataclasses.dataclass(frozen=True)
class Page:
    id: str
    path: str
    source: str
    group: str
    nav: str
    title: str
    description: str

    def url(self, base_url: str) -> str:
        return base_url + self.path.lstrip("/")

    def copy_url(self, base_url: str) -> str:
        return self.url(base_url) + "index.md"

    def copy_file(self, root: pathlib.Path) -> pathlib.Path:
        return root / self.path.strip("/") / "index.md"


def write(path: pathlib.Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")
