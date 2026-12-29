"""Exercise the browser's local canvas handoff through the real native stack."""

import http.client
import http.cookiejar
import json
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import time
import urllib.error
import urllib.request


def verify(home):
    ports = [socket.socket() for _ in range(3)]
    for sock in ports:
        sock.bind(('127.0.0.1', 0))
    app, api, viz = [str(sock.getsockname()[1]) for sock in ports]
    origin = 'http://127.0.0.1:' + app
    env = dict(PATH=os.environ['PATH'], HOME=home, TMPDIR=home,
               XDG_CONFIG_HOME=home / 'config', XDG_RUNTIME_DIR=home / 'run',
               SATURN_MODE='native', SATURN_HOME=home / 'data', SATURN_NO_OPEN='1',
               SATURN_PORT=app, SATURN_NATIVE_API_PORT=api, SATURN_NATIVE_VIZ_PORT=viz,
               SATURN_NATIVE_BUNDLE=Path('bundle').resolve(), SATURN_CODEX_OAUTH='0')
    (home / 'run').mkdir(mode=0o700)
    jar = http.cookiejar.CookieJar()
    browser = urllib.request.build_opener(urllib.request.ProxyHandler({}),
        urllib.request.HTTPCookieProcessor(jar))

    def request(path, data=None):
        payload = json.dumps(data).encode() if data is not None else None
        req = urllib.request.Request(origin + path, payload,
            {'Origin': origin, 'Content-Type': 'application/json'})
        try:
            with browser.open(req, timeout=10) as r:
                return r.status, r.read()
        except urllib.error.HTTPError as e:
            return e.code, e.read()

    def handshake(path, cookies, sender=origin):
        connection = http.client.HTTPConnection('127.0.0.1', int(app), timeout=10)
        headers = {'Origin': sender, 'Connection': 'Upgrade', 'Upgrade': 'websocket',
                   'Sec-WebSocket-Version': '13', 'Sec-WebSocket-Key': 'c2F0dXJuLXNvY2tldC1rZXk='}
        if cookies:
            headers['Cookie'] = cookies
        connection.request('GET', path + '/api/v1/ws', headers=headers)
        status = connection.getresponse().status
        connection.close()
        return status

    def presence(path):
        # The jar scopes cookies by path, as a browser does.
        held = urllib.request.Request(origin + path + '/api/v1/ws')
        jar.add_cookie_header(held)
        cookies = held.get_header('Cookie')
        login = '; '.join(c for c in cookies.split('; ') if c.startswith('saturn_user='))
        assert login and login != cookies, path
        assert handshake(path, cookies) == 101, path
        assert handshake(path, cookies, 'http://localhost:1') == 403, path
        assert handshake(path, login) == 403, path
        assert handshake(path, None) == 401, path

    def launcher(command):
        subprocess.run(['target/debug/saturn-selfhost', command], env=env,
                       check=True, timeout=120)

    def ready(path):
        deadline = time.monotonic() + 60
        while True:
            status, body = request(path + '/health')
            if status == 200:
                assert body == b'ok', path
                return
            assert status in (404, 502, 503) and time.monotonic() < deadline, (path, status)
            time.sleep(.2)

    for sock in ports:
        sock.close()
    launcher('up')
    try:
        config, = home.rglob('secrets.env')
        values = dict(line.split('=', 1) for line in config.read_text().splitlines())
        token = values['SATURN_SELFHOST__OPERATOR_TOKEN']
        assert request('/api/v1/operator/session', {'token': token})[0] == 204
        request('/api/v1/login', {'display_name': 'Owner', 'existing': True})
        owner = json.loads(request('/api/v1/me')[1])['id']
        status, body = request('/api/v1/canvases', {'name': 'Second'})
        assert status == 201
        canvas = json.loads(body)
        path = canvas['path']
        assert path == '/c/' + canvas['id']
        ready(path)
        assert request(path + '/api/v1/me')[0] == 403
        assert request('/api/v1/operator/canvas-session', {'canvas_id': canvas['id']})[0] == 204
        assert json.loads(request(path + '/api/v1/me')[1])['id'] == owner
        assert request('/c/missing/api/v1/me')[0] == 404
        presence('')
        presence(path)
    finally:
        launcher('down')
    launcher('up')
    try:
        ready(path)
        assert json.loads(request(path + '/api/v1/me')[1])['id'] == owner
        assert json.loads(request('/api/v1/me')[1])['id'] == owner
    finally:
        launcher('down')


with tempfile.TemporaryDirectory() as scratch:
    verify(Path(scratch).resolve())
