#!/usr/bin/env python3
"""Serve a prebuilt fixture gallery on loopback without a runtime proxy."""

import argparse
from functools import partial
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import urlsplit


class GalleryHandler(SimpleHTTPRequestHandler):
    def do_GET(self):
        url = urlsplit(self.path)
        if url.path.startswith(("/api/", "/ws")):
            self.send_error(404)
            return
        if url.path in ("/", "/index.html"):
            try:
                html = (Path(self.directory) / "index.html").read_bytes()
            except OSError:
                self.send_error(404)
                return
            html = html.replace(b"<html ", b'<html data-ui-gallery="1" ', 1)
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(html)))
            self.end_headers()
            self.wfile.write(html)
            return
        super().do_GET()

    def end_headers(self):
        self.send_header("Cache-Control", "no-store")
        super().end_headers()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--port", type=int, default=8117)
    parser.add_argument("--directory", required=True)
    args = parser.parse_args()
    handler = partial(GalleryHandler, directory=args.directory)
    ThreadingHTTPServer(("127.0.0.1", args.port), handler).serve_forever()


if __name__ == "__main__":
    main()
