"""Exercise the signed Mac bundle against a disposable local canvas."""

import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import os
from pathlib import Path
import subprocess
import sys
import tarfile
import threading


class Canvas(BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path not in ("/", "/preview") and not self.path.startswith("/?scene-window="):
            self.send_error(404)
            return
        self.send_response(200)
        self.send_header("Content-Type", "text/html")
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        if self.path == "/preview":
            self.wfile.write(b"<title>Sign in</title><input type=password>")
            self.wfile.write(b"<script>parent.postMessage('preview', '*')</script>")
            return
        self.wfile.write((Path(__file__).parent.parent / "window-scene.html").read_bytes())
        if self.path.startswith("/?scene-window="):
            return
        self.wfile.write(b'''<a id="connect" target="_blank" rel="noopener noreferrer"
            href="/c/team_1-/api/v1/mcp/oauth/launch">Connect</a><script>
            document.getElementById('connect').hash = 'ab09'.repeat(16);
            let title = 'No authorization';
            if (location.hash === '#operator=' + 'a'.repeat(64)) {
                document.cookie = 'fixture=local; SameSite=Strict; Path=/';
                history.replaceState(null, '', '/');
                title = 'Authorized';
            } else if (!location.hash && document.cookie.includes('fixture=local')) {
                title = 'Shared';
            }
            document.title = title + ' awaiting preview';
            const frame = document.createElement('iframe');
            frame.src = 'http://localhost:PORT/preview';
            onmessage = event => {
                if (event.source === frame.contentWindow && event.data === 'preview') document.title = title;
            };
            document.body.append(frame);
        </script>'''.replace(b'PORT', str(preview.server_port).encode()))


root = Path(sys.argv[1])
executable = "libexec/Saturn.app/Contents/MacOS/Saturn"
release = root / "release" / executable
launcher = root / "release/bin/saturn"
launcher.parent.mkdir()
launcher.write_text('#!/bin/sh\ntest "$#" = 0 && echo LAUNCHED\n')
launcher.chmod(0o700)
dock_launcher = root / "test/bin/saturn"
dock_launcher.parent.mkdir()
dock_launcher.write_text('#!/bin/sh\ntest "$#" = 0 && echo LAUNCHED && echo DOCK > "$0.started"\n')
dock_launcher.chmod(0o700)
# The installer copies the app to ~/Applications, away from its launcher.
package = Path(__file__).parent.parent
home, dist, shim = (root / name for name in ("home", "dist", "shim"))
for path, body in [(root / "installed", 'test "$*" = --version || { test "$#$SATURN_FROM_APP" = 01 && echo INSTALLED; }'),
                   (home / "bin/saturn", "echo UNRELATED"),
                   (shim / "curl", 'while [ $# -gt 1 ]; do [ "$1" = -o ] && out=$2; shift; done\n'
                                   f'exec cp "{dist}/${{1##*/}}" "$out"')]:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(f"#!/bin/sh\n{body}\n")
    path.chmod(0o700)
dist.mkdir()
archive = dist / "saturn-aarch64-apple.tar.gz"
with tarfile.open(archive, "w:gz") as tar:
    tar.add(package / "AppRun-macos", "saturn/AppRun")
    tar.add(root / "installed", "saturn/bin/saturn")
    tar.add(root / "release/libexec", "saturn/libexec")
(dist / "SHA256SUMS").write_text(f"{hashlib.sha256(archive.read_bytes()).hexdigest()}  {archive.name}\n")
env = {**os.environ, "HOME": str(home), "CFFIXED_USER_HOME": str(home), "PATH": f"{shim}:{os.environ['PATH']}"}
subprocess.run(["/bin/bash", package / "install.sh"], env=env, timeout=60, check=True)
copied = home / "Applications/Saturn.app/Contents/MacOS/Saturn"
assert subprocess.check_output([copied], env=env, timeout=10) == b"INSTALLED\n"
assert subprocess.check_output([release], env=env, timeout=10) == b"LAUNCHED\n"
for invalid in ["https://localhost:8080", "http://localhost:8080@invalid.example",
                "http://localhost:0", "http://localhost:99999", "http://localhost:80/path"]:
    result = subprocess.run([release, "--window"], input=f"{invalid}#operator={'a'*64}\n",
                            text=True, capture_output=True, timeout=10)
    assert result.returncode == 2 and not result.stdout

with ThreadingHTTPServer(("127.0.0.1", 0), Canvas) as server, \
        ThreadingHTTPServer(("127.0.0.1", 0), Canvas) as preview:
    threading.Thread(target=preview.serve_forever, daemon=True).start()
    threading.Thread(target=server.serve_forever, daemon=True).start()
    url = f"http://localhost:{server.server_port}#operator={'a'*64}\n"
    result = subprocess.run([root / "test" / executable, "--window", release], input=url,
                            text=True, stdout=subprocess.PIPE, timeout=60, check=True)
    assert result.stdout == "READY\n"
    assert dock_launcher.with_suffix(".started").read_text() == "DOCK\n"
    server.shutdown()
    preview.shutdown()
