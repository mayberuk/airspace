import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ANSI = Path(__file__).resolve().parent.parent / "captures" / "ansi.py"
sys.path.insert(0, str(ANSI.parent))

import ansi

# The "Terminal colours" table of docs/identity.md.
PALETTE = [
    ("passed", 151, "t-pass"),
    ("running", 114, "t-run"),
    ("waiting", 222, "t-wait"),
    ("preempted", 216, "t-pre"),
    ("failed", 174, "t-fail"),
    ("idle", 65, "t-idle"),
    ("memory cushion", 109, "t-cushion"),
    ("labels", 245, "t-label"),
]


class ConvertTest(unittest.TestCase):
    def test_each_palette_index_becomes_its_class(self):
        for state, index, name in PALETTE:
            with self.subTest(state):
                html, text = ansi.convert(f"a \x1b[38;5;{index}mx\x1b[39m b\n")
                self.assertEqual(html, f'a <span class="{name}">x</span> b\n')
                self.assertEqual(text, "a x b\n")

    def test_styles(self):
        cases = [
            ("bold until 22", "\x1b[1mA\x1b[22mB", '<span class="t-bold">A</span>B'),
            ("reset with 0", "\x1b[1;38;5;114mA\x1b[0mB", '<span class="t-run t-bold">A</span>B'),
            ("reset with no parameter", "\x1b[38;5;174mA\x1b[mB", '<span class="t-fail">A</span>B'),
            (
                "colour ends inside bold",
                "\x1b[1mA\x1b[38;5;222mB\x1b[39mC\x1b[0mD",
                '<span class="t-bold">A</span><span class="t-wait t-bold">B</span>'
                '<span class="t-bold">C</span>D',
            ),
            (
                "bold ends inside colour",
                "\x1b[38;5;151mA\x1b[1mB\x1b[22mC\x1b[39m",
                '<span class="t-pass">A</span><span class="t-pass t-bold">B</span>'
                '<span class="t-pass">C</span>',
            ),
            (
                "one colour replaces another",
                "\x1b[38;5;114mA\x1b[38;5;174mB\x1b[39m",
                '<span class="t-run">A</span><span class="t-fail">B</span>',
            ),
            (
                "a span ends at the line end",
                "\x1b[38;5;245mA\nB\x1b[39m",
                '<span class="t-label">A</span>\n<span class="t-label">B</span>',
            ),
        ]
        for name, raw, expected in cases:
            with self.subTest(name):
                self.assertEqual(ansi.convert(raw)[0], expected + "\n")

    def test_html_is_escaped_and_text_is_not(self):
        html, text = ansi.convert("\x1b[38;5;114m<a href=\"x\">&'\x1b[39m\n")
        self.assertEqual(
            html, '<span class="t-run">&lt;a href=&quot;x&quot;&gt;&amp;&#x27;</span>\n'
        )
        self.assertEqual(text, "<a href=\"x\">&'\n")

    def test_wide_glyphs_are_kept_whole(self):
        html, text = ansi.convert("\x1b[38;5;151m✓\x1b[39m 漢字 🛰️ ■┃\n")
        self.assertEqual(html, '<span class="t-pass">✓</span> 漢字 🛰️ ■┃\n')
        self.assertEqual(text, "✓ 漢字 🛰️ ■┃\n")

    def test_carriage_returns_cursor_movement_and_trailing_blank_lines_are_dropped(self):
        moves = "".join(f"\x1b[2{final}" for final in "ABCDEFGHf")
        html, text = ansi.convert(f"one\r\n\r\n{moves}two\r\n  \r\n\x1b[38;5;65m \x1b[39m\r\n\r\n")
        self.assertEqual(html, "one\n\ntwo\n")
        self.assertEqual(text, "one\n\ntwo\n")

    def test_unknown_input_is_refused_and_named(self):
        cases = [
            ("blink", "\x1b[5m", r"escape sequence '\x1b[5m'"),
            ("16-colour code", "\x1b[32m", r"escape sequence '\x1b[32m'"),
            ("background", "\x1b[48;5;114m", r"escape sequence '\x1b[48;5;114m'"),
            ("palette index outside the table", "\x1b[38;5;200m", "colour 38;5;200"),
            ("true colour", "\x1b[38;2;1;2;3m", r"escape sequence '\x1b[38;2;1;2;3m'"),
            ("erase line", "\x1b[2K", r"escape sequence '\x1b[2K'"),
            ("cursor visibility", "\x1b[?25l", r"escape sequence '\x1b[?25l'"),
            ("private cursor movement", "\x1b[?1A", r"escape sequence '\x1b[?1A'"),
            ("window title", "\x1b]0;t\x07", r"escape sequence '\x1b]'"),
            ("cut off", "\x1b[38;5\n", r"escape sequence '\x1b['"),
            ("backspace", "\x08", r"control character '\x08'"),
        ]
        for name, raw, named in cases:
            with self.subTest(name):
                with self.assertRaises(ansi.AnsiError) as raised:
                    ansi.convert(f"a{raw}b\n")
                self.assertEqual(str(raised.exception), f"unknown {named}")


class CommandTest(unittest.TestCase):
    def run_ansi(self, raw):
        folder = Path(tempfile.mkdtemp())
        (folder / "raw").write_bytes(raw)
        done = subprocess.run(
            [sys.executable, "-B", ANSI, folder / "raw", folder / "out.html", folder / "out.txt"],
            capture_output=True,
            text=True,
        )
        return done, folder

    def test_writes_the_markup_and_the_plain_text(self):
        done, folder = self.run_ansi(b"\x1b[38;5;222mwait\x1b[39m\r\n")
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(
            (folder / "out.html").read_text(), '<span class="t-wait">wait</span>\n'
        )
        self.assertEqual((folder / "out.txt").read_text(), "wait\n")

    def test_exits_1_names_the_sequence_and_writes_nothing(self):
        done, folder = self.run_ansi(b"ok\x1b[7m\r\n")
        self.assertEqual(done.returncode, 1)
        self.assertEqual(done.stderr, "ansi: unknown escape sequence '\\x1b[7m'\n")
        self.assertEqual(sorted(path.name for path in folder.iterdir()), ["raw"])


if __name__ == "__main__":
    unittest.main()
