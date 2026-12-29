#!/usr/bin/env python3
"""Adapt and boot each shipped Caddy config against disposable upstreams."""
import base64
import copy
import hashlib
import http.client
import http.server
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import tempfile
import threading
import time
import unittest
import urllib.error
import urllib.request

ROOT = Path(__file__).resolve().parents[2]


def free_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


WS_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
SSE_FIRST_EVENT = b"event: test\ndata: ready\n\n"


def read_exact(stream, count):
    data = b""
    while len(data) < count:
        chunk = stream.read(count - len(data))
        if not chunk:
            raise RuntimeError("protocol stream closed before expected bytes")
        data += chunk
    return data


class Upstream(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def do_GET(self):
        self.server.seen.append(self.path)
        self.server.headers = self.headers
        if self.path in ("/api/v1/ws", "/c/x/api/v1/ws"):
            self.websocket()
        elif self.path in ("/api/events", "/c/x/api/events"):
            self.events()
        else:
            body = self.path.encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/plain")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    def websocket(self):
        try:
            key = self.headers["Sec-WebSocket-Key"]
            assert self.headers.get("Upgrade", "").lower() == "websocket"
            assert "upgrade" in self.headers.get("Connection", "").lower().split(", ")
            assert self.headers.get("Sec-WebSocket-Version") == "13"
            assert len(base64.b64decode(key, validate=True)) == 16
            self.send_response(101)
            self.send_header("Upgrade", "websocket")
            self.send_header("Connection", "Upgrade")
            self.send_header("Sec-WebSocket-Accept", base64.b64encode(
                hashlib.sha1((key + WS_GUID).encode()).digest()).decode())
            self.end_headers()
            self.wfile.flush()
            self.close_connection = True
            self.connection.settimeout(5)
            first, length = read_exact(self.rfile, 2)
            assert first == 0x81 and length & 0x80 and length & 0x7f < 126
            mask = read_exact(self.rfile, 4)
            payload = read_exact(self.rfile, length & 0x7f)
            decoded = bytes(value ^ mask[index % 4] for index, value in enumerate(payload))
            self.server.ws_received = decoded
            self.wfile.write(bytes((0x81, len(decoded))) + decoded)
            self.wfile.flush()
        except Exception as error:
            self.server.protocol_errors.append(repr(error))
            self.close_connection = True

    def events(self):
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Connection", "close")
        self.end_headers()
        try:
            self.wfile.write(SSE_FIRST_EVENT)
            self.wfile.flush()
            self.server.sse_started.set()
            # The client releases the upstream ONLY after receiving the event
            # through Caddy. EOF/Content-Length buffering cannot pass this gate.
            if not self.server.sse_release.wait(10):
                self.server.protocol_errors.append("SSE client did not receive first event before EOF")
        finally:
            self.server.sse_eof.set()
            self.close_connection = True

    def log_message(self, *_):
        pass


class CaddyBoundary(unittest.TestCase):
    def websocket_roundtrip(self, port, payload, upstream, path="/api/v1/ws"):
        key = base64.b64encode(os.urandom(16)).decode()
        with socket.create_connection(("127.0.0.1", port), timeout=2) as connection:
            connection.sendall((f"GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n"
                                f"Connection: Upgrade\r\nUpgrade: websocket\r\n"
                                f"Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {key}\r\n\r\n").encode())
            with connection.makefile("rb") as stream:
                status = stream.readline(8192)
                self.assertTrue(status.startswith(b"HTTP/1.1 101 "), status)
                headers = {}
                while True:
                    line = stream.readline(8192)
                    self.assertTrue(line, "WebSocket handshake EOF")
                    if line == b"\r\n":
                        break
                    name, value = line.decode().split(":", 1)
                    headers[name.lower()] = value.strip()
                self.assertEqual(headers.get("upgrade", "").lower(), "websocket")
                self.assertEqual(headers.get("connection", "").lower(), "upgrade")
                self.assertEqual(headers.get("sec-websocket-accept"), base64.b64encode(
                    hashlib.sha1((key + WS_GUID).encode()).digest()).decode())
                mask = os.urandom(4)
                masked = bytes(value ^ mask[index % 4] for index, value in enumerate(payload))
                connection.sendall(bytes((0x81, 0x80 | len(payload))) + mask + masked)
                first, length = read_exact(stream, 2)
                self.assertEqual(first, 0x81)
                self.assertEqual(length, len(payload))  # server frames must not be masked
                self.assertEqual(read_exact(stream, length), payload)
                self.assertEqual(upstream.ws_received, payload)
        self.assertEqual(upstream.protocol_errors, [])

    def streaming_event_before_eof(self, port, upstream, path="/api/events"):
        connection = http.client.HTTPConnection("127.0.0.1", port, timeout=2)
        response = None
        try:
            connection.request("GET", path)
            response = connection.getresponse()
            self.assertEqual(response.status, 200)
            self.assertIn("text/event-stream", response.getheader("Content-Type"))
            event = response.readline(8192) + response.readline(8192) + response.readline(8192)
            self.assertEqual(event, SSE_FIRST_EVENT)
            self.assertTrue(upstream.sse_started.is_set())
            self.assertFalse(upstream.sse_eof.is_set(), "first SSE event arrived only after upstream EOF")
            self.assertFalse(upstream.sse_release.is_set())
            upstream.sse_release.set()
            self.assertEqual(response.read(), b"")
            self.assertTrue(upstream.sse_eof.is_set())
            self.assertEqual(upstream.protocol_errors, [])
        finally:
            upstream.sse_release.set()
            if response is not None:
                response.close()
            connection.close()

    def test_effective_admin_disabled_and_real_routes(self):
        caddy = shutil.which("caddy")
        version = subprocess.check_output([caddy, "version"], text=True) if caddy else "none"
        if not version.startswith("v2.8.4 "):
            reason = (f"requires Caddy v2.8.4 on PATH, found {version.split()[0]}; "
                      "CI installs it with .github/scripts/install-test-caddy.sh")
            if "CI" in os.environ:
                self.fail(reason)
            self.skipTest(reason)
        for name in ("Caddyfile", "Caddyfile.prod", "docker/Caddyfile"):
            with self.subTest(config=name), tempfile.TemporaryDirectory() as temp:
                adapted = json.loads(subprocess.check_output(
                    [caddy, "adapt", "--adapter", "caddyfile", "--config", str(ROOT / name)],
                    stderr=subprocess.PIPE))
                self.assertIs(adapted.get("admin", {}).get("disabled"), True)
                api, viz, frontend, supervisor = [
                    http.server.ThreadingHTTPServer(("127.0.0.1", 0), Upstream) for _ in range(4)]
                servers = (api, viz, frontend, supervisor)
                for server in servers:
                    server.protocol_errors, server.ws_received, server.seen = [], None, []
                    server.sse_started, server.sse_release, server.sse_eof = (threading.Event() for _ in range(3))
                    threading.Thread(target=server.serve_forever, daemon=True).start()
                port, admin = free_port(), free_port()
                ports = {3000: api.server_port, 3100: viz.server_port, 8080: frontend.server_port,
                         3200: supervisor.server_port}
                public = Path(temp) / "public"
                public.mkdir()
                (public / "index.html").write_text("trusted static")
                (public / "sample.wasm").write_bytes(b"wasm")
                cfg = copy.deepcopy(adapted)

                def rewrite(value):
                    if isinstance(value, dict):
                        for key, item in value.items():
                            if key == "listen" and isinstance(item, list):
                                value[key] = [f"127.0.0.1:{port}"]
                            elif key == "dial" and item.startswith("localhost:"):
                                value[key] = f"127.0.0.1:{ports[int(item.split(':')[1])]}"
                            elif key == "root" and isinstance(item, str):
                                value[key] = str(public)
                            else:
                                rewrite(item)
                    elif isinstance(value, list):
                        for item in value:
                            rewrite(item)
                rewrite(cfg)
                cfg["admin"]["listen"] = f"127.0.0.1:{admin}"
                path = Path(temp) / "caddy.json"
                path.write_text(json.dumps(cfg))
                log = open(Path(temp) / "caddy.log", "w+")
                process = subprocess.Popen([caddy, "run", "--config", str(path)], stdout=log, stderr=log,
                                           env={**os.environ, "XDG_DATA_HOME": temp, "XDG_CONFIG_HOME": temp})
                try:
                    base = f"http://127.0.0.1:{port}"
                    deadline = time.monotonic() + 10
                    while True:
                        try:
                            urllib.request.urlopen(base + "/api/probe", timeout=1).close()
                            break
                        except (OSError, urllib.error.URLError):
                            if time.monotonic() >= deadline:
                                log.seek(0)
                                self.fail(log.read())
                            time.sleep(0.05)
                    routes = ("/api/probe", "/health") if name == "docker/Caddyfile" else ("/api/probe",)
                    for route in routes:
                        with urllib.request.urlopen(base + route, timeout=2) as response:
                            self.assertEqual(response.read(), route.encode())
                    with urllib.request.urlopen(urllib.request.Request(
                            base + "/api/v1/ws?app", headers={"Host": "app-1.localhost"}), timeout=2) as response:
                        self.assertEqual(response.read(), b"/api/v1/ws?app")
                    self.assertEqual((api.seen.pop(), viz.seen), ("/api/v1/ws?app", []))
                    self.websocket_roundtrip(port, ("boundary-" + name).encode(), viz)
                    self.streaming_event_before_eof(port, api)
                    with urllib.request.urlopen(base + "/", timeout=2) as response:
                        self.assertEqual(response.read(), b"/" if name == "Caddyfile" else b"trusted static")
                    if name != "Caddyfile":
                        with urllib.request.urlopen(base + "/sample.wasm", timeout=2) as response:
                            self.assertEqual(response.headers["Content-Type"], "application/wasm")
                    # Another canvas's API, webhooks, socket and health go to the
                    # supervisor with the path intact; its pages are the same SPA.
                    before = [list(server.seen) for server in (api, viz)]
                    canvas_routes = ("/c/x/api/probe", "/c/x/webhooks/hook", "/c/x/health")
                    for route in canvas_routes:
                        with urllib.request.urlopen(base + route, timeout=2) as response:
                            self.assertEqual(response.read(), route.encode())
                    self.websocket_roundtrip(port, ("canvas-" + name).encode(), supervisor, "/c/x/api/v1/ws")
                    self.streaming_event_before_eof(port, supervisor, "/c/x/api/events")
                    self.assertEqual(supervisor.seen, [*canvas_routes, "/c/x/api/v1/ws", "/c/x/api/events"])
                    self.assertEqual([server.seen for server in (api, viz)], before)
                    # A caller's forwarding claims are replaced on the canvas
                    # route exactly as on the default one.
                    spoof = {"X-Forwarded-For": "203.0.113.7", "X-Forwarded-Proto": "https",
                             "X-Forwarded-Host": "evil.example"}
                    arrived = []
                    for route, server in (("/api/probe", api), ("/c/x/api/probe", supervisor)):
                        with urllib.request.urlopen(urllib.request.Request(base + route, headers=spoof), timeout=2):
                            pass
                        arrived.append({key: server.headers.get_all(key) for key in spoof})
                        server.seen.pop()
                    self.assertEqual(arrived[1], arrived[0])
                    self.assertEqual(arrived[1], {"X-Forwarded-For": ["127.0.0.1"], "X-Forwarded-Proto": ["http"],
                                                  "X-Forwarded-Host": [f"127.0.0.1:{port}"]})
                    for route in ("/c/x/", "/c/x/health/more", "/c/x/ws", "/c/api/probe"):
                        with urllib.request.urlopen(base + route, timeout=2) as response:
                            self.assertEqual(response.read(), route.encode() if name == "Caddyfile" else b"trusted static")
                    self.assertEqual(len(supervisor.seen), 5)
                    for method, route in (("GET", "/config/"), ("POST", "/load"), ("POST", "/stop")):
                        with self.assertRaises(urllib.error.URLError):
                            urllib.request.urlopen(urllib.request.Request(
                                f"http://127.0.0.1:{admin}{route}", method=method), timeout=1)
                    result = subprocess.run([caddy, "reload", "--config", str(path),
                                             "--address", f"127.0.0.1:{admin}"], capture_output=True)
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIsNone(process.poll())
                    print(f"CADDY_BOUNDARY=PASS config={name} websocket=101-frame SSE=before-EOF canvas=supervisor admin=disabled", flush=True)
                finally:
                    process.terminate()
                    process.wait(timeout=10)
                    log.close()
                    for server in servers:
                        server.sse_release.set()
                        server.shutdown()
                        server.server_close()


if __name__ == "__main__":
    unittest.main(verbosity=2)
