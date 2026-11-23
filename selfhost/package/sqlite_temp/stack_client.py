#!/usr/bin/env python3
"""Isolated loopback client and guarded disposable operator capability read."""
import http.client
import errno
from http.cookies import SimpleCookie
import json
import os
from pathlib import Path
import re
import stat
import socket
import sys
import time
import threading
from urllib.parse import urlsplit


class SmokeFailure(Exception):
    pass


def require(value, stage):
    if not value:
        raise SmokeFailure(stage)


def operator_token(root, *, optional=False):
    root = Path(root).resolve(strict=True)
    if sys.platform == 'darwin':
        directory = root / 'home/Library/Application Support/saturn-selfhost'
    else:
        directory = root / 'config/saturn-selfhost'
    path = directory / 'secrets.env'
    require(root in path.parents, 'secret-outside-disposable-state')
    current = root
    for part in path.relative_to(root).parts:
        current = current / part
        require(not stat.S_ISLNK(current.lstat().st_mode), 'secret-symlink')
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC)
    try:
        info = os.fstat(fd)
        require(stat.S_ISREG(info.st_mode) and info.st_uid == os.getuid() and
                stat.S_IMODE(info.st_mode) == 0o600 and info.st_size < 16384, 'secret-permissions')
        with os.fdopen(fd, 'r') as file:
            fd = None
            values = [line.strip().split('=', 1)[1] for line in file
                      if line.startswith('SATURN_SELFHOST__OPERATOR_TOKEN=')]
        if optional and not values:
            return None
        require(len(values) == 1 and re.fullmatch(r'[0-9a-fA-F]{32,}', values[0]), 'secret-format')
        return values[0]
    finally:
        if fd is not None:
            os.close(fd)


class LoopbackConnection(http.client.HTTPConnection):
    def __init__(self, port, timeout, stopped):
        super().__init__('127.0.0.1', port, timeout=timeout)
        self.stopped, self.owned_socket = stopped, None

    def connect(self):
        self.sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self.owned_socket = self.sock
        self.sock.settimeout(self.timeout)
        if self.stopped():
            raise InterruptedError('operator-stop')
        self.sock.connect(('127.0.0.1', self.port))
        try:
            self.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        except OSError as error:
            if error.errno != errno.ENOPROTOOPT:
                raise


class Client:
    def __init__(self, origin, *, connect_port=None, deadline=None, stopped=lambda: False, canvas=False):
        url = urlsplit(origin)
        require(url.scheme == 'http' and url.hostname == '127.0.0.1' and url.port and
                url.path == '' and not url.query and not url.fragment and
                url.netloc == f'127.0.0.1:{url.port}',
                'non-loopback-origin')
        self.origin, self.port, self.cookies = origin, url.port, {}
        require(connect_port is None or type(connect_port) is int and 0 < connect_port < 65536, 'invalid-loopback-port')
        self.connect_port, self.deadline = connect_port or self.port, deadline
        self.host = url.netloc
        self.cookie_attributes = {}
        self.cookie_names = ('saturn_user', 'saturn_operator')
        if canvas:
            self.cookie_names += ('saturn_canvas_operator',)
        self.stopped, self._active = stopped, None

    def interrupt(self):
        connection = self._active
        if connection is not None and connection.owned_socket is not None:
            try:
                connection.owned_socket.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass

    def request(self, method, path, body=None, *, origin_header=True, extra_headers=None):
        payload = None if body is None else json.dumps(body).encode()
        headers = {} if payload is None else {'Content-Type': 'application/json'}
        if extra_headers:
            headers.update(extra_headers)
        return self.request_bytes(method, path, payload, origin_header=origin_header, extra_headers=headers)

    def request_bytes(self, method, path, payload=None, *, origin_header=True, extra_headers=None):
        if self.stopped():
            raise InterruptedError('operator-stop')
        headers = {'Host': self.host, 'Sec-Fetch-Site': 'same-origin'}
        if origin_header is not None:
            headers['Origin'] = self.origin if origin_header is True else origin_header
        if extra_headers:
            headers.update(extra_headers)
        if self.cookies:
            headers['Cookie'] = '; '.join(f'{key}={value}' for key, value in self.cookies.items())
        deadline = min(time.monotonic() + 180, self.deadline or float('inf'))
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise TimeoutError('request-deadline')
        connection = LoopbackConnection(self.connect_port, remaining, self.stopped)
        self._active = connection
        done = threading.Event()
        def watch():
            while not done.wait(.02):
                if self.stopped() or time.monotonic() >= deadline:
                    self.interrupt()
        watcher = threading.Thread(target=watch, name='sqlite-http-deadline')
        started = False
        response = None
        try:
            watcher.start()
            started = True
            if self.stopped():
                raise InterruptedError('operator-stop')
            connection.request(method, path, payload, headers)
            response = connection.getresponse()
            data = response.read(32 * 1024 * 1024 + 1)
            require(len(data) <= 32 * 1024 * 1024, 'response-too-large')
            if self.stopped():
                raise InterruptedError('operator-stop')
            if time.monotonic() >= deadline:
                raise TimeoutError('request-deadline')
            for key, value in response.getheaders():
                if key.lower() == 'set-cookie':
                    cookie = SimpleCookie(); cookie.load(value)
                    for name in self.cookie_names:
                        if name in cookie:
                            self.cookies[name] = cookie[name].coded_value
                            self.cookie_attributes[name] = {
                                key: cookie[name][key] for key in ('secure', 'httponly', 'path')
                            }
            return response.status, response.getheader('Content-Type', ''), data
        except (OSError, http.client.HTTPException):
            if self.stopped():
                raise InterruptedError('operator-stop') from None
            if time.monotonic() >= deadline:
                raise TimeoutError('request-deadline') from None
            raise
        finally:
            done.set()
            try:
                if response is not None:
                    response.close()
            finally:
                try:
                    connection.close()
                finally:
                    try:
                        if connection.owned_socket is not None:
                            connection.owned_socket.close()
                    finally:
                        try:
                            if started:
                                watcher.join(timeout=.5)
                                require(not watcher.is_alive(), 'owned-http-watcher-not-joined')
                        finally:
                            self._active = None

