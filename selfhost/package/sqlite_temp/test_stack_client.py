#!/usr/bin/env python3
"""Loopback client headers, cookies, socket ownership and deadline behaviour."""
from http.server import BaseHTTPRequestHandler, HTTPServer
import socket
import threading
import time
import unittest
from unittest.mock import patch

import stack_client as wire


class LoopbackClient(unittest.TestCase):
    def tearDown(self):
        self.assertFalse(any(row.name == 'sqlite-http-deadline' for row in threading.enumerate()))

    def test_request_sends_origin_host_and_replays_only_listed_cookies(self):
        seen = []
        class Cookies(BaseHTTPRequestHandler):
            def log_message(self, *_args):
                pass
            def do_POST(self):
                seen.append(dict(self.headers))
                self.send_response(204)
                self.send_header('Set-Cookie', 'saturn_operator=op; Path=/; HttpOnly')
                self.send_header('Set-Cookie', 'saturn_canvas_operator=child; Path=/c/x/api/v1')
                self.send_header('Set-Cookie', 'unlisted=leak; Path=/')
                self.send_header('Content-Length', '0'); self.end_headers()
        server = HTTPServer(('127.0.0.1', 0), Cookies)
        thread = threading.Thread(target=server.serve_forever); thread.start()
        try:
            connection = wire.Client('http://127.0.0.1:49321', connect_port=server.server_port,
                                     canvas=True)
            self.assertEqual(connection.request('POST', '/a', {})[0], 204)
            self.assertEqual(connection.request('POST', '/b', {})[0], 204)
        finally:
            server.shutdown(); thread.join(2); server.server_close()
        first, second = seen
        for headers in seen:
            self.assertEqual(headers['Host'], '127.0.0.1:49321')
            self.assertEqual(headers['Origin'], 'http://127.0.0.1:49321')
            self.assertEqual(headers['Sec-Fetch-Site'], 'same-origin')
        self.assertNotIn('Cookie', first)
        self.assertEqual(second['Cookie'], 'saturn_operator=op; saturn_canvas_operator=child')
        self.assertEqual(connection.cookie_attributes['saturn_canvas_operator']['path'], '/c/x/api/v1')
        self.assertEqual(connection.cookie_attributes['saturn_operator']['httponly'], True)
        self.assertNotIn('unlisted', connection.cookies)

    def test_actual_native_and_candidate_tcp_nodelay_match(self):
        with socket.socket() as listener:
            listener.bind(('127.0.0.1', 0)); listener.listen(2)
            port = listener.getsockname()[1]
            native = wire.http.client.HTTPConnection('127.0.0.1', port, timeout=.5)
            candidate = wire.LoopbackConnection(port, .5)
            try:
                native.connect(); candidate.connect()
                self.assertEqual(native.sock.getsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY), 1)
                self.assertEqual(candidate.owned_socket.getsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY), 1)
            finally:
                native.close(); candidate.close()
                if candidate.owned_socket is not None: candidate.owned_socket.close()

    def test_response_close_fault_still_closes_owned_socket_and_joins_watcher(self):
        class Okay(BaseHTTPRequestHandler):
            def log_message(self, *_args):
                pass
            def do_GET(self):
                self.send_response(200); self.send_header('Content-Length', '2'); self.end_headers()
                self.wfile.write(b'{}')
        server = HTTPServer(('127.0.0.1', 0), Okay)
        thread = threading.Thread(target=server.serve_forever); thread.start()
        created, factory = [], wire.LoopbackConnection
        original = wire.http.client.HTTPResponse.close
        def create(*args, **kwargs):
            value = factory(*args, **kwargs); created.append(value); return value
        def bad_close(response):
            original(response)
            raise OSError('injected-close')
        connection = wire.Client('http://127.0.0.1:49321', connect_port=server.server_port)
        try:
            with patch.object(wire, 'LoopbackConnection', side_effect=create), \
                    patch.object(wire.http.client.HTTPResponse, 'close', bad_close):
                with self.assertRaises(OSError): connection.request('GET', '/graph')
            self.assertIsNone(connection._active)
            self.assertEqual(created[0].owned_socket.fileno(), -1)
        finally:
            server.shutdown(); thread.join(2); server.server_close()

    def test_watcher_start_failure_has_no_http_or_unowned_socket(self):
        connection = wire.Client('http://127.0.0.1:49321')
        created, original = [], wire.LoopbackConnection
        def create(*args, **kwargs):
            owned = original(*args, **kwargs); created.append(owned); return owned
        with patch.object(wire, 'LoopbackConnection', side_effect=create), \
                patch.object(wire.threading.Thread, 'start', side_effect=RuntimeError('injected')):
            with self.assertRaises(RuntimeError):
                connection.request('GET', '/graph')
        self.assertEqual(len(created), 1)
        self.assertIsNone(created[0].owned_socket)
        self.assertIsNone(connection._active)

    def test_actual_trickle_response_respects_absolute_deadline(self):
        class Slow(BaseHTTPRequestHandler):
            def log_message(self, *_args):
                pass
            def do_GET(self):
                self.send_response(200); self.send_header('Content-Length', '100'); self.end_headers()
                try:
                    for _ in range(100):
                        self.wfile.write(b'x'); self.wfile.flush(); time.sleep(.03)
                except (BrokenPipeError, ConnectionResetError):
                    pass
        server = HTTPServer(('127.0.0.1', 0), Slow)
        thread = threading.Thread(target=server.serve_forever); thread.start()
        started = time.monotonic()
        try:
            connection = wire.Client('http://127.0.0.1:49321', connect_port=server.server_port,
                                       deadline=started + .15)
            with self.assertRaises(TimeoutError):
                connection.request('GET', '/graph')
            self.assertLess(time.monotonic() - started, 1.5)
        finally:
            server.shutdown(); thread.join(2); server.server_close()

if __name__ == '__main__':
    unittest.main()
