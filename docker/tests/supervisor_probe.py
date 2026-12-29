#!/usr/bin/env python3
"""The packaged stack with the canvas supervisor: real runtimes behind `/c/{id}`.

Boots the tenant entrypoint as shipped (default runtime on :3000, supervisor on
:3200), creates two canvases through the default API and drives them through
the supervisor's router. The viz server is a stand-in that completes a
WebSocket handshake and names the canvas it was started for.
"""
import base64
import hashlib
import http.client
from http.cookies import SimpleCookie
import json
import os
import secrets
import signal
import socket
import subprocess
import threading
import time
from pathlib import Path

DEFAULT, ROUTER = 3000, 3200
CANVASES = Path('/data/canvases')
WS_GUID = '258EAFA5-E914-47DA-95CA-C5AB0DC85B11'
TOKEN = secrets.token_hex(32)
OPERATOR = 'saturn_operator'
TOML = '''[api]
host = "127.0.0.1"
[dispatcher]
poll_interval_ms = 50
idle_timeout_secs = 86400
[tools.bash]
user = "agent"
[workspace]
enabled = true
'''
VIZ = r'''#!/usr/bin/python3
import base64, hashlib, os, socketserver
host, port = os.environ['VIZ_SERVER_BIND'].rsplit(':', 1)
class Handler(socketserver.StreamRequestHandler):
    def handle(self):
        request, headers = self.rfile.readline().split(), {}
        while (line := self.rfile.readline()) not in (b'\r\n', b''):
            name, value = line.decode().split(':', 1)
            headers[name.lower()] = value.strip()
        key = headers.get('sec-websocket-key')
        if len(request) < 2 or request[1] != b'/api/v1/ws' or key is None:
            self.wfile.write(b'HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n')
            return
        accept = base64.b64encode(hashlib.sha1((key + '%s').encode()).digest()).decode()
        self.wfile.write(('HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n'
                          'Sec-WebSocket-Accept: ' + accept + '\r\n\r\n').encode())
        payload = os.environ['VIZ_DB_PATH'].encode()
        self.wfile.write(bytes((0x81, len(payload))) + payload)
class Server(socketserver.ThreadingTCPServer):
    allow_reuse_address = True
    daemon_threads = True
Server((host, int(port)), Handler).serve_forever()
''' % WS_GUID


def wait(ready, what, seconds=60):
    deadline = time.monotonic() + seconds
    while not ready():
        assert time.monotonic() < deadline, f'timed out: {what}'
        time.sleep(0.25)


def processes():
    """pid -> (executable, environment) of every process we may inspect."""
    found = {}
    for pid in filter(str.isdigit, os.listdir('/proc')):
        try:
            env = dict(item.split('=', 1) for item in Path(f'/proc/{pid}/environ').read_bytes().decode(
                errors='replace').split('\0') if '=' in item)
            found[int(pid)] = (os.readlink(f'/proc/{pid}/exe'), env)
        except OSError:
            pass
    return found


def in_groups(groups):
    """Every live pid in one of `groups`, readable environment or not.

    A zombie is not alive: it holds nothing and only waits for its parent,
    which in this harness is a `sleep` that never reaps what it inherits.
    """
    found = []
    for pid in map(int, filter(str.isdigit, os.listdir('/proc'))):
        try:
            if os.getpgid(pid) in groups and describe(pid)[2] != 'Z':
                found.append(pid)
        except (OSError, IndexError):
            pass
    return found


def describe(pid):
    """(pid, name, state, parent, group) from /proc/{pid}/stat."""
    stat = Path(f'/proc/{pid}/stat').read_text()
    fields = stat.rsplit(')', 1)[1].split()
    return pid, stat.split('(', 1)[1].rsplit(')', 1)[0], fields[0], int(fields[1]), int(fields[2])


def described(pids):
    found = []
    for pid in pids:
        try:
            found.append(describe(pid))
        except (OSError, IndexError):
            pass
    return found


def comm(pid):
    try:
        return Path(f'/proc/{pid}/comm').read_text().strip()
    except OSError:
        return None


def of_canvas(canvas=None):
    """Pids started for `canvas`, or for any supervised canvas."""
    return [pid for pid, (_, env) in processes().items()
            if env.get('SATURN_PATHS__DATA_ROOT', '').startswith(f'{CANVASES}/')
            and canvas in (None, env.get('SATURN_PATHS__CANVAS_ID'))]


class Client:
    """One browser: a cookie jar used against the default runtime and the router."""

    def __init__(self):
        self.cookies = {}
        # A browser keeps same-named operator grants on separate canvas API
        # paths. Track origin as well, since this probe also calls separate ports.
        self.grants = {}

    def cookie(self, port, request_path):
        path = request_path.split('?', 1)[0]
        applicable = [(scope, value) for (origin, scope), value in self.grants.items()
                      if origin == port and (path == scope or path.startswith(scope + '/'))]
        held = dict(self.cookies)
        if applicable:
            _, value = max(applicable, key=lambda grant: len(grant[0]))
            held[OPERATOR] = value
        return '; '.join(f'{name}={value}' for name, value in held.items())

    def session(self):
        """The login alone, without any operator grant."""
        assert self.cookies and OPERATOR not in self.cookies, self.cookies.keys()
        return '; '.join(f'{name}={value}' for name, value in self.cookies.items())

    def call(self, port, method, path, body=None, cookies=True):
        connection = http.client.HTTPConnection('127.0.0.1', port, timeout=30)
        headers = {}
        if cookies and (cookie := self.cookie(port, path)):
            headers['Cookie'] = cookie
        if method != 'GET':
            headers.update({'Content-Type': 'application/json', 'Origin': f'http://127.0.0.1:{port}'})
        try:
            connection.request(method, path, None if body is None else json.dumps(body), headers)
            response = connection.getresponse()
            return response, response.read()
        finally:
            connection.close()

    def status(self, port, path, **kwargs):
        try:
            return self.call(port, 'GET', path, **kwargs)[0].status
        except OSError:
            return None

    def json(self, port, method, path, body=None):
        response, raw = self.call(port, method, path, body)
        assert response.status < 300, (port, method, path, response.status, raw[:300])
        for header in response.headers.get_all('Set-Cookie') or []:
            name, value = header.split(';')[0].split('=', 1)
            if name == OPERATOR:
                parsed = SimpleCookie(header)[OPERATOR]
                scope = parsed['path']
                assert scope.startswith('/') and not scope.endswith('/'), scope
                self.grants[port, scope] = value
            else:
                self.cookies[name] = value
        return json.loads(raw) if raw else None


def status_of(client):
    return {canvas['id']: canvas for canvas in client.json(ROUTER, 'GET', '/internal/status')}


def websocket(path, cookie, origin=f'http://127.0.0.1:{ROUTER}'):
    """Open `path` on the router as a browser would; the status and, on 101, the first text frame."""
    key = base64.b64encode(os.urandom(16)).decode()
    with socket.create_connection(('127.0.0.1', ROUTER), timeout=10) as connection:
        connection.sendall((f'GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{ROUTER}\r\nConnection: Upgrade\r\n'
                            f'Upgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {key}\r\n'
                            f'Origin: {origin}\r\nSec-Fetch-Site: same-origin\r\nSec-Fetch-Mode: websocket\r\n'
                            + (f'Cookie: {cookie}\r\n' if cookie else '') + '\r\n').encode())
        with connection.makefile('rb') as stream:
            status = int(stream.readline().split()[1])
            headers = {}
            while (line := stream.readline()) not in (b'\r\n', b''):
                name, value = line.decode().split(':', 1)
                headers[name.lower()] = value.strip()
            if status != 101:
                return status, None
            assert headers['sec-websocket-accept'] == base64.b64encode(
                hashlib.sha1((key + WS_GUID).encode()).digest()).decode()
            first, length = stream.read(2)
            assert first == 0x81 and length < 126, (first, length)
            return status, stream.read(length).decode()


def first_event(client, canvas):
    """An event caused after the stream opened arrives while the stream stays open."""
    api = f'/c/{canvas}/api/v1'
    connection = http.client.HTTPConnection('127.0.0.1', ROUTER, timeout=30)
    connection.request('GET', f'{api}/events', headers={
        'Cookie': client.cookie(ROUTER, f'{api}/events')})
    response = connection.getresponse()
    assert response.status == 200 and 'text/event-stream' in response.getheader('Content-Type'), response.status
    lines = []

    def pump():
        try:
            for line in response:
                lines.append(line.decode(errors='replace'))
        except (OSError, http.client.HTTPException, AttributeError, ValueError):
            pass  # closed under us when the probe is done with the stream
        lines.append(None)
    threading.Thread(target=pump, daemon=True).start()
    agent = client.json(ROUTER, 'POST', f'{api}/agents', {'title': f'probe-{canvas}'})['id']
    wait(lambda: any(line and agent in line for line in lines), f'{canvas} event through the router', 30)
    assert None not in lines, 'the event arrived only when the stream closed'
    connection.close()
    return agent


def main():
    Path('/app').mkdir(exist_ok=True)
    Path('/app/saturn.toml').write_text(TOML)
    Path('/usr/local/bin/saturn-app-server').write_text(VIZ)
    env = {'PATH': os.environ['PATH'], 'ROLE': 'tenant', 'SATURN_SELFHOST__MANAGED_VM': 'true',
           'SATURN_SELFHOST__OPERATOR_TOKEN': TOKEN, 'SATURN_SESSION__SECRET': secrets.token_hex(32),
           'SATURN_CREDENTIALS__KEY': secrets.token_hex(32)}
    log = open('/tmp/supervisor-stack.log', 'wb')
    stack = subprocess.Popen(['/usr/local/bin/entrypoint.sh'], env=env, stdout=log, stderr=log,
                             start_new_session=True)
    client = Client()
    try:
        wait(lambda: stack.poll() is None and client.status(DEFAULT, '/health') == 200, 'default runtime', 300)
        wait(lambda: client.status(ROUTER, '/internal/status') == 200, 'supervisor')

        # A single-canvas install: the supervisor idles and the default is as before.
        client.json(DEFAULT, 'POST', '/api/v1/login', {'display_name': 'probe', 'existing': True})
        client.json(DEFAULT, 'POST', '/api/v1/operator/session', {'token': TOKEN})
        me = client.json(DEFAULT, 'GET', '/api/v1/me')
        time.sleep(3)  # several registry polls
        assert status_of(client) == {} and not of_canvas()
        # The keeper takes the volume lease before launching a router, even
        # with an empty registry. No child or quarantine root is created.
        assert {path.name for path in CANVASES.iterdir()} == {'.supervisor'}
        assert (CANVASES / '.supervisor').stat().st_mode & 0o777 == 0o700
        assert [c['id'] for c in client.json(DEFAULT, 'GET', '/api/v1/canvases')] == ['default']
        assert client.status(DEFAULT, '/health') == 200 and client.json(DEFAULT, 'GET', '/api/v1/me') == me
        assert client.status(ROUTER, '/c/nothere/health') == 404

        # Two canvases created through the default API come up behind the router.
        created = [client.json(DEFAULT, 'POST', '/api/v1/canvases', {'name': name}) for name in ('one', 'two')]
        x, y = (canvas['id'] for canvas in created)
        assert x != y and [canvas['path'] for canvas in created] == [f'/c/{x}', f'/c/{y}']
        began = time.monotonic()
        wait(lambda: {c: s['state'] for c, s in status_of(client).items()} == {x: 'ready', y: 'ready'},
             'both canvases ready', 60)
        print(f'canvases ready after {time.monotonic() - began:.1f}s', flush=True)
        status = status_of(client)
        ports = [status[c][kind] for c in (x, y) for kind in ('api_port', 'viz_port')]
        assert len(set(ports)) == 4 and all(port >= 3300 for port in ports), ports
        for canvas in (x, y):
            assert client.status(ROUTER, f'/c/{canvas}/health') == 200
            client.json(ROUTER, 'POST', f'/c/{canvas}/api/v1/operator/session', {'token': TOKEN})
            # The login made on the default canvas is the same user here.
            assert client.json(ROUTER, 'GET', f'/c/{canvas}/api/v1/me')['id'] == me['id']
            assert client.status(ROUTER, f'/c/{canvas}/api/v1/me', cookies=False) in (401, 403)
            assert (CANVASES / canvas / 'state/saturn.db').is_file()
        assert not (CANVASES / x / 'state/user.db').exists()

        # Proxying: request bodies and cookies, a live event stream, a socket.
        agents = {}
        for canvas in (x, y):
            agents[canvas] = first_event(client, canvas)
        for canvas, other in ((x, y), (y, x)):
            listed = [agent['id'] for agent in client.json(ROUTER, 'GET', f'/c/{canvas}/api/v1/agents')]
            assert agents[canvas] in listed and agents[other] not in listed, 'router crossed canvases'
            # The router checks login and membership; only the real viz server asks for a grant.
            assert websocket(f'/c/{canvas}/api/v1/ws', client.session()) == (101, f'{CANVASES}/{canvas}/state/viz.db')
            assert websocket(f'/c/{canvas}/api/v1/ws', None) == (401, None)
            assert websocket(f'/c/{canvas}/api/v1/ws', client.session(), 'http://elsewhere.example') == (403, None)
        assert agents[x] not in json.dumps(client.json(DEFAULT, 'GET', '/api/v1/agents'))

        # Membership decides the socket, canvas by canvas: a stranger opens
        # neither, and a member of one canvas does not open the other.
        stranger, member = Client(), Client()
        for other, name in ((stranger, 'stranger'), (member, 'member')):
            other.json(DEFAULT, 'POST', '/api/v1/login', {'display_name': name})
            for port, prefix in ((DEFAULT, ''), (ROUTER, f'/c/{x}')):  # for the API calls below only
                other.json(port, 'POST', f'{prefix}/api/v1/operator/session', {'token': TOKEN})
        assert len({me['id'], stranger.json(DEFAULT, 'GET', '/api/v1/me')['id'],
                    member.json(DEFAULT, 'GET', '/api/v1/me')['id']}) == 3
        invite = client.json(ROUTER, 'POST', f'/c/{x}/api/v1/canvas/invites')
        member.json(ROUTER, 'POST', f'/c/{x}/api/v1/canvas/invites/accept', {'token': invite['token']})
        for canvas in (x, y):
            assert websocket(f'/c/{canvas}/api/v1/ws', stranger.session()) == (403, None)
            assert stranger.status(ROUTER, f'/c/{canvas}/api/v1/agents') == 403
        assert websocket(f'/c/{x}/api/v1/ws', member.session()) == (101, f'{CANVASES}/{x}/state/viz.db')
        assert websocket(f'/c/{y}/api/v1/ws', member.session()) == (403, None)
        assert member.status(ROUTER, f'/c/{x}/api/v1/agents') == 200
        response, raw = client.call(ROUTER, 'GET', '/c/unknown/api/v1/me')
        assert response.status == 404 and json.loads(raw) == {'error': 'unknown_canvas'}, (response.status, raw)
        response, _ = client.call(ROUTER, 'GET', '/c/default/api/v1/me')
        assert response.status == 308 and response.getheader('Location') == '/api/v1/me', response.status

        # One canvas's runtime dies: it alone is unavailable, then it is back.
        # The runtime drops its credentials, so its environment is not ours to
        # read: find it by the process group its canvas was started in.
        victim = [pid for pid in in_groups({os.getpgid(pid) for pid in of_canvas(x)}) if comm(pid) == 'saturn']
        assert len(victim) == 1, (victim, status_of(client))
        others, stop = [], threading.Event()

        def poll():
            while not stop.is_set():
                others.extend(s for s in (client.status(ROUTER, f'/c/{y}/health'),
                                          client.status(DEFAULT, '/health')) if s != 200)
                time.sleep(0.05)
        poller = threading.Thread(target=poll)
        poller.start()
        os.kill(victim[0], signal.SIGKILL)
        seen = []
        wait(lambda: seen.append(client.status(ROUTER, f'/c/{x}/health')) or seen[-1] == 503, f'{x} unavailable', 30)
        wait(lambda: seen.append(client.status(ROUTER, f'/c/{x}/health')) or seen[-1] == 200, f'{x} back', 120)
        stop.set()
        poller.join()
        assert set(seen) <= {200, 502, 503}, set(seen)
        assert others == [], f'canvas {y} or default faltered: {others[:10]}'
        after = status_of(client)
        assert after[x]['state'] == 'ready' and after[x]['restarts'] == status[x]['restarts'] + 1, after[x]
        assert after[y] == status[y], (after[y], status[y])
        assert agents[x] in json.dumps(client.json(ROUTER, 'GET', f'/c/{x}/api/v1/agents')), 'canvas data lost'

        # Stopping the supervisor stops every canvas, and with it the container's stack.
        supervisor = [pid for pid, (exe, _) in processes().items()
                      if exe == '/usr/local/bin/saturn-supervisor' and describe(pid)[3] == stack.pid]
        assert len(supervisor) == 1, supervisor
        groups = {os.getpgid(pid) for pid in of_canvas()}
        assert len(groups) >= 4 and os.getpgid(supervisor[0]) not in groups, groups
        assert sum(comm(pid) == 'saturn' for pid in in_groups(groups)) == 2, described(in_groups(groups))
        os.kill(supervisor[0], signal.SIGTERM)

        try:
            wait(lambda: not in_groups(groups) and not of_canvas(), 'canvas process groups gone', 30)
        except AssertionError:
            print('left behind', described(in_groups(groups)), described(of_canvas()), flush=True)
            raise
        wait(lambda: stack.poll() is not None, 'stack exit after supervisor exit', 60)
        print('SATURN_SUPERVISOR=PASS', flush=True)
    except BaseException:
        log.flush()
        print(Path('/tmp/supervisor-stack.log').read_text(errors='replace')[-6000:], flush=True)
        raise
    finally:
        if stack.poll() is None:
            os.killpg(stack.pid, signal.SIGTERM)
            stack.wait(60)


if __name__ == '__main__':
    main()
