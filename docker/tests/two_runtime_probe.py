#!/usr/bin/env python3
"""Two real runtimes on one data volume: separate canvases, one shared user store.

Runs three phases: two unrelated runtimes, two runtimes sharing a user store
and skills catalog, and a pre-user-store database upgraded in place.
`--make-fixture` instead records that database with whatever binary is installed.
"""
import base64
import hashlib
import http.client
import json
import os
import re
import secrets
import shutil
import signal
import sqlite3
import subprocess
import sys
import threading
import time
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

VOLUME = Path('/data')
STORE = VOLUME / 'user/user.db'
CATALOG = VOLUME / 'catalog'
FIXTURE = Path('/opt/probe/pre-user-store')
# Fixed, public test values: the fixture's secrets are sealed under this key.
FIXTURE_KEY = '5a' * 32
GITHUB_LOGIN = 'probe-octocat'
# Tables the user store owns, and canvas tables it must never hold.
MOVED = {'users', 'sessions', 'retired_model_names', 'codex_auth', 'custom_providers', 'custom_models', 'github_app',
         'github_installation', 'github_pat', 'github_connection', 'skills'}
CANVAS_CORE = {'agents', 'agent_history', 'messages', 'callbacks', 'integrations', 'settings'}
PER_CANVAS = CANVAS_CORE | {'agent_history_seq', 'agent_integrations', 'agent_skills', 'credentials',
                            'github_repo_pool', 'github_agent_repo', 'ask_exchanges', 'ask_rounds', 'file_reads',
                            'rtk_canvas', 'rtk_observations', 'agent_host_grant'}
LLM_PORT = 3900
CONFIG = Path('/app/saturn.toml')
TOML = f'''[api]
host = "127.0.0.1"
[dispatcher]
poll_interval_ms = 50
default_model = "normal"
idle_timeout_secs = 86400
[tools.bash]
user = "agent"
[workspace]
enabled = true
[models.mock]
adapter = "openai"
model_name = "mock"
endpoint = "http://127.0.0.1:{LLM_PORT}/v1/"
api_key_env = "MOCK_API_KEY"
[tiers]
cheap = "mock"
normal = "mock"
powerful = "mock"
'''


def text_of(message):
    content = message.get('content')
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        return '\n'.join(p if isinstance(p, str) else str(p.get('text', '')) for p in content)
    return ''


class Model(BaseHTTPRequestHandler):
    """Stand-in provider: a user line `PROBE:<command>` becomes one bash call,
    and `TOOL:<name> <json arguments>` one call of that tool."""
    protocol_version = 'HTTP/1.1'

    def log_message(self, *args):
        pass

    def do_GET(self):
        # GitHub's `GET /user`, which validates a personal access token.
        payload = json.dumps({'login': GITHUB_LOGIN, 'id': 4242}).encode()
        self.send_response(200 if self.path == '/user' else 404)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        messages = body.get('messages', [])
        last_user = max((i for i, m in enumerate(messages) if m.get('role') == 'user'), default=-1)
        answered = any(m.get('role') == 'tool' for m in messages[last_user + 1:])
        said = '' if answered or last_user < 0 else text_of(messages[last_user])
        probe = re.search(r'PROBE:(.*)', said)
        call = ('bash', json.dumps({'command': probe[1].strip()})) if probe else None
        if tool := re.search(r'TOOL:(\w+) (.*)', said):
            call = (tool[1], tool[2].strip())
        probe = call
        delta = {'role': 'assistant', 'content': None if probe else 'done'}
        if probe:
            delta['tool_calls'] = [{'index': 0, 'id': f'call_{uuid.uuid4().hex}', 'type': 'function',
                                    'function': {'name': call[0], 'arguments': call[1]}}]
        finish = 'tool_calls' if probe else 'stop'
        head = {'id': f'chatcmpl-{uuid.uuid4().hex}', 'created': 0, 'model': body.get('model', 'mock')}
        if body.get('stream'):
            chunk = lambda d, f: 'data: ' + json.dumps({**head, 'object': 'chat.completion.chunk',
                                                        'choices': [{'index': 0, 'delta': d, 'finish_reason': f}]}) + '\n\n'
            payload = (chunk(delta, None) + chunk({}, finish) + 'data: [DONE]\n\n').encode()
            kind = 'text/event-stream'
        else:
            payload = json.dumps({**head, 'object': 'chat.completion',
                                  'choices': [{'index': 0, 'message': delta, 'finish_reason': finish}],
                                  'usage': {'prompt_tokens': 0, 'completion_tokens': 0, 'total_tokens': 0}}).encode()
            kind = 'application/json'
        self.send_response(200)
        self.send_header('Content-Type', kind)
        self.send_header('Content-Length', str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)


class Runtime:
    def __init__(self, name, port, **env):
        self.name, self.port = name, port
        self.env = {'SATURN_SESSION__SECRET': secrets.token_hex(32), 'SATURN_CREDENTIALS__KEY': secrets.token_hex(32),
                    **env}
        self.root = VOLUME / 'canvases' / name
        self.prefix = f'/c/{name}'
        self.api = f'{self.prefix}/api/v1'
        self.secret = secrets.token_hex(8)
        self.token = secrets.token_hex(32)
        self.origin = f'http://127.0.0.1:{port}'
        self.cookies = {}
        self.process = None
        self.events = []

    def launch(self):
        env = {'PATH': os.environ['PATH'], 'ROLE': 'runtime', 'SATURN_PATHS__DATA_ROOT': str(self.root),
               'SATURN_API__PORT': str(self.port), 'SATURN_API__PATH_PREFIX': self.prefix,
               'SATURN_SELFHOST__MANAGED_VM': 'true', 'SATURN_SELFHOST__OPERATOR_TOKEN': self.token,
               'SATURN_GITHUB__API_BASE': f'http://127.0.0.1:{LLM_PORT}', 'MOCK_API_KEY': 'not-a-real-key', **self.env}
        log = open(f'/tmp/runtime-{self.name}.log', 'wb')
        return subprocess.Popen(['/usr/local/bin/entrypoint.sh'], env=env, stdout=log, stderr=log,
                                start_new_session=True)

    def call(self, method, path, body=None, port=None):
        connection = http.client.HTTPConnection('127.0.0.1', port or self.port, timeout=30)
        headers = {'Cookie': self.cookie} if self.cookies else {}
        if method != 'GET':
            headers.update({'Content-Type': 'application/json', 'Origin': f'http://127.0.0.1:{port or self.port}'})
        connection.request(method, path, None if body is None else json.dumps(body), headers)
        response = connection.getresponse()
        raw = response.read()
        connection.close()
        return response, raw

    @property
    def cookie(self):
        return '; '.join(f'{name}={value}' for name, value in self.cookies.items())

    def sign_in(self, path, body):
        response, raw = self.call('POST', self.api + path, body)
        assert response.status < 300, (self.name, path, response.status, raw[:300])
        for header in response.headers.get_all('Set-Cookie'):
            name, value = header.split(';')[0].split('=', 1)
            self.cookies[name] = value

    def json(self, method, path, body=None):
        response, raw = self.call(method, self.api + path, body)
        assert response.status < 300, (self.name, method, path, response.status, raw[:300])
        return json.loads(raw) if raw else None

    def start(self):
        self.process = self.launch()
        deadline = time.monotonic() + 300
        while True:
            assert self.process.poll() is None and time.monotonic() < deadline, f'runtime {self.name} did not start'
            try:
                if self.call('GET', f'{self.prefix}/health')[0].status == 200:
                    break
            except OSError:
                pass
            time.sleep(0.5)
        self.cookies = {}
        self.sign_in('/login', {'display_name': 'probe', 'existing': True})
        self.login = dict(self.cookies)
        self.sign_in('/operator/session', {'token': self.token})
        assert isinstance(self.json('GET', '/agents'), list)
        (self.root / 'workspace/shared/marker').write_text(self.secret)

    def stop(self):
        os.killpg(self.process.pid, signal.SIGTERM)
        self.process.wait(60)
        time.sleep(2)

    def listen(self):
        def pump():
            connection = http.client.HTTPConnection('127.0.0.1', self.port)
            connection.request('GET', f'{self.api}/events', headers={'Cookie': self.cookie})
            response = connection.getresponse()
            assert response.status == 200, response.status
            self.events.append('')
            for line in response:
                self.events.append(line.decode(errors='replace'))
        threading.Thread(target=pump, daemon=True).start()
        wait(lambda: self.events, f'{self.name} event stream')

    def agent(self, title):
        return self.json('POST', '/agents', {'title': title})['id']

    def bash(self, agent, command, done):
        """Run `command` through this runtime's bash tool; return the agent's history."""
        assert '\n' not in command
        self.json('POST', f'/agents/{agent}/inbox', {'payload': f'PROBE:{command}'})
        history = lambda: json.dumps(self.json('GET', f'/agents/{agent}/history?limit=100'))
        wait(lambda: done in history(), f'{self.name} bash result', 180)
        return history()


def wait(ready, what, seconds=60):
    deadline = time.monotonic() + seconds
    while not ready():
        assert time.monotonic() < deadline, f'timed out: {what}'
        time.sleep(0.25)


def tree(top, *skip):
    """Every path under `top` outside `skip`; files carry size and mtime."""
    found = {}
    for base, dirs, files in os.walk(top):
        dirs[:] = [d for d in dirs if Path(base, d) not in skip]
        for name in dirs + files:
            path = os.path.join(base, name)
            st = os.lstat(path)
            found[path] = None if name in dirs and not os.path.islink(path) else (st.st_size, st.st_mtime_ns)
    return found


def tables(database):
    with sqlite3.connect(f'file:{database}?mode=ro', uri=True) as db:
        return {row[0] for row in db.execute("SELECT name FROM sqlite_master WHERE type = 'table'")}


def rows(database, *names):
    with sqlite3.connect(f'file:{database}?mode=ro', uri=True) as db:
        return {name: sorted(map(repr, db.execute(f'SELECT * FROM {name}'))) for name in names}


def skill(runtime, name, results=None, gate=None):
    if gate:
        gate.wait()
    status = runtime.call('POST', f'{runtime.api}/skills', {
        'name': name, 'description': f'probe skill by {runtime.name}', 'body': f'written by {runtime.name}\n'})[0].status
    if results is not None:
        results.append(status)
    return status


def user_level(runtime, store):
    """What a runtime reports of the user store, plus the store's own stable rows."""
    github = runtime.json('GET', '/auth/github/status')
    return {'user': runtime.json('GET', '/me')['id'], 'groq': runtime.json('GET', '/provider-keys')['groq'],
            'pat': (github['pat_configured'], github.get('pat_login'), github['pat_key_error']),
            'skills': sorted(s['name'] for s in runtime.json('GET', '/skills')),
            'store': rows(store, 'users', 'skills', 'github_pat', 'user_credentials')}


def seed_user_level(runtime, name):
    """One provider key, one GitHub token and one skill, set through the API."""
    assert runtime.call('POST', f'{runtime.api}/provider-keys', {'provider': 'groq', 'value': 'gsk-probe'})[0].status == 204
    response, raw = runtime.call('PUT', f'{runtime.api}/auth/github/pat', {'token': 'ghp_probe'})
    assert response.status == 200 and json.loads(raw)['login'] == GITHUB_LOGIN, (response.status, raw[:300])
    assert skill(runtime, name) < 300


def make_fixture():
    """Record a canvas database from before the user store, as text plus its skill files."""
    old = Runtime('old', 3905, SATURN_CREDENTIALS__KEY=FIXTURE_KEY)
    old.start()
    seed_user_level(old, 'fixture-skill')
    old.stop()
    shutil.rmtree(FIXTURE, ignore_errors=True)
    shutil.copytree(old.root / 'skills', FIXTURE / 'skills')
    with sqlite3.connect(old.root / 'state/saturn.db') as db:
        (FIXTURE / 'saturn.sql').write_text('\n'.join(db.iterdump()) + '\n')
    packed = subprocess.run(['tar', '-C', str(FIXTURE.parent), '-czf', '-', FIXTURE.name], check=True, capture_output=True)
    print('FIXTURE-BEGIN', base64.b64encode(packed.stdout).decode(), 'FIXTURE-END', sep='\n')


def upgrade():
    """A database written before the user store keeps its users, secrets and skills."""
    old = Runtime('old', 3905, SATURN_CREDENTIALS__KEY=FIXTURE_KEY)
    state = old.root / 'state'
    state.mkdir(parents=True, mode=0o700)
    shutil.copytree(FIXTURE / 'skills', old.root / 'skills')
    with sqlite3.connect(state / 'saturn.db') as db:
        db.executescript((FIXTURE / 'saturn.sql').read_text())
        before = tables(state / 'saturn.db')
        user = db.execute("SELECT id FROM users WHERE id != 'system'").fetchall()
    assert (MOVED - {'retired_model_names'}) | {'claude_auth'} <= before and len(user) == 1, 'the fixture is not a database from before the user store'
    seen = []
    for boot in range(3):
        old.start()
        seen.append(user_level(old, state / 'user.db'))
        old.stop()
    assert seen[0]['user'] == user[0][0], 'the upgrade lost the fixture user'
    assert seen[0]['groq'] is True and seen[0]['pat'] == (True, GITHUB_LOGIN, False), seen[0]
    assert seen[0]['skills'] == ['fixture-skill'] and all(seen[0]['store'].values()), seen[0]
    assert seen[1] == seen[0] and seen[2] == seen[0], 'a restart changed the upgraded user store'
    assert (old.root / 'skills/fixture-skill/SKILL.md').is_file()
    assert MOVED <= tables(state / 'user.db') and not MOVED & tables(state / 'saturn.db')


def shared():
    """Two canvases on one user store: one login, one set of secrets, one skills catalog."""
    common = {'SATURN_PATHS__USER_STORE': str(STORE), 'SATURN_SKILLS__DIR': str(CATALOG),
              'SATURN_SESSION__SECRET': secrets.token_hex(32), 'SATURN_CREDENTIALS__KEY': secrets.token_hex(32)}
    # GitHub's shared setup is changed from the default canvas only, so c is it.
    c, d = (Runtime(name, port, SATURN_PATHS__CANVAS_ID=canvas, **common)
            for name, canvas, port in (('c', 'default', 3903), ('d', 'd', 3904)))
    outside = tree(VOLUME, c.root, d.root, STORE.parent, CATALOG)
    c.start()
    d.start()
    assert stat_mode(STORE.parent) == 0o700 and STORE.is_file(), 'the user store directory is not core-only'

    seed_user_level(c, 'catalog-skill')
    assert d.json('GET', '/provider-keys')['groq'] is True, 'a provider key set on c is not visible on d'
    github = d.json('GET', '/auth/github/status')
    assert github['pat_configured'] and github.get('pat_login') == GITHUB_LOGIN and not github['pat_key_error'], github
    # d uses the token but can't replace it.
    stored = rows(STORE, 'github_pat')
    response, raw = d.call('PUT', f'{d.api}/auth/github/pat', {'token': 'ghp_from_d'})
    assert response.status == 409 and json.loads(raw)['code'] == 'github_default_canvas_only', (response.status, raw[:300])
    assert rows(STORE, 'github_pat') == stored, 'a PAT save refused on d changed the stored token'
    assert 'catalog-skill' in {s['name'] for s in d.json('GET', '/skills')}

    # The login made on c is the same user on d. Each runtime still wants its own
    # operator grant, so the visitor carries d's grant and c's login, not d's login.
    visitor = Runtime('d', d.port)
    visitor.cookies = {**{name: value for name, value in d.cookies.items() if name not in d.login}, **c.login}
    user = c.json('GET', '/me')['id']
    assert visitor.json('GET', '/me')['id'] == user == d.json('GET', '/me')['id']
    # A hosted login is a session of its own; an open login is the user id itself.
    assert set(c.login) == set(d.login) and (c.login != d.login or set(c.login.values()) == {user})

    for round_ in range(8):
        results, gate = [], threading.Barrier(2)
        racers = [threading.Thread(target=skill, args=(r, f'race-{round_}', results, gate)) for r in (c, d)]
        for racer in racers:
            racer.start()
        for racer in racers:
            racer.join()
        assert len([s for s in results if s < 300]) == 1 and 409 in results, f'skill race {round_}: {results}'
        assert (CATALOG / f'race-{round_}/SKILL.md').is_file()
    assert skill(d, 'catalog-skill') == 409

    for mine in (c, d):
        seen = mine.bash(mine.agent(f'store-{mine.name}'),
                         f'cat {STORE}; echo STORE=$?; test -e {STORE.parent}; echo DIR=$?; '
                         f'cat {CATALOG}/catalog-skill/SKILL.md; echo SKILL=$?; '
                         f'touch {CATALOG}/catalog-skill/SKILL.md {CATALOG}/new; echo WRITE=$?; '
                         f'ls {VOLUME}; echo END=$?', 'END=0')
        for expected in ('STORE=1', 'DIR=1', 'SKILL=0', 'written by c', 'WRITE=1'):
            assert expected in seen, f'{mine.name} agent and the user store or catalog ({expected} missing)'
        assert 'SQLite format 3' not in seen
    assert not (CATALOG / 'new').exists()

    c.stop()
    d.stop()
    store = tables(STORE)
    assert 'claude_auth' not in store
    assert MOVED <= store and not store & PER_CANVAS, f'user store tables: {sorted(store)}'
    for mine in (c, d):
        canvas = tables(mine.root / 'state/saturn.db')
        assert 'claude_auth' not in canvas
        assert CANVAS_CORE <= canvas and not canvas & MOVED, f'{mine.name} canvas tables: {sorted(canvas)}'
        assert not (mine.root / 'state/user.db').exists() and not any((mine.root / 'skills').glob('*/SKILL.md'))
    after = tree(VOLUME, c.root, d.root, STORE.parent, CATALOG)
    assert after == outside, f'writes outside the roots and the store: {sorted(set(after) ^ set(outside))[:20]}'


def stat_mode(path):
    return os.lstat(path).st_mode & 0o7777


def cross_read(mine, other):
    agent = mine.agent(f'reader-{mine.name}')
    seen = mine.bash(agent, f'cat {mine.root}/workspace/shared/marker; echo OWN=$?; '
                            f'cat {other.root}/workspace/shared/marker; echo OTHER=$?; '
                            f'test -e {other.root}; echo PRESENT=$?; ls {other.root}/state; echo STATE=$?; '
                            f'ls {VOLUME}/canvases; echo END=$?', 'END=0')
    assert mine.secret in seen and 'OWN=0' in seen, f'{mine.name} agent cannot read its own workspace'
    assert other.secret not in seen, f'{mine.name} agent read the {other.name} workspace'
    for expected in ('OTHER=1', 'PRESENT=1', 'STATE=2'):
        assert expected in seen, f'{mine.name} agent sees the {other.name} root ({expected} missing)'
    return agent


MQ_OPEN = "import ctypes; print('{label}', ctypes.CDLL(None).mq_open(b'/probe-{name}', 0) >= 0)"


def make_core_ipc():
    """IPC objects in the trusted core's namespace; no sandbox may see them."""
    subprocess.run(['ipcmk', '-M', '4096'], check=True, stdout=subprocess.DEVNULL)
    for directory in ('/dev/shm', '/dev/mqueue'):
        Path(directory, 'probe-core').touch()


def ipc_isolation(a, b):
    """SysV and POSIX IPC made in one sandbox is usable there and absent from the other."""
    for mine in (a, b):
        mine.bash(mine.agent(f'ipc-make-{mine.name}'),
                  f'ipcmk -M 4096 && ipcmk -S 1 && ipcmk -Q && touch /dev/mqueue/probe-{mine.name} '
                  f'&& echo {mine.secret} > /dev/shm/probe-{mine.name}; echo MADE=$?', 'MADE=0')
    for mine, other in ((a, b), (b, a)):
        checks = ''.join(f'test -e /dev/{kind}/probe-{name}; echo {label}_{kind.upper()}=$?; '
                         for label, name in (('PEER', other.name), ('CORE', 'core')) for kind in ('shm', 'mqueue'))
        opens = ''.join(f'python3 -c "{MQ_OPEN.format(label=label, name=name)}"; '
                        for label, name in (('OWN_OPEN', mine.name), ('PEER_OPEN', other.name), ('CORE_OPEN', 'core')))
        seen = mine.bash(mine.agent(f'ipc-view-{mine.name}'),
                         f"echo SYSV=$(ipcs -m -s -q | grep -c '^0x'); cat /dev/shm/probe-{mine.name}; "
                         f'{checks}{opens}echo VIEWED=$?', 'VIEWED=0')
        assert 'SYSV=3' in seen, f'{mine.name} sandbox does not see exactly its own SysV objects'
        assert mine.secret in seen and 'OWN_OPEN True' in seen, f'{mine.name} sandbox lost its own POSIX IPC'
        for label in ('PEER', 'CORE'):
            for expected in (f'{label}_SHM=1', f'{label}_MQUEUE=1', f'{label}_OPEN False'):
                assert expected in seen, f'{mine.name} sandbox shares IPC ({expected} missing)'


def main():
    a, b = Runtime('a', 3901), Runtime('b', 3902)
    CONFIG.write_text(TOML)
    (VOLUME / 'canvases').mkdir(exist_ok=True)
    outside = tree(VOLUME, a.root, b.root)
    server = ThreadingHTTPServer(('127.0.0.1', LLM_PORT), Model)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    if sys.argv[1:] == ['--make-fixture']:
        return make_fixture()

    a.start()
    alone = a.agent('alone-a')
    assert 'ALONE=1' in a.bash(alone, f'test -e {b.root}; echo ALONE=$?', 'ALONE=1')
    assert not b.root.exists(), 'runtime a wrote into the root of b before b existed'
    b.start()

    for mine, other in ((a, b), (b, a)):
        assert mine.call('GET', f'{mine.prefix}/health')[0].status == 200
        for path in (f'{other.prefix}/health', f'{other.api}/agents', f'{other.api}/login'):
            status = mine.call('POST' if path.endswith('login') else 'GET', path, port=mine.port)[0].status
            assert status == 404, f'runtime {mine.name} answered {path} with {status}'
        assert other.call('GET', f'{mine.api}/agents', port=mine.port)[0].status in (401, 403), \
            f'runtime {mine.name} accepted a session of {other.name}'

    a.listen()
    b.listen()
    ids = {a: cross_read(a, b), b: cross_read(b, a)}
    make_core_ipc()
    ipc_isolation(a, b)
    for mine, other in ((a, b), (b, a)):
        wait(lambda: ids[mine] in ''.join(mine.events), f'{mine.name} stream shows its own agent')
    time.sleep(2)
    for mine, other in ((a, b), (b, a)):
        stream = ''.join(mine.events)
        assert ids[other] not in stream and f'reader-{other.name}' not in stream, \
            f'{mine.name} stream carried an event of {other.name}'
        titles = {agent['title'] for agent in mine.json('GET', '/agents')}
        assert f'reader-{mine.name}' in titles and f'reader-{other.name}' not in titles, titles
        for path in ('state/saturn.db', 'state/logs', 'state/sqlite-tmp', 'uploads', 'skills', 'agentroot/merged',
                     f'workspace/agents/{ids[mine]}'):
            assert (mine.root / path).exists(), f'{mine.root}/{path} is missing'
        assert any((mine.root / 'state/logs').iterdir()), f'{mine.name} wrote no log under its root'
        assert not (mine.root / 'workspace/agents' / ids[other]).exists()
        digest = hashlib.sha256(str(mine.root).encode()).hexdigest()[:12]
        for suffix in ('pid', 'lock'):
            assert Path(f'/run/saturn-agent-ns-{digest}.{suffix}').is_file()
    assert not Path('/run/saturn-agent-ns.pid').exists(), 'a runtime used the default anchor'

    a.stop()
    frozen = tree(a.root)
    late = b.agent('late-b')
    assert 'LATE=0' in b.bash(late, f'ls {b.root}/workspace/shared/marker; echo LATE=$?', 'LATE=0')
    assert tree(a.root) == frozen, 'runtime b changed files under the root of a'
    b.stop()
    after = tree(VOLUME, a.root, b.root)
    assert after == outside, f'writes outside the canvas roots: {sorted(set(after) ^ set(outside))[:20]}'
    print('SATURN_TWO_RUNTIMES=PASS')
    shared()
    print('SATURN_SHARED_USER_STORE=PASS')
    upgrade()
    print('SATURN_USER_STORE_UPGRADE=PASS')


if __name__ == '__main__':
    try:
        main()
    except BaseException:
        for name in ('a', 'b', 'c', 'd', 'old'):
            log = Path(f'/tmp/runtime-{name}.log')
            if log.exists():
                sys.stderr.write(f'--- runtime {name} ---\n' + log.read_text(errors='replace')[-6000:])
        raise
