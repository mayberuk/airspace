"""Convert recorded `aspc` terminal output to escaped markup and plain text.

usage: ansi.py RAW HTML_OUT TXT_OUT
"""

import html
import re
import sys
from pathlib import Path

# The palette indices of docs/identity.md. The 16-colour fallbacks are refused because the
# captures are recorded on a 256-colour terminal.
COLOURS = {
    151: "t-pass",
    114: "t-run",
    222: "t-wait",
    216: "t-pre",
    174: "t-fail",
    65: "t-idle",
    109: "t-cushion",
    245: "t-label",
}

CURSOR_MOVES = frozenset("ABCDEFGHf")

TOKEN = re.compile(
    r"\x1b\[(?P<params>[0-?]*)(?P<final>[@-~])"
    r"|(?P<escape>\x1b.?)"
    r"|(?P<control>[\x00-\x08\x0b\x0c\x0e-\x1f\x7f])"
    r"|(?P<newline>\n)"
    r"|(?P<text>[^\x00-\x08\x0a-\x1f\x7f]+)"
    r"|\r",
    re.DOTALL,
)


class AnsiError(ValueError):
    pass


def _style(sequence: str, params: str, colour: str, bold: bool) -> tuple[str, bool]:
    unknown = AnsiError(f"unknown escape sequence {sequence!r}")
    codes = params.split(";")
    while codes:
        code = codes.pop(0)
        if code in ("", "0"):
            colour, bold = "", False
        elif code == "1":
            bold = True
        elif code == "22":
            bold = False
        elif code == "39":
            colour = ""
        elif code == "38" and len(codes) >= 2 and codes[0] == "5" and codes[1].isdigit():
            index = int(codes[1])
            del codes[:2]
            if index not in COLOURS:
                raise AnsiError(f"unknown colour 38;5;{index}")
            colour = COLOURS[index]
        else:
            raise unknown
    return colour, bold


def _lines(raw: str) -> list[list[tuple[str, str]]]:
    lines: list[list[tuple[str, str]]] = [[]]
    colour, bold = "", False
    for token in TOKEN.finditer(raw):
        if token["final"]:
            params, final = token["params"], token["final"]
            if final == "m":
                colour, bold = _style(token[0], params, colour, bold)
            elif final not in CURSOR_MOVES or params.strip("0123456789;"):
                raise AnsiError(f"unknown escape sequence {token[0]!r}")
        elif token["escape"]:
            raise AnsiError(f"unknown escape sequence {token[0]!r}")
        elif token["control"]:
            raise AnsiError(f"unknown control character {token[0]!r}")
        elif token["newline"]:
            lines.append([])
        elif token["text"]:
            classes = " ".join(filter(None, (colour, "t-bold" if bold else "")))
            line = lines[-1]
            if line and line[-1][0] == classes:
                line[-1] = (classes, line[-1][1] + token["text"])
            else:
                line.append((classes, token["text"]))
    while lines and not "".join(text for _, text in lines[-1]).strip():
        lines.pop()
    return lines


def convert(raw: str) -> tuple[str, str]:
    """Return the markup and the plain text, or raise AnsiError naming what it cannot read."""
    markup, plain = [], []
    for line in _lines(raw):
        markup.append(
            "".join(
                f'<span class="{classes}">{html.escape(text)}</span>'
                if classes
                else html.escape(text)
                for classes, text in line
            )
            + "\n"
        )
        plain.append("".join(text for _, text in line) + "\n")
    return "".join(markup), "".join(plain)


def main(argv: list[str]) -> int:
    if len(argv) != 3:
        print("usage: ansi.py RAW HTML_OUT TXT_OUT", file=sys.stderr)
        return 2
    raw, html_out, text_out = map(Path, argv)
    try:
        markup, plain = convert(raw.read_bytes().decode())
    except (AnsiError, UnicodeDecodeError) as error:
        print(f"ansi: {error}", file=sys.stderr)
        return 1
    html_out.write_text(markup, encoding="utf-8")
    text_out.write_text(plain, encoding="utf-8")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
