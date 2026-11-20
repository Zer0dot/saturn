#!/usr/bin/env python3
"""Canvas isolation under the supervisor: what one canvas does, another never sees.

Boots the tenant stack as shipped (default runtime, canvas supervisor, Caddy)
with a stand-in model and GitHub, creates canvases through the default API and
drives their real runtimes through `/c/{id}`. Phases, each ending in a marker:

  DEFAULTS  a new canvas starts from defaults, not its creator's settings, and
            gets no GitHub App token (the default canvas, as control, does)
            until its own repo pool covers a repository; connecting another
            installation empties that pool again
  CHANNELS  agents, messages, events, integrations and credentials, memory,
            uploads, workspace, webhooks, schedules and watchers stay in their
            canvas, through the API and on disk
  SANDBOX   IPC and loopback inside one canvas's sandbox reach nothing of another
  CLIENT    the client served at /c/{id}/ through Caddy talks to that canvas only
  POSITIONS graph positions set over one canvas's socket live in that canvas's
            viz server alone: its snapshots and database, never another's
  BACKUP    a child exports and restores only its own positions, even with
            an explicit parent viz path; its sibling and Default stay live
  IMPORT    a valid child export becomes a fresh private canvas with inert
            history and separate positions; malformed inputs publish nothing
  REPLAY    the hosted child socket asks its own runtime about Fly transit,
            the signed session, membership and origin before upgrading
  KEYS      a runtime whose credentials key or session secret does not match
            the shared user store refuses to start and leaves the store alone
  RECOVERY  the keeper drains old runtime, viz, and detached sandbox processes
            before replacement restores the active route or quarantines a retired root
"""
import base64
import hashlib
import http.client
import importlib.util
import io
import json
import os
import re
import secrets
import select
import signal
import socket
import sqlite3
import stat
import subprocess
import tarfile
import tempfile
import threading
import time
import uuid
from contextlib import ExitStack, closing, contextmanager, suppress
from http.server import ThreadingHTTPServer
from pathlib import Path


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


sup = load('supervisor_probe', '/usr/local/bin/supervisor-probe.py')
two = load('two_runtime_probe', '/usr/local/bin/two-runtime-probe.py')
wait = two.wait

DEFAULT, ROUTER, EDGE = sup.DEFAULT, sup.ROUTER, 8080
VOLUME, CANVASES, TOKEN = Path('/data'), sup.CANVASES, sup.TOKEN
SITE = Path('/app/static/web/public')
DEFAULT_VIZ = VOLUME / 'state/viz.db'
APP_TOKEN = f'ghs_{secrets.token_hex(16)}'
MINTED = []
REPO = {'id': 4250, 'full_name': 'probe-org/probe-repo'}
# A second installed repository, so a pool of REPO alone is a selection, not the whole installation.
OTHER_REPO = {'id': 4251, 'full_name': 'probe-org/probe-other'}


class Upstream(two.Model):
    """The stand-in model, plus GitHub's installation-token and installed-repositories endpoints."""

    def do_GET(self):
        if not self.path.startswith('/installation/repositories'):
            return super().do_GET()
        self.send(200, {'total_count': 2, 'repositories': [REPO, OTHER_REPO]})

    def do_POST(self):
        if not self.path.startswith('/app/installations/'):
            return super().do_POST()
        body = self.rfile.read(int(self.headers.get('Content-Length') or 0))
        MINTED.append((self.path, (json.loads(body) if body else {}).get('repository_ids')))
        self.send(201, {'token': APP_TOKEN, 'expires_at': '2099-01-01T00:00:00Z',
                        'permissions': {'contents': 'write'}, 'repository_selection': 'all'})

    def send(self, status, body):
        payload = json.dumps(body).encode()
        self.send_response(status)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)


class Canvas:
    """One canvas as a member's browser sees it: the login, and this canvas's operator grant."""

    def __init__(self, login, canvas, port=ROUTER):
        self.name, self.port = canvas, port
        self.prefix = '' if canvas == 'default' else f'/c/{canvas}'
        self.api = f'{self.prefix}/api/v1'
        self.root = None if canvas == 'default' else CANVASES / canvas
        self.secret = secrets.token_hex(8)
        self.client = sup.Client()
        self.client.cookies = dict(login.cookies)
        self.json('POST', '/operator/session', {'token': TOKEN})

    def call(self, method, path, body=None):
        return self.client.call(self.port, method, self.api + path, body)

    def status(self, method, path, body=None):
        return self.call(method, path, body)[0].status

    def json(self, method, path, body=None):
        return self.client.json(self.port, method, self.api + path, body)

    def agent(self, title):
        return self.json('POST', '/agents', {'title': title})['id']

    def history(self, agent):
        return json.dumps(self.json('GET', f'/agents/{agent}/history?limit=200'), ensure_ascii=False)

    def say(self, agent, text, ready, seconds=180):
        assert '\n' not in text
        self.json('POST', f'/agents/{agent}/inbox', {'payload': text})
        check = ready if callable(ready) else (lambda seen: ready in seen)
        wait(lambda: check(self.history(agent)), f'{self.name}: {text[:60]}', seconds)
        return self.history(agent)

    def bash(self, agent, command, done):
        # `done` names a marker the command echoes as NAME=$?: ready once its
        # status is in the history, never on the request's own text.
        if done.endswith('='):
            return self.say(agent, f'PROBE:{command}', lambda seen: re.search(re.escape(done) + r'[0-9]', seen))
        return self.say(agent, f'PROBE:{command}', done)

    def tool(self, agent, name, arguments, ready='done'):
        # ASCII-escaped arguments: a marker with a non-ASCII character appears
        # decoded only once the runtime itself delivers it.
        return self.say(agent, f'TOOL:{name} {json.dumps(arguments)}', ready)

    def table(self, name):
        """Every row of a table in this canvas's database, as text."""
        with closing(sqlite3.connect(f'file:{self.root}/state/saturn.db?mode=ro', uri=True)) as db:
            return json.dumps(db.execute(f'SELECT * FROM {name}').fetchall(), ensure_ascii=False, default=repr)

    def setting_keys(self):
        with closing(sqlite3.connect(f'file:{self.root}/state/saturn.db?mode=ro', uri=True)) as db:
            return sorted(row[0] for row in db.execute('SELECT key FROM settings'))

    def count(self, name):
        with closing(sqlite3.connect(f'file:{self.root}/state/saturn.db?mode=ro', uri=True)) as db:
            return db.execute(f'SELECT count(*) FROM {name}').fetchone()[0]

    def inventory(self):
        return json.dumps(self.json('GET', '/integrations'), ensure_ascii=False)

    def pending(self):
        found = self.json('GET', '/callbacks/pending')
        return found if isinstance(found, list) else next(v for v in found.values() if isinstance(v, list))


class Stream:
    """This canvas's event stream, read in the background."""

    def __init__(self, canvas):
        self.lines = []
        self.ended = threading.Event()
        self.connection = http.client.HTTPConnection('127.0.0.1', canvas.port, timeout=600)
        path = f'{canvas.api}/events'
        self.connection.request('GET', path, headers={'Cookie': canvas.client.cookie(canvas.port, path)})
        response = self.connection.getresponse()
        assert response.status == 200 and 'text/event-stream' in response.getheader('Content-Type', ''), \
            (canvas.name, response.status)

        def pump():
            try:
                for line in response:
                    self.lines.append(line.decode(errors='replace'))
            except (OSError, http.client.HTTPException, AttributeError, ValueError):
                pass
            finally:
                self.ended.set()
        threading.Thread(target=pump, daemon=True).start()

    def saw(self, needle):
        return any(needle in line for line in list(self.lines))

    def close(self):
        self.connection.close()


def socket_request(port, path, key, cookie, replay=None, origin=None):
    authority = f'127.0.0.1:{port}'
    return (f'GET {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: Upgrade\r\n'
            f'Upgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {key}\r\n'
            f'Origin: {origin or f"http://{authority}"}\r\nSec-Fetch-Site: same-origin\r\n'
            f'Sec-Fetch-Mode: websocket\r\n' + (f'Cookie: {cookie}\r\n' if cookie else '')
            + (f'Fly-Replay-Src: {replay}\r\n' if replay else '') + '\r\n').encode()


def socket_status(port, path, cookie, replay=None, origin=None):
    key = base64.b64encode(os.urandom(16)).decode()
    with socket.create_connection(('127.0.0.1', port), timeout=10) as connection:
        connection.sendall(socket_request(port, path, key, cookie, replay, origin))
        with connection.makefile('rb') as stream:
            return int(stream.readline().split()[1])


class Socket:
    """A graph socket, as the client holds one: the welcome snapshot, then live frames."""

    def __init__(self, port, path, cookie, replay=None, origin=None):
        key = base64.b64encode(os.urandom(16)).decode()
        self.path, self.frames, self.lock = path, [], threading.Lock()
        self.ended = threading.Event()
        self.connection = socket.create_connection(('127.0.0.1', port), timeout=30)
        self.connection.sendall(socket_request(port, path, key, cookie, replay, origin))
        self.stream = self.connection.makefile('rb')
        status = int(self.stream.readline().split()[1])
        headers = {}
        while (line := self.stream.readline()) not in (b'\r\n', b''):
            name, value = line.decode().split(':', 1)
            headers[name.lower()] = value.strip()
        assert status == 101, (path, status)
        assert headers['sec-websocket-accept'] == base64.b64encode(
            hashlib.sha1((key + sup.WS_GUID).encode()).digest()).decode()
        self.welcome = self.receive()
        assert self.welcome and self.welcome['type'] == 'welcome', (path, self.welcome)
        self.connection.settimeout(None)
        threading.Thread(target=self.pump, daemon=True).start()

    def receive(self):
        """The next text frame as JSON; None once the socket is closed."""
        while True:
            head = self.stream.read(2)
            if len(head) < 2:
                return None
            opcode, length = head[0] & 0x0F, head[1] & 0x7F
            assert head[0] & 0x80 and not head[1] & 0x80, head  # whole, unmasked server frames
            if length >= 126:
                length = int.from_bytes(self.stream.read(2 if length == 126 else 8), 'big')
            payload = self.stream.read(length)
            if opcode == 0x1:
                return json.loads(payload)
            if opcode == 0x8:
                return None
            if opcode == 0x9:
                self.write(0xA, payload)

    def pump(self):
        try:
            while (frame := self.receive()) is not None:
                self.frames.append(frame)
        except (OSError, ValueError):
            pass
        finally:
            self.ended.set()

    def write(self, opcode, payload):
        mask = os.urandom(4)
        length = len(payload)
        head = bytes((0x80 | opcode,)) + (bytes((0x80 | length,)) if length < 126
                                          else bytes((0x80 | 126,)) + length.to_bytes(2, 'big'))
        with self.lock:
            self.connection.sendall(head + mask + bytes(c ^ mask[i % 4] for i, c in enumerate(payload)))

    def send(self, message):
        self.write(0x1, json.dumps(message).encode())

    def placed(self):
        """Node id to position, as this socket's welcome snapshot holds them."""
        return {p['node_id']: (p['x'], p['y']) for p in self.welcome['positions']}

    def saw(self, node):
        return any(f.get('type') == 'position_update' and f.get('node_id') == node for f in list(self.frames))

    def close(self):
        try:
            self.connection.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass
        self.connection.close()


def snapshot(port, path, cookie):
    """What a newly opened socket on `path` is told is placed where."""
    fresh = Socket(port, path, cookie)
    try:
        return fresh.placed()
    finally:
        fresh.close()


def raw(port, method, path, body=b'', headers=None):
    connection = http.client.HTTPConnection('127.0.0.1', port, timeout=30)
    try:
        connection.request(method, path, body, headers or {})
        response = connection.getresponse()
        return response, response.read()
    finally:
        connection.close()


def holders(needle, top=VOLUME):
    """Files under `top` whose bytes contain `needle`.

    Skips each agent package root (`agentroot`): an OS image no canvas's
    data lives in, and gigabytes to read for every needle.
    """
    found, wanted = [], needle.encode()
    for directory, subdirs, files in os.walk(top):
        subdirs[:] = [name for name in subdirs if name != 'agentroot']
        for name in files:
            path = Path(directory, name)
            try:
                if path.is_file() and not path.is_symlink() and wanted in path.read_bytes():
                    found.append(path)
            except OSError:
                pass
    return found


def only_under(needle, root):
    found = holders(needle)
    stray = [str(path) for path in found if not path.is_relative_to(root)]
    assert not stray, f'{needle} is outside {root}: {stray}'
    return found


def create_canvas(client, name):
    canvas = client.json(DEFAULT, 'POST', '/api/v1/canvases', {'name': name})['id']
    wait(lambda: sup.status_of(client).get(canvas, {}).get('state') == 'ready', f'canvas {name} ready', 120)
    return canvas


def post_file(canvas, route, name, data, content_type):
    boundary = uuid.uuid4().hex
    body = (f'--{boundary}\r\nContent-Disposition: form-data; name="file"; filename="{name}"\r\n'
            f'Content-Type: {content_type}\r\n\r\n').encode() + data + f'\r\n--{boundary}--\r\n'.encode()
    path = canvas.api + route
    return raw(canvas.port, 'POST', path, body, {
        'Cookie': canvas.client.cookie(canvas.port, path), 'Origin': f'http://127.0.0.1:{canvas.port}',
        'Content-Type': f'multipart/form-data; boundary={boundary}'})


def upload(canvas, name, data):
    response, answer = post_file(canvas, '/files', name, data, 'text/plain')
    assert response.status == 201, (canvas.name, response.status, answer[:300])
    return json.loads(answer)['path']


def defaults(client, default, a, fresh, fresh_keys, me):
    """A canvas created after its creator customised things starts from defaults."""
    b = Canvas(client, create_canvas(client, 'iso-b'))
    assert b.json('GET', '/settings/system-prompt') == fresh, 'a new canvas inherited a customised prompt'
    assert b.setting_keys() == fresh_keys, (b.setting_keys(), fresh_keys)
    for customised in (default, a):
        assert customised.secret not in b.table('settings')

    # GitHub: the App installation is the default canvas's; a new canvas has an empty pool.
    store = launched(a)['SATURN_PATHS__USER_STORE']
    with closing(sqlite3.connect(store)) as db:
        db.execute('INSERT INTO github_installation (id, installation_id, account_login, account_type, app_slug, '
                   'bot_login, bot_user_id, repository_selection, connected_by_user_id, created_at) '
                   'VALUES (1, 4242, ?, ?, ?, ?, ?, ?, ?, ?)',
                   ('probe-org', 'Organization', 'probe-app', 'probe-app[bot]', 4243, 'all', me, int(time.time())))
        db.commit()
    seen = default.bash(default.agent('github-default'), f'test "$GH_TOKEN" = {APP_TOKEN}; echo HAS_GH=$?',
                        'HAS_GH=')
    assert 'HAS_GH=0' in seen and MINTED, 'control: the default canvas agent gets no App token'
    minted = len(MINTED)
    for canvas in (a, b):
        seen = canvas.bash(canvas.agent(f'github-{canvas.name}'),
                           'test -z "${GH_TOKEN:-}${GITHUB_TOKEN:-}"; echo NO_GH=$?', 'NO_GH=')
        assert 'NO_GH=0' in seen, f'canvas {canvas.name} agent got a GitHub token'
    assert len(MINTED) == minted, 'a token was minted for a non-default canvas'
    assert a.json('GET', '/auth/github/repositories')['mode'] == 'none'

    # A canvas's own pool opens its repositories to its agents, and no other canvas's.
    assert a.json('PUT', '/auth/github/pool', {'repo_ids': [REPO['id']]})['mode'] == 'selected'
    seen = a.bash(a.agent('github-pool'), f'test "$GH_TOKEN" = {APP_TOKEN}; echo HAS_GH=$?', 'HAS_GH=')
    assert 'HAS_GH=0' in seen, 'an agent on a canvas with a repo pool got no App token'
    assert ('/app/installations/4242/access_tokens', [REPO['id']]) in MINTED, MINTED[minted:]
    seen = b.bash(b.agent('github-pool'), 'test -z "${GH_TOKEN:-}${GITHUB_TOKEN:-}"; echo NO_GH=$?', 'NO_GH=')
    assert 'NO_GH=0' in seen, "another canvas's repo pool reached canvas b"
    assert b.count('github_repo_pool') == 0 and a.count('github_repo_pool') == 1

    # Connecting another installation resets every canvas's pool.
    with closing(sqlite3.connect(store)) as db:
        db.execute('UPDATE github_installation SET installation_id = 4244 WHERE id = 1')
        db.commit()
    seen = a.bash(a.agent('github-switched'), 'test -z "${GH_TOKEN:-}${GITHUB_TOKEN:-}"; echo NO_GH=$?', 'NO_GH=')
    assert 'NO_GH=0' in seen, 'a repo pool outlived its installation'
    assert a.count('github_repo_pool') == 0

    # The App is set up and connected from the default canvas only.
    for path in ('/auth/github/app/new', '/auth/github/start'):
        assert a.status('GET', path) == 409, path
    print('SATURN_ISOLATION_DEFAULTS=PASS', flush=True)
    return b


def channels(a, b):
    """Each channel stays in its canvas, through the API and on disk."""
    # Agents, messages and events.
    streams = {canvas.name: Stream(canvas) for canvas in (a, b)}
    agent = a.agent(f'agent-{a.secret}')
    wait(lambda: streams[a.name].saw(agent), 'the agent event on its own stream', 30)
    a.say(agent, f'hello-{a.secret}', 'done')
    assert f'hello-{a.secret}' in a.table('messages')
    assert agent not in json.dumps(b.json('GET', '/agents')) and a.secret not in json.dumps(b.json('GET', '/agents'))
    assert b.status('GET', f'/agents/{agent}') == 404
    assert b.status('POST', f'/agents/{agent}/inbox', {'payload': f'cross-{b.secret}'}) == 404
    assert not streams[b.name].saw(agent) and not streams[b.name].saw(a.secret), 'an event crossed canvases'
    assert agent not in b.table('agents') and a.secret not in b.table('messages')

    # Integrations and credentials: an HTTP tool whose bearer token the user supplies.
    asker = a.agent('http-a')
    a.tool(asker, 'create_http_integration', {
        'name': f'http-{a.secret}', 'url': 'http://203.0.113.9/probe', 'method': 'GET',
        'body_schema': {'type': 'object', 'properties': {}}, 'auth_kind': 'bearer',
        'tool_name': f'probe_{a.secret}', 'tool_description': 'Isolation probe.'})
    wait(lambda: a.pending(), 'the credential request', 60)
    ask = a.pending()[0]
    assert ask['id'] not in json.dumps(b.pending()), 'a credential request crossed canvases'
    credential = f'cred-{secrets.token_hex(12)}'
    assert b.status('POST', f'/agents/{asker}/inbox', {'payload': credential, 'callback_id': ask['id']}) == 404
    a.json('POST', f'/agents/{asker}/inbox', {'payload': credential, 'callback_id': ask['id']})
    wait(lambda: a.count('credentials') > 0, 'the credential stored', 60)
    assert b.count('credentials') == 0

    # Schedules: one fires into its own canvas.
    scheduled, fired = a.agent('schedule-a'), f'SCHED\u00b7{a.secret}'
    a.tool(scheduled, 'create_schedule', {'name': f'sched-{a.secret}', 'message': fired,
                                          'fire_at': int(time.time()) + 25, 'ephemeral': False})
    # One-shot: listed until it fires, then gone.
    assert f'sched-{a.secret}' in a.inventory() and f'sched-{a.secret}' not in b.inventory()

    # Watchers: the poll runs in this canvas's sandbox, where the other canvas does not exist.
    watching, flag, woke = a.agent('watcher-a'), a.root / f'workspace/shared/watcher-{a.secret}', f'WATCH\u00b7{a.secret}'
    a.tool(watching, 'create_watcher', {
        'name': f'watch-{a.secret}', 'interval_seconds': 5, 'persistent': True, 'on_fire_message': woke,
        'poll_command': f'test -e {flag} || {{ test ! -e {b.root} && echo fired > {flag} && echo fired; }}'})

    # Webhooks: b's token posted to a is accepted and goes nowhere; posted to b it arrives.
    hooked = b.agent('webhook-b')
    # Control for the negatives on b's stream: it carries b's own activity.
    wait(lambda: streams[b.name].saw(hooked), "b's own event on its stream", 30)
    seen = b.tool(hooked, 'create_inbound_webhook', {'name': f'hook-{b.secret}'},
                  lambda seen: re.search(r'webhooks/[0-9a-f]{64}', seen))
    token = re.search(r'webhooks/([0-9a-f]{64})', seen)[1]
    stray, real = f'stray-{secrets.token_hex(8)}', f'real-{secrets.token_hex(8)}'
    for canvas, body in ((a, stray), (b, real)):
        response, answer = raw(ROUTER, 'POST', f'/c/{canvas.name}/webhooks/{token}', json.dumps({'probe': body}),
                               {'Content-Type': 'application/json'})
        assert response.status == 202, (canvas.name, response.status, answer[:200])
    wait(lambda: real in b.history(hooked), 'the webhook delivered to its own canvas', 60)
    assert stray not in a.table('messages') and stray not in b.table('messages'), 'a foreign webhook token enqueued'

    # The trigger, not the message text: the tool call already holds that.
    wait(lambda: '[trigger:schedule:' in a.history(scheduled), 'the schedule fired', 120)
    assert fired in a.history(scheduled).split('[trigger:schedule:', 1)[1]
    try:
        wait(lambda: '[trigger:watcher:' in a.history(watching) and flag.is_file(), 'the watcher fired', 240)
        assert woke in a.history(watching).split('[trigger:watcher:', 1)[1]
    except AssertionError:
        rows = [row for row in json.loads(a.table('integrations')) if f'watch-{a.secret}' in json.dumps(row)]
        print('watcher rows:', json.dumps(rows)[:4000], 'flag:', flag.is_file(),
              'workspace:', (a.root / 'workspace/agents' / watching).is_dir(),
              'history:', a.history(watching)[-3000:], flush=True)
        raise
    for name in (f'http-{a.secret}', f'watch-{a.secret}'):
        assert name in a.inventory(), name
    for name in (f'http-{a.secret}', f'sched-{a.secret}', f'watch-{a.secret}'):
        assert name not in b.inventory() and name not in b.table('integrations'), name
    assert f'hook-{b.secret}' in b.inventory() and f'hook-{b.secret}' not in a.inventory()
    assert fired not in b.table('messages') and woke not in b.table('messages')

    # Memory: the shared tree's memory entries are per canvas.
    memory = f'{a.root}/workspace/shared/memory/probe/entry.md'
    a.bash(a.agent('memory-a'), f'mkdir -p {Path(memory).parent} && echo {a.secret} > {memory}; echo MEM=$?', 'MEM=0')
    seen = b.bash(b.agent('memory-b'), f'cat {memory}; echo PEER=$?; ls {b.root}/workspace/shared/memory/probe; '
                                       f'echo OWN=$?', 'OWN=')
    assert a.secret not in seen and 'PEER=1' in seen and 'OWN=2' in seen, seen[-400:]

    # Uploads.
    path = upload(a, f'upload-{a.secret}.txt', f'upload-{a.secret}'.encode())
    response, body = a.call('GET', f'/files/{path}')
    assert response.status == 200 and body == f'upload-{a.secret}'.encode(), response.status
    assert b.status('GET', f'/files/{path}') == 404

    # Workspace, both ways.
    two.cross_read(a, b)
    two.cross_read(b, a)

    # On disk: each canvas's secrets only under its own root; what went nowhere is nowhere.
    for canvas in (a, b):
        assert only_under(canvas.secret, canvas.root), f'control: {canvas.name} secret not on disk'
    only_under(credential, a.root)
    assert not holders(stray), 'the stray webhook body was stored'
    assert not streams[b.name].saw(agent) and not streams[b.name].saw(a.secret), 'an event crossed canvases'
    for stream in streams.values():
        stream.close()
    print('SATURN_ISOLATION_CHANNELS=PASS', flush=True)


def sandbox(a, b, client):
    """IPC (#498) and loopback: one canvas's sandbox reaches nothing of another's."""
    two.make_core_ipc()
    two.ipc_isolation(a, b)
    status = sup.status_of(client)
    private = [status[b.name]['api_port'], status[b.name]['viz_port'], status[a.name]['api_port']]
    # The trusted listeners on loopback, through slirp's host alias, and the
    # canvas-private ones on the container's own address too.
    targets = [f'{host}:{port}' for host in ('127.0.0.1', '10.0.2.2') for port in private + [ROUTER, DEFAULT]]
    targets += [f'{socket.gethostbyname(socket.gethostname())}:{port}' for port in private]
    command = ('python3 -m http.server 8765 --bind 127.0.0.1 >/dev/null 2>&1 & '
               'for i in $(seq 200); do curl -s -m 1 -o /dev/null http://127.0.0.1:8765/ && break; sleep 0.1; done; '
               'curl -s -m 3 -o /dev/null http://127.0.0.1:8765/; echo SELF=$?; '
               f'for target in {" ".join(targets)}; do '
               'curl -s -m 3 -o /dev/null http://$target/; echo REACH_$target=$?; done; '
               'kill $!; echo NET=$?')
    seen = a.bash(a.agent('network-a'), command, 'NET=')
    assert 'SELF=0' in seen, 'control: the sandbox cannot reach its own listener'
    reached = dict(re.findall(r'REACH_([0-9.]+:[0-9]+)=([0-9]+)', seen))
    assert set(reached) == set(targets) and all(code != '0' for code in reached.values()), reached
    print('SATURN_ISOLATION_SANDBOX=PASS', flush=True)


def client_at_edge(client, a, b, me):
    """The client at /c/{id}/ through Caddy: the SPA, and that canvas's API, events and socket."""
    wait(lambda: sup.Client().status(EDGE, '/health') == 200, 'Caddy', 60)
    for path in (f'/c/{a.name}/', f'/c/{a.name}/agents/deep/link'):
        response, body = raw(EDGE, 'GET', path)
        assert response.status == 200 and b'isolation-probe-site' in body, (path, response.status)
        assert response.getheader('Content-Type', '').startswith('text/html'), path
    response, body = raw(EDGE, 'GET', '/assets/probe.js')
    assert response.status == 200 and body == b'window.probe = 1;\n', response.status
    assert 'javascript' in response.getheader('Content-Type', ''), response.getheader('Content-Type')
    response, _ = raw(EDGE, 'GET', '/assets/probe.wasm')
    assert response.status == 200 and response.getheader('Content-Type') == 'application/wasm'

    here, root = Canvas(client, a.name, EDGE), Canvas(client, 'default', EDGE)
    assert here.json('GET', '/me')['id'] == me and root.json('GET', '/me')['id'] == me
    stream = Stream(here)
    agent = here.agent(f'edge-{a.secret}')
    wait(lambda: stream.saw(agent), 'the event through Caddy', 30)
    stream.close()
    assert agent in json.dumps(a.json('GET', '/agents'))
    for elsewhere in (b, root):
        assert agent not in json.dumps(elsewhere.json('GET', '/agents')), f'{elsewhere.name} sees the edge agent'
    Socket(EDGE, f'/c/{a.name}/ws', client.session()).close()
    assert socket_status(EDGE, f'/c/{a.name}/ws', None) == 401
    assert raw(EDGE, 'GET', '/health')[0].status == 200

    stranger = sup.Client()
    stranger.json(DEFAULT, 'POST', '/api/v1/login', {'display_name': f'stranger-{secrets.token_hex(4)}'})
    outsider = Canvas(stranger, a.name, EDGE)
    response, body = outsider.call('GET', '/me')
    assert response.status == 403 and b'not_canvas_member' in body, (response.status, body[:300])
    assert socket_status(EDGE, f'/c/{a.name}/ws', stranger.session()) == 403
    print('SATURN_ISOLATION_CLIENT=PASS', flush=True)


def positions_in_db(path):
    with closing(sqlite3.connect(f'file:{path}?mode=ro', uri=True)) as db:
        return {row[0]: (row[1], row[2]) for row in db.execute('SELECT node_id, x, y FROM positions')}


def place(socket_, node, spot):
    x, y = spot
    socket_.send({'type': 'position_update', 'node_id': node, 'x': x, 'y': y, 'pinned': True})


def rename_canvases(canvases, node, spot, live):
    """Through the public router, only the display names change, with no restart."""
    def pids():
        return {pid for pid, (exe, _) in sup.processes().items()
                if exe in ('/usr/local/bin/saturn', '/usr/local/bin/saturn-app-server')}

    before = pids()
    assert len(before) == 2 * len(canvases), before
    root = canvases[0]
    entries = {row['id']: row for row in root.json('GET', '/canvases')}
    # Rename Default and one child; the third canvas is an untouched control.
    for c, name in zip(canvases[:2], ('Renamed home', 'Renamed team')):
        assert c.json('PUT', '/canvas/name', {'name': f'  {name}  '}) == {
            **entries[c.name], 'name': name, 'can_rename': True, 'can_delete': c.name != 'default',
            'can_import_as_new': True,
        }
        entries[c.name]['name'] = name
    for c in canvases:
        assert {row['id']: row for row in c.json('GET', '/canvases')} == {
            id_: {**entry, 'can_rename': id_ == c.name, 'can_delete': id_ == c.name and id_ != 'default',
                  'can_import_as_new': id_ == c.name}
            for id_, entry in entries.items()
        }
        frame_count = len(live[c.name].frames)
        place(live[c.name], node[c.name], spot[c.name])
        wait(lambda: any(f.get('type') == 'position_update' and f.get('node_id') == node[c.name]
                         for f in live[c.name].frames[frame_count:]), f'{c.name} original socket remains live', 30)
    assert pids() == before, 'rename restarted a runtime or visualizer'
    print('SATURN_ISOLATION_RENAME=PASS', flush=True)


def backup_positions(client, default, a, b, path, viz, node, spot, live):
    """Round-trip a child backup across its runtime and viz restart, not a volume restart."""
    login = client.session()
    edge = Canvas(client, a.name, EDGE)
    response, bundle = edge.call('GET', '/canvas/export')
    assert response.status == 200 and response.getheader('Content-Type') == 'application/gzip', response.status
    with tempfile.TemporaryDirectory() as tmp, tarfile.open(fileobj=io.BytesIO(bundle), mode='r:gz') as archive:
        archived = Path(tmp) / 'viz.db'
        with archive.extractfile('viz.db') as member:
            archived.write_bytes(member.read())
        assert positions_in_db(archived) == {node[a.name]: spot[a.name]}, 'child export used another viz DB'

    def agents(canvas):
        return {item['id'] for item in canvas.json('GET', '/agents')}

    controls = (default, b)
    before = {c.name: (agents(c), positions_in_db(viz[c.name])) for c in controls}
    new_agent = edge.agent('after-child-export')
    new_spot = (250.5, -610.25)
    place(live[a.name], node[a.name], new_spot)
    wait(lambda: snapshot(EDGE, path[a.name], login).get(node[a.name]) == new_spot, 'child position changed')
    generations = sup.status_of(client)
    response, answer = post_file(edge, '/canvas/import', 'canvas.tar.gz', bundle, 'application/gzip')
    assert response.status == 200, (response.status, answer[:200])
    assert json.loads(answer) == {'status': 'restarting', 'staged_positions': True}, answer

    def restarted():
        status = sup.status_of(client).get(a.name, {})
        return status.get('state') == 'ready' and status.get('restarts', -1) > generations[a.name]['restarts']

    wait(restarted, 'restored child runtime and viz ready', 120)
    assert node[a.name] in agents(edge) and new_agent not in agents(edge)
    assert snapshot(EDGE, path[a.name], login) == {node[a.name]: spot[a.name]}
    assert positions_in_db(viz[a.name]) == {node[a.name]: spot[a.name]}
    assert sup.status_of(client)[b.name]['restarts'] == generations[b.name]['restarts']
    for c in controls:
        # A fresh confirmation on the original socket shows this viz never restarted.
        frames = len(live[c.name].frames)
        place(live[c.name], node[c.name], spot[c.name])
        wait(lambda: any(f.get('type') == 'position_update' and f.get('node_id') == node[c.name]
                         for f in live[c.name].frames[frames:]), f'{c.name} original socket still live', 30)
        assert (agents(c), positions_in_db(viz[c.name])) == before[c.name], f'{c.name} changed across child restore'
    for target in viz.values():
        assert not target.with_suffix('.db.import').exists(), f'unapplied positions at {target}'
    print('SATURN_ISOLATION_BACKUP=PASS', flush=True)


def import_as_new(client, default, a, b, node, spot, live, me):
    """Real archive -> separate, private boot; existing runtimes and sockets remain live."""
    home = Canvas(client, default.name, EDGE)
    source = Canvas(client, a.name, EDGE)
    login = client.session()
    historical = f'Archived import evidence {a.secret}'
    source.say(node[a.name], historical, ready=lambda history: historical in history and '"role": "Assistant"' in history)
    response, bundle = source.call('GET', '/canvas/export')
    assert response.status == 200 and response.getheader('Content-Type') == 'application/gzip'
    originals = sup.status_of(client)
    rows = home.json('GET', '/canvases')
    key = str(uuid.uuid4())

    def submit(data, *, name='Recovered team', key=key, signed=True):
        boundary = uuid.uuid4().hex
        body = (f'--{boundary}\r\nContent-Disposition: form-data; name="name"\r\n\r\n{name}\r\n'
                f'--{boundary}\r\nContent-Disposition: form-data; name="file"; filename="canvas.tar.gz"\r\n'
                'Content-Type: application/gzip\r\n\r\n').encode() + data + f'\r\n--{boundary}--\r\n'.encode()
        route = home.api + '/canvases/import'
        headers = {'Content-Type': f'multipart/form-data; boundary={boundary}',
                   'Origin': f'http://127.0.0.1:{EDGE}', 'Idempotency-Key': key}
        if signed:
            headers['Cookie'] = home.client.cookie(EDGE, route)
        return raw(EDGE, 'POST', route, body, headers)

    assert submit(bundle, signed=False)[0].status == 401
    invalid, error = submit(b'not a gzip archive')
    assert invalid.status == 400 and json.loads(error)['code'] == 'invalid_archive', (invalid.status, error)
    assert home.json('GET', '/canvases') == rows
    created, receipt = submit(bundle)
    assert created.status == 201, (created.status, receipt[:300])
    result = json.loads(receipt)
    cid = result['id']
    assert cid not in {default.name, a.name, b.name}
    assert result == {'id': cid, 'name': 'Recovered team', 'path': f'/c/{cid}'}
    repeated, receipt = submit(bundle)
    assert repeated.status == 200 and json.loads(receipt) == result
    conflict, error = submit(bundle, name='Different team')
    assert conflict.status == 409 and json.loads(error)['code'] == 'import_conflict'
    wait(lambda: sup.status_of(client).get(cid, {}).get('state') == 'ready', 'imported canvas ready', 120)
    imported = Canvas(client, cid, EDGE)
    assert imported.json('GET', '/me')['id'] == me
    assert not imported.json('GET', '/agents'), 'archived agents resumed as live'
    archived = imported.json('GET', '/agents?include_terminated=true')
    assert any(row['id'] == node[a.name] for row in archived)
    assert all(row['status'] == 'terminated' for row in archived)
    assert historical in imported.history(node[a.name])
    assert imported.count('integrations') == imported.count('callbacks') == imported.count('messages') == 0
    assert not (imported.root / 'workspace/shared/marker').exists()
    assert snapshot(EDGE, f'/c/{cid}/ws', login) == {node[a.name]: spot[a.name]}
    assert socket_status(EDGE, f'/c/{cid}/ws', '') == 401
    outsider = sup.Client()
    outsider.json(DEFAULT, 'POST', '/api/v1/login', {'display_name': f'import-outsider-{secrets.token_hex(4)}'})
    assert outsider.status(EDGE, f'/c/{cid}/api/v1/me') == 403
    assert socket_status(EDGE, f'/c/{cid}/ws', outsider.session()) == 403
    visible = home.json('GET', '/canvases')
    assert len(visible) == len(rows) + 1
    assert next(row for row in visible if row['id'] == cid)['role'] == 'owner'
    assert (CANVASES / '.import-as-new').stat().st_mode & 0o777 == 0o700
    assert not (CANVASES / '.import-as-new/pending').exists()
    after = sup.status_of(client)
    assert all(after[id_] == state for id_, state in originals.items()), 'import restarted another child'
    for c in (default, b):
        frame_count = len(live[c.name].frames)
        place(live[c.name], node[c.name], spot[c.name])
        wait(lambda: any(f.get('type') == 'position_update' and f.get('node_id') == node[c.name]
                         for f in live[c.name].frames[frame_count:]), f'{c.name} original socket live after import', 30)
    print('SATURN_ISOLATION_IMPORT_AS_NEW=PASS', flush=True)


def positions(client, default, a, b, me):
    """A node placed over one canvas's socket is placed in that canvas alone."""
    login = client.session()
    canvases = (default, a, b)
    path = {c.name: '/ws' if c.name == 'default' else f'/c/{c.name}/ws' for c in canvases}
    viz = {c.name: DEFAULT_VIZ if c.name == 'default' else c.root / 'state/viz.db' for c in canvases}
    node = {c.name: c.agent(f'placed-{c.secret}') for c in canvases}
    spot = {c.name: (100.5 + 10 * i, -200.25 - 10 * i) for i, c in enumerate(canvases)}
    live = {c.name: Socket(EDGE, path[c.name], login) for c in canvases}
    try:
        for c in canvases:
            assert live[c.name].welcome['user_id'] == me, (c.name, live[c.name].welcome['user_id'])
            assert not set(live[c.name].placed()) & set(node.values()), (c.name, live[c.name].placed())
        for c in canvases:
            place(live[c.name], node[c.name], spot[c.name])
            # The viz server writes the row, then echoes the update to every socket of its canvas.
            wait(lambda: live[c.name].saw(node[c.name]), f'{c.name}: the echo of its own position', 30)
        for c in canvases:
            # Positive control: a fresh snapshot of the same canvas holds the position.
            wait(lambda: snapshot(EDGE, path[c.name], login).get(node[c.name]) == spot[c.name],
                 f'{c.name}: a fresh snapshot holds its own position', 30)
        for c in canvases:
            held = snapshot(EDGE, path[c.name], login)
            for other in canvases:
                if other is not c:
                    assert node[other.name] not in held, f'{c.name} snapshot holds {other.name} position'
                    assert not live[c.name].saw(node[other.name]), f'{c.name} socket saw {other.name} position'
            rows = positions_in_db(viz[c.name])
            assert rows.get(node[c.name]) == spot[c.name], (c.name, rows)
            assert not {node[o.name] for o in canvases if o is not c} & set(rows), (c.name, rows)
        print('SATURN_ISOLATION_POSITIONS=PASS', flush=True)
        rename_canvases(tuple(Canvas(client, c.name, EDGE) for c in canvases), node, spot, live)
        backup_positions(client, default, a, b, path, viz, node, spot, live)
        import_as_new(client, default, a, b, node, spot, live, me)
    finally:
        for socket_ in live.values():
            socket_.close()


def retirement(client, a, b, me):
    """Only one child closes its public services and retains its prior state."""
    home = Canvas(client, 'default', EDGE)
    sibling = Canvas(client, b.name, EDGE)
    target = Canvas(client, a.name, EDGE)
    login = client.session()
    paths = {home: '/ws', sibling: f'{sibling.prefix}/ws', target: f'{target.prefix}/ws'}
    sockets = {canvas: Socket(EDGE, path, login) for canvas, path in paths.items()}
    streams = {canvas: Stream(canvas) for canvas in (home, sibling, target)}
    try:
        nodes = {c: c.agent(f'retirement-{c.secret}') for c in streams}
        for c, stream in streams.items():
            wait(lambda: stream.saw(nodes[c]), f'{c.name} event before retirement', 30)
        target.json('POST', '/canvas/invites')
        child_state = sup.status_of(client)[a.name]
        other_state = sup.status_of(client)[b.name]
        assert home.status('DELETE', '/canvas') == 403
        try:
            response, payload = target.call('DELETE', '/canvas')
        except (ConnectionResetError, http.client.IncompleteRead):
            # The supervisor can close its upstream after the commit but
            # before the acknowledgement is fully delivered.
            pass
        else:
            if response.status == 202:
                assert json.loads(payload) == {'status': 'retiring'}
            elif response.status == 503:
                assert json.loads(payload) == {'error': 'canvas_not_ready'}
            else:
                assert response.status == 502 and response.getheader('Server') == 'Caddy' and not payload, (
                    response.status, payload,
                )
        # A read-only request must immediately prove the first DELETE committed,
        # even if its acknowledgement was lost. A second DELETE cannot make
        # an uncommitted first attempt look successful.
        response, payload = raw(EDGE, 'GET', f'{target.prefix}/health')
        assert response.status == 410 and json.loads(payload)['code'] == 'canvas_retired'
        response, payload = target.call('DELETE', '/canvas')
        assert response.status == 410 and json.loads(payload)['code'] == 'canvas_retired'
        assert target.status('GET', '/me') == 410
        assert raw(EDGE, 'POST', f'{target.prefix}/webhooks/obsolete')[0].status == 410
        assert socket_status(EDGE, paths[target], login) == 410
        assert all(row['id'] != target.name for row in home.json('GET', '/canvases'))
        wait(streams[target].ended.is_set, 'retired event stream closed', 30)
        wait(sockets[target].ended.is_set, 'retired graph socket closed', 30)

        archived = CANVASES / '.retired' / target.name
        store = VOLUME / 'state/user.db'

        def quarantined():
            with closing(sqlite3.connect(f'file:{store}?mode=ro', uri=True)) as db:
                row = db.execute('SELECT quarantined_at FROM retired_canvases WHERE id=?', (target.name,)).fetchone()
                return row is not None and row[0] is not None

        wait(quarantined, 'durable retirement complete', 60)
        assert not target.root.exists() and archived.is_dir()
        assert archived.parent.stat().st_mode & 0o777 == 0o700
        assert (archived / 'workspace/shared/marker').read_text() == a.secret
        with closing(sqlite3.connect(f'file:{archived}/state/saturn.db?mode=ro', uri=True)) as db:
            assert db.execute('SELECT id FROM agents WHERE id=?', (nodes[target],)).fetchone() == (nodes[target],)
        assert (archived / 'state/viz.db').is_file()
        assert not sup.of_canvas(target.name)
        assert all(client.status(child_state[key], '/health') is None for key in ('api_port', 'viz_port'))
        assert sup.status_of(client)[b.name] == other_state
        for c in (home, sibling):
            assert c.json('GET', '/me')['id'] == me
            assert not streams[c].ended.is_set() and not sockets[c].ended.is_set()
            again = c.agent(f'still-live-{c.secret}')
            wait(lambda: streams[c].saw(again), f'{c.name} original event stream still live', 30)
            frame_count = len(sockets[c].frames)
            place(sockets[c], nodes[c], (2.5, -5.5))
            wait(lambda: any(f.get('type') == 'position_update' and f.get('node_id') == nodes[c]
                             and (f.get('x'), f.get('y')) == (2.5, -5.5)
                             for f in sockets[c].frames[frame_count:]),
                 f'{c.name} original graph socket still live', 30)
        print('SATURN_ISOLATION_RETIREMENT=PASS', flush=True)
    finally:
        for stream in streams.values():
            stream.close()
        for socket_ in sockets.values():
            socket_.close()


def recover_supervisor(client, active, me, stack):
    """Kill the working manager, not the packaged keeper or Default stack."""
    default = Canvas(client, 'default', EDGE)
    visible = Canvas(client, active.name, EDGE)
    victim = Canvas(client, create_canvas(client, 'retire-across-manager-exit'), EDGE)
    token = f'recovery-{active.secret}'
    node = visible.agent(token)
    (victim.root / 'workspace/shared/recovery-marker').write_text(victim.secret)

    def manager(canvas):
        launched_with = sup.processes()
        parents = set()
        for pid, (_, env) in launched_with.items():
            if env.get('SATURN_PATHS__CANVAS_ID') == canvas.name:
                with suppress(OSError, IndexError):
                    parents.add(sup.describe(pid)[3])
        binary = '/usr/local/bin/saturn-supervisor'
        return [pid for pid in parents if launched_with.get(pid, (None,))[0] == binary]

    def process_closed(fd):
        return bool(select.select([fd], [], [], 0)[0])

    def stopped(pid):
        return all(sup.describe(int(tid))[2] in ('T', 't', 'Z')
                   for tid in os.listdir(f'/proc/{pid}/task'))

    store = VOLUME / 'state/user.db'

    def quarantined():
        with closing(sqlite3.connect(f'file:{store}?mode=ro', uri=True)) as db:
            row = db.execute('SELECT quarantined_at FROM retired_canvases WHERE id=?', (victim.name,)).fetchone()
            return row is not None, row[0] if row else None

    [previous] = manager(active)
    assert manager(victim) == [previous]
    keeper = sup.describe(previous)[3]
    assert keeper != stack.pid and sup.describe(keeper)[3] == stack.pid
    old_state = sup.status_of(client)
    old_ports = {name: old_state[active.name][name] for name in ('api_port', 'viz_port')}
    original = {canvas.name: (canvas.root.stat().st_dev, canvas.root.stat().st_ino)
                for canvas in (active, victim)}
    retiring_api = old_state[victim.name]['api_port']
    archived = CANVASES / '.retired' / victim.name
    assert not archived.exists()
    default_stream = Stream(default)
    with ExitStack() as fds:
        def track(pid):
            fd = os.pidfd_open(pid)
            fds.callback(os.close, fd)
            return fd

        old = track(previous)
        kept = track(keeper)
        try:
            children = []
            found = sup.processes()
            for canvas in (active, victim):
                root = str(canvas.root)
                [viz] = [pid for pid, (exe, env) in found.items()
                         if exe == '/usr/local/bin/saturn-app-server' and
                         env.get('VIZ_DB_PATH') == f'{root}/state/viz.db']
                assert sup.describe(viz)[3] == previous
                # Saturn erases its original env block; identify it inside
                # the launch group rooted in its same-canvas entrypoint.
                [entrypoint] = [pid for pid in sup.of_canvas(canvas.name) if sup.describe(pid)[3] == previous]
                [runtime] = [pid for pid in sup.in_groups({os.getpgid(entrypoint)})
                             if sup.comm(pid) == 'saturn' and sup.describe(pid)[3] == entrypoint]
                children.extend((track(runtime), track(viz)))

                # The real sandbox scrubbed CANVAS_ID and detached its session.
                # Use the trusted readiness manifest to locate its PID 1 and
                # verify that the pidfd pins that exact worker, not a reused PID.
                manifest_key = hashlib.sha256(root.encode()).hexdigest()[:12]
                manifest_path = Path(f'/run/saturn-agent-ns-{manifest_key}.pid')
                manifest_stat = manifest_path.lstat()
                assert stat.S_ISREG(manifest_stat.st_mode) and manifest_stat.st_uid == 0
                assert stat.S_IMODE(manifest_stat.st_mode) == 0o600
                record = json.loads(manifest_path.read_text())
                assert record['version'] == 1 and record['root'] == f'{root}/agentroot/merged'
                init = record['pid']
                children.append(track(init))
                fields = Path(f'/proc/{init}/stat').read_text().rsplit(')', 1)[1].split()
                assert int(fields[19]) == record['start_time']
                assert all(os.readlink(f'/proc/{init}/ns/{ns}') != os.readlink(f'/proc/self/ns/{ns}')
                           for ns in ('user', 'mnt', 'pid', 'net'))
                detached = int(fields[1])
                children.append(track(detached))
                assert os.getsid(init) == os.getsid(detached) == detached != os.getsid(runtime)
            assert all(not process_closed(fd) for fd in [old, kept, *children])
            signal.pidfd_send_signal(old, signal.SIGSTOP)
            wait(lambda: stopped(previous), 'working supervisor stopped before retire commit', 15)
            # Call the real child handler over its disposable loopback port,
            # with the same Host, Origin and signed owner cookie Caddy would
            # forward. Only bypass the now-paused router, not the authorization.
            route = f'{victim.api}/canvas'
            response, body = raw(retiring_api, 'DELETE', route, headers={
                'Host': f'127.0.0.1:{EDGE}', 'Origin': f'http://127.0.0.1:{EDGE}',
                'Cookie': victim.client.cookie(EDGE, route)})
            assert (response.status, json.loads(body)) == (202, {'status': 'retiring'})
            assert quarantined() == (True, None) and victim.root.is_dir() and not archived.exists()
            assert all(not process_closed(fd) for fd in children), 'old workers stopped before crash'

            signal.pidfd_send_signal(old, signal.SIGKILL)
            wait(lambda: process_closed(old), 'old working supervisor died', 15)
            assert stack.poll() is None and not process_closed(kept)

            # When the proxy returns, the retired route must already be
            # denied. It may be unreachable while no working manager listens.
            observed = []

            def permanently_denied():
                status = client.status(EDGE, f'{victim.prefix}/health')
                observed.append(status)
                assert status in (None, 502, 503, 410), observed
                return status == 410

            wait(permanently_denied, 'retired route denied by replacement', 60)
            assert all(process_closed(fd) for fd in children), 'replacement accepted requests before old workers exited'
            wait(lambda: client.status(EDGE, f'{visible.prefix}/health') == 200,
                 'active canvas ready after unclean supervisor exit', 120)
            wait(lambda: quarantined()[1] is not None, 'retired root durably quarantined after crash', 60)
            assert all(process_closed(fd) for fd in children), 'an old child survived replacement'
            [current] = manager(active)
            assert sup.describe(current)[3] == keeper and current != previous
            assert {name: sup.status_of(client)[active.name][name] for name in old_ports} == old_ports
            assert (active.root.stat().st_dev, active.root.stat().st_ino) == original[active.name]
            assert node in json.dumps(visible.json('GET', '/agents')) and visible.json('GET', '/me')['id'] == me
            assert not victim.root.exists() and (archived.stat().st_dev, archived.stat().st_ino) == original[victim.name]
            assert (archived / 'workspace/shared/recovery-marker').read_text() == victim.secret
            assert not sup.of_canvas(victim.name)
            assert permanently_denied() and socket_status(EDGE, f'{victim.prefix}/ws', client.session()) == 410
            assert not default_stream.ended.is_set() and default.json('GET', '/me')['id'] == me
            fresh = default.agent('default survived supervisor replacement')
            wait(lambda: default_stream.saw(fresh), 'original Default stream still delivers', 30)
            print('SATURN_ISOLATION_SUPERVISOR_RECOVERY=PASS', flush=True)
        finally:
            if not process_closed(old):
                signal.pidfd_send_signal(old, signal.SIGCONT)
            default_stream.close()


def store_rows(store):
    with closing(sqlite3.connect(f'file:{store}?mode=ro', uri=True)) as db:
        names = [row[0] for row in db.execute("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")]
        return {name: sorted(map(repr, db.execute(f'SELECT * FROM "{name}"').fetchall())) for name in names}


def launched(canvas):
    """The environment the supervisor started `canvas`'s runtime entrypoint with.

    The runtime scrubs `SATURN_*` from its own environment once read; the
    entrypoint the supervisor launched it through keeps what it was given.
    """
    found = sup.processes()
    supervisor = {pid for pid, (exe, _) in found.items() if exe == '/usr/local/bin/saturn-supervisor'}
    children = []
    for pid, (_, env) in found.items():
        try:
            if env.get('SATURN_PATHS__CANVAS_ID') == canvas.name and sup.describe(pid)[3] in supervisor:
                children.append(env)
        except (OSError, IndexError):
            pass
    assert len(children) == 1, (canvas.name, len(children))
    return children[0]


def keys(a):
    """A runtime launched as the supervisor launches one, but under a key the shared store was not made with."""
    given = launched(a)
    store = given['SATURN_PATHS__USER_STORE']
    before = store_rows(store)
    for index, name in enumerate(('SATURN_CREDENTIALS__KEY', 'SATURN_SESSION__SECRET')):
        canvas = f'mismatch{index}'
        root = VOLUME / canvas
        env = dict(given, **{name: secrets.token_hex(32), 'SATURN_PATHS__DATA_ROOT': str(root),
                             'SATURN_PATHS__CANVAS_ID': canvas, 'SATURN_API__PORT': str(3290 + index),
                             'SATURN_API__PATH_PREFIX': f'/c/{canvas}'})
        assert env[name] != given[name]
        log = Path(f'/tmp/{canvas}.log')
        with open(log, 'wb') as out:
            process = subprocess.Popen(['/usr/local/bin/entrypoint.sh'], env=env, stdout=out, stderr=out,
                                       start_new_session=True)
        try:
            code = process.wait(240)
        finally:
            if process.poll() is None:
                os.killpg(process.pid, signal.SIGKILL)
                process.wait()
        said = log.read_text(errors='replace')
        assert code != 0 and 'FATAL: SATURN_CREDENTIALS__KEY/SESSION__SECRET does not match the shared user store' \
            in said, (name, code, said[-1500:])
        assert store_rows(store) == before, f'a runtime with a mismatched {name} changed the user store'
    print('SATURN_ISOLATION_KEYS=PASS', flush=True)


def prepare_replay_member(a):
    member = sup.Client()
    member_id = member.json(DEFAULT, 'POST', '/api/v1/login', {'display_name': 'replay-member'})['id']
    invited = Canvas(member, a.name)
    invite = a.json('POST', '/canvas/invites')
    invited.json('POST', '/canvas/invites/accept', {'token': invite['token']})
    return member.session(), member_id


def fly_replay_sockets(client, env, owner, a, b, login, member_id):
    """Real Caddy and child admission; only Fly's delivery of the header is simulated."""
    proof = secrets.token_hex(32)
    replay = f'instance=fixture;region=local;t=0;state={proof}'
    wrong = f'instance=fixture;region=local;t=0;state={secrets.token_hex(32)}'
    # Keep the fixture's managed sandbox mode; the hosted owner/proof supplies
    # admission here, not a launcher token or operator cookie.
    env = dict(env, SATURN_TENANT__OWNER=owner, SATURN_TENANT__EDGE_PROOF=proof,
               SATURN_EXTERNAL_PROTO='https')
    env.pop('SATURN_SELFHOST__OPERATOR_TOKEN', None)
    public_origin = f'https://127.0.0.1:{EDGE}'
    with running_stack(env, '/tmp/isolation-replay.log') as stack:
        wait(lambda: stack.poll() is None and client.status(EDGE, '/health') == 200, 'hosted Caddy', 300)
        wait(lambda: all(sup.status_of(client).get(c.name, {}).get('state') == 'ready' for c in (a, b)),
             'both hosted children ready', 120)
        path = f'/c/{a.name}'
        sibling = f'/c/{b.name}'

        def access(prefix, cookie=None, supplied=None, origin=None):
            headers = {'Origin': origin or public_origin, 'Sec-Fetch-Site': 'same-origin'}
            if cookie:
                headers['Cookie'] = cookie
            if supplied:
                headers['Fly-Replay-Src'] = supplied
            response, body = raw(EDGE, 'GET', f'{prefix}/api/v1/canvas/access', headers=headers)
            return response.status, body

        for prefix, cookie, supplied, origin, status, code in (
            (path, login, None, None, 403, b'edge_proof_required'),
            (path, login, wrong, None, 403, b'edge_proof_required'),
            (path, None, replay, None, 401, b'unauthorized'),
            (sibling, login, replay, None, 403, b'not_canvas_member'),
            (path, login, replay, 'https://foreign.example', 403, b'management_origin_required'),
        ):
            observed, body = access(prefix, cookie, supplied, origin)
            assert observed == status and code in body, (prefix, observed, code, body[:180])
            assert socket_status(EDGE, f'{prefix}/ws', cookie, supplied, origin or public_origin) == status, \
                (prefix, code)
        assert access(path, login, replay)[0] == 204
        live = Socket(EDGE, f'{path}/ws', login, replay, public_origin)
        try:
            expected = positions_in_db(a.root / 'state/viz.db')
            assert live.welcome['user_id'] == member_id and expected and live.placed() == expected
        finally:
            live.close()
    print('SATURN_ISOLATION_FLY_REPLAY_WS=PASS', flush=True)


@contextmanager
def running_stack(env, path):
    path = Path(path)
    with path.open('wb') as log:
        process = subprocess.Popen(['/usr/local/bin/entrypoint.sh'], env=env, stdout=log, stderr=log,
                                   start_new_session=True)
    try:
        yield process
    except BaseException:
        print(path.read_text(errors='replace')[-6000:], flush=True)
        raise
    finally:
        with suppress(ProcessLookupError):
            os.killpg(process.pid, signal.SIGTERM)
        try:
            process.wait(90)
        except subprocess.TimeoutExpired:
            # A stack that outlives its SIGTERM (#532): show what is still running and why.
            pids = map(int, filter(str.isdigit, os.listdir('/proc')))
            print('stack still running after SIGTERM', sup.described(pids), flush=True)
            print(path.read_text(errors='replace')[-6000:], flush=True)
            raise


def main():
    key = os.environ.get('SATURN_PROBE_APP_KEY', '')
    assert 'PRIVATE KEY' in key, 'SATURN_PROBE_APP_KEY must carry an RSA key for the GitHub App stand-in'
    Path('/app').mkdir(exist_ok=True)
    Path('/app/saturn.toml').write_text(two.TOML)
    # The real viz server, copied in by packaging-smoke: positions are its to keep.
    assert Path('/usr/local/bin/saturn-app-server').read_bytes()[:4] == b'\x7fELF', 'needs the real saturn-app-server'
    (SITE / 'assets').mkdir(parents=True, exist_ok=True)
    (SITE / 'index.html').write_text('<!doctype html><title>isolation-probe-site</title>'
                                     '<script src="/assets/probe.js"></script>\n')
    (SITE / 'assets/probe.js').write_text('window.probe = 1;\n')
    (SITE / 'assets/probe.wasm').write_bytes(b'\0asm\1\0\0\0')
    upstream = ThreadingHTTPServer(('127.0.0.1', two.LLM_PORT), Upstream)
    threading.Thread(target=upstream.serve_forever, daemon=True).start()
    env = {'PATH': os.environ['PATH'], 'ROLE': 'tenant', 'SATURN_SELFHOST__MANAGED_VM': 'true',
           'SATURN_DATABASE__VIZ_PATH': str(DEFAULT_VIZ),
           'SATURN_SELFHOST__OPERATOR_TOKEN': TOKEN, 'SATURN_SESSION__SECRET': secrets.token_hex(32),
           'SATURN_CREDENTIALS__KEY': secrets.token_hex(32), 'MOCK_API_KEY': 'not-a-real-key',
           'SATURN_GITHUB__API_BASE': f'http://127.0.0.1:{two.LLM_PORT}', 'SATURN_GITHUB__APP_ID': '4241',
           'SATURN_GITHUB__APP_SLUG': 'probe-app', 'SATURN_GITHUB__PRIVATE_KEY': key}
    client = sup.Client()
    try:
        with running_stack(env, '/tmp/isolation-stack.log') as stack:
            wait(lambda: stack.poll() is None and client.status(DEFAULT, '/health') == 200, 'default runtime', 300)
            wait(lambda: client.status(ROUTER, '/internal/status') == 200, 'supervisor')
            client.json(DEFAULT, 'POST', '/api/v1/login', {'display_name': 'probe', 'existing': True})
            client.json(DEFAULT, 'POST', '/api/v1/operator/session', {'token': TOKEN})
            me = client.json(DEFAULT, 'GET', '/api/v1/me')['id']
            default = Canvas(client, 'default', DEFAULT)

            a = Canvas(client, create_canvas(client, 'iso-a'))
            fresh, fresh_keys = a.json('GET', '/settings/system-prompt'), a.setting_keys()
            for customised in (default, a):
                customised.json('PUT', '/settings/system-prompt', {'value': f'customised-{customised.secret}'})
                assert customised.secret in json.dumps(customised.json('GET', '/settings/system-prompt'))
            b = defaults(client, default, a, fresh, fresh_keys, me)
            for canvas in (a, b):
                (canvas.root / 'workspace/shared/marker').write_text(canvas.secret)

            channels(a, b)
            sandbox(a, b, client)
            client_at_edge(client, a, b, me)
            positions(client, default, a, b, me)
            keys(a)
            hosted = '__Host-saturn_session' in client.cookies
            assert hosted or 'saturn_user' in client.cookies, 'unexpected fixture auth mode'
            retiring = Canvas(client, create_canvas(client, 'retirement-probe'))
            (retiring.root / 'workspace/shared/marker').write_text(retiring.secret)
            retirement(client, retiring, b, me)
            recover_supervisor(client, a, me, stack)
            if hosted:
                replay_member = prepare_replay_member(a)
        if hosted:
            fly_replay_sockets(client, env, me, a, b, *replay_member)
    finally:
        upstream.shutdown()


if __name__ == '__main__':
    main()
