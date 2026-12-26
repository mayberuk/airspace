import gzip
import http.client
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from urllib.parse import urlsplit

SERVE = Path(__file__).resolve().parents[1] / "tools" / "serve.py"

TEXT = b"<!doctype html><title>home</title>" + b"<p>airspace</p>" * 40
NOT_FOUND = b"<!doctype html><title>not found</title>"
SECRET = b"outside the served folder"


class ServeTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        tmp = tempfile.TemporaryDirectory()
        cls.addClassCleanup(tmp.cleanup)
        base = Path(tmp.name)
        root = base / "root"
        (root / "get-started").mkdir(parents=True)
        (root / "bare").mkdir()
        (base / "secret.txt").write_bytes(SECRET)
        # A sibling whose name starts with the root's: a string-prefix check would let it through.
        (base / "root-private").mkdir()
        (base / "root-private" / "secret.txt").write_bytes(SECRET)
        (root / "index.html").write_bytes(TEXT)
        (root / "404.html").write_bytes(NOT_FOUND)
        (root / "get-started" / "index.html").write_bytes(TEXT)
        for name in ("a.woff2", "a.webp", "a.svg", "a.md", "a.txt", "a.css"):
            (root / name).write_bytes(TEXT)
        os.symlink(base / "secret.txt", root / "leak.txt")
        (root / "linked").mkdir()
        os.symlink(base / "secret.txt", root / "linked" / "index.html")

        cls.server = subprocess.Popen(
            [sys.executable, "-B", str(SERVE), str(root), "--port", "0", "--prefix", "/airspace/"],
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
        )
        cls.addClassCleanup(cls.stop)
        cls.ready = cls.server.stdout.readline()
        cls.url = urlsplit(cls.ready.split()[-1])

    @classmethod
    def stop(cls):
        cls.server.terminate()
        cls.server.wait(timeout=10)
        cls.server.stdout.close()

    def get(self, path, method="GET", **headers):
        connection = http.client.HTTPConnection("127.0.0.1", self.url.port, timeout=10)
        self.addCleanup(connection.close)
        connection.request(method, path, headers={k.replace("_", "-"): v for k, v in headers.items()})
        response = connection.getresponse()
        return response, response.read()

    def test_ready_line_names_the_chosen_port_and_prefix(self):
        self.assertEqual(self.url.hostname, "127.0.0.1")
        self.assertGreater(self.url.port, 0)
        self.assertEqual(self.url.path, "/airspace/")

    def test_types(self):
        for path, expected in (
            ("/airspace/", "text/html; charset=utf-8"),
            ("/airspace/a.woff2", "font/woff2"),
            ("/airspace/a.webp", "image/webp"),
            ("/airspace/a.svg", "image/svg+xml"),
            ("/airspace/a.md", "text/markdown; charset=utf-8"),
            ("/airspace/a.txt", "text/plain; charset=utf-8"),
            ("/airspace/a.css", "text/css; charset=utf-8"),
        ):
            with self.subTest(path=path):
                response, body = self.get(path)
                self.assertEqual((response.status, response.getheader("Content-Type")), (200, expected))
                self.assertEqual(body, TEXT)

    def test_gzip_only_text_and_only_when_asked(self):
        for path, accept, compressed in (
            ("/airspace/", "gzip, deflate, br", True),
            ("/airspace/a.svg", "gzip", True),
            ("/airspace/a.md", "gzip", True),
            ("/airspace/", None, False),
            ("/airspace/", "br", False),
            ("/airspace/", "gzip;q=0", False),
            ("/airspace/a.woff2", "gzip", False),
            ("/airspace/a.webp", "gzip", False),
        ):
            with self.subTest(path=path, accept=accept):
                response, body = self.get(path, **({"Accept_Encoding": accept} if accept else {}))
                self.assertEqual(response.getheader("Content-Encoding"), "gzip" if compressed else None)
                self.assertEqual(int(response.getheader("Content-Length")), len(body))
                self.assertEqual(gzip.decompress(body) if compressed else body, TEXT)

    def test_head_sends_the_headers_without_a_body(self):
        response, body = self.get("/airspace/a.txt", method="HEAD")
        self.assertEqual((response.status, int(response.getheader("Content-Length")), body), (200, len(TEXT), b""))

    def test_missing_paths_answer_the_404_page(self):
        for path in (
            "/airspace/nope",
            "/airspace/nope/",
            "/airspace/bare/",
            "/airspace/a.txt/",
            "/elsewhere",
            "/favicon.ico",
            "/airspace/%00",
        ):
            with self.subTest(path=path):
                response, body = self.get(path)
                self.assertEqual((response.status, body), (404, NOT_FOUND))

    def test_redirects(self):
        for path, location in (
            ("/", "/airspace/"),
            ("/airspace", "/airspace/"),
            ("/airspace/get-started", "/airspace/get-started/"),
            ("/airspace/get-started?a=1", "/airspace/get-started/?a=1"),
        ):
            with self.subTest(path=path):
                response, _ = self.get(path)
                self.assertEqual((response.status, response.getheader("Location")), (301, location))

    def test_paths_leaving_the_root_answer_404(self):
        for path in (
            "/airspace/../secret.txt",
            "/airspace/%2e%2e/secret.txt",
            "/airspace/..%2fsecret.txt",
            "/airspace/get-started/../../secret.txt",
            "/airspace/../root-private/secret.txt",
            "/airspace/leak.txt",
            "/airspace/linked/",
            "/airspace//etc/hostname",
        ):
            with self.subTest(path=path):
                response, body = self.get(path)
                self.assertEqual((response.status, body), (404, NOT_FOUND))

    def test_a_root_that_is_not_a_folder_is_refused(self):
        result = subprocess.run(
            [sys.executable, "-B", str(SERVE), str(SERVE), "--port", "0", "--prefix", "/airspace/"],
            capture_output=True,
            text=True,
            timeout=10,
        )
        self.assertEqual(result.returncode, 2)
        self.assertIn("not a folder", result.stderr)


if __name__ == "__main__":
    unittest.main()
