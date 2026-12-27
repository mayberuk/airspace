"""Serve a built site on 127.0.0.1 the way GitHub Pages would."""

import argparse
import gzip
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import unquote, urlsplit

# The host's MIME database differs between machines, so the types are spelled out.
TYPES = {
    ".css": "text/css; charset=utf-8",
    ".html": "text/html; charset=utf-8",
    ".ico": "image/x-icon",
    ".js": "text/javascript; charset=utf-8",
    ".json": "application/json; charset=utf-8",
    ".md": "text/markdown; charset=utf-8",
    ".png": "image/png",
    ".svg": "image/svg+xml",
    ".txt": "text/plain; charset=utf-8",
    ".webmanifest": "application/manifest+json",
    ".webp": "image/webp",
    ".woff2": "font/woff2",
    ".xml": "application/xml; charset=utf-8",
}


def compressible(content_type):
    return content_type.startswith(("text/", "application/", "image/svg"))


def accepts_gzip(header):
    for offer in header.split(","):
        name, _, weight = offer.partition(";")
        if name.strip().lower() == "gzip":
            return weight.replace(" ", "") not in ("q=0", "q=0.0", "q=0.00", "q=0.000")
    return False


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    root: Path
    prefix: str

    def do_GET(self):
        url = urlsplit(self.path)
        if url.path == "/" != self.prefix or url.path + "/" == self.prefix:
            return self.redirect(self.prefix, url.query)
        if not url.path.startswith(self.prefix):
            return self.not_found()
        target = self.inside_root(unquote(url.path[len(self.prefix) :]))
        if target is None:
            return self.not_found()
        if target.is_dir():
            if not url.path.endswith("/"):
                return self.redirect(url.path + "/", url.query)
            target = self.inside_root(str(target / "index.html"))
        elif url.path.endswith("/"):
            return self.not_found()
        if target is None or not target.is_file():
            return self.not_found()
        self.send(200, target)

    do_HEAD = do_GET

    def inside_root(self, relative):
        """Return the resolved path, or None when it is not inside the served folder."""
        try:
            target = (self.root / relative).resolve()
        except (OSError, ValueError):
            return None
        return target if target.is_relative_to(self.root) else None

    def redirect(self, path, query):
        self.send_response(301)
        self.send_header("Location", f"{path}?{query}" if query else path)
        self.send_header("Content-Length", "0")
        self.end_headers()

    def not_found(self):
        page = self.inside_root("404.html")
        self.send(404, page if page and page.is_file() else None)

    def send(self, status, file):
        body = file.read_bytes() if file else b"not found\n"
        content_type = TYPES.get(file.suffix, "application/octet-stream") if file else TYPES[".txt"]
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        if compressible(content_type):
            self.send_header("Vary", "Accept-Encoding")
            if accepts_gzip(self.headers.get("Accept-Encoding", "")):
                body = gzip.compress(body)
                self.send_header("Content-Encoding", "gzip")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(body)

    def log_request(self, code="-", size="-"):
        pass


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=Path)
    parser.add_argument("--port", type=int, required=True, help="0 picks a free port")
    parser.add_argument("--prefix", default="/", help="URL path the folder is served under")
    args = parser.parse_args(argv)
    if not args.root.is_dir():
        parser.error(f"{args.root} is not a folder")

    Handler.root = args.root.resolve()
    Handler.prefix = f"/{args.prefix.strip('/')}/".replace("//", "/")
    try:
        server = ThreadingHTTPServer(("127.0.0.1", args.port), Handler)
    except (OSError, OverflowError) as error:
        print(f"serve: cannot listen on port {args.port}: {error}", file=sys.stderr)
        return 1
    with server:
        print(f"serving {Handler.root} at http://127.0.0.1:{server.server_port}{Handler.prefix}", flush=True)
        try:
            server.serve_forever()
        except KeyboardInterrupt:
            pass
    return 0


if __name__ == "__main__":
    sys.exit(main())
