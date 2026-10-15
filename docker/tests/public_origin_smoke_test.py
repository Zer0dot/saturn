#!/usr/bin/env python3
"""Portable public-origin harness regressions; fixtures are NOT VM proof."""
import contextlib
import http.server
from http.cookies import SimpleCookie
import importlib.util
import io
import json
import os
from pathlib import Path
import subprocess
import tempfile
import threading
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location('public_stack_smoke', ROOT / 'selfhost/package/verify-stack.py')
smoke = importlib.util.module_from_spec(spec)
spec.loader.exec_module(smoke)
TOKEN = 'a' * 64  # Synthetic fixture only.


class PublicOriginSmoke(unittest.TestCase):
    @contextlib.contextmanager
    def secrets(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            config = root / 'config'
            directory = config / 'saturn-selfhost'
            directory.mkdir(parents=True, mode=0o700)
            (directory / 'secrets.env').write_text('SATURN_SELFHOST__OPERATOR_TOKEN=' + TOKEN + '\n')
            (directory / 'secrets.env').chmod(0o600)
            with mock.patch.dict(os.environ, {'XDG_CONFIG_HOME': str(config)}), \
                    mock.patch.object(smoke.sys, 'platform', 'linux'):
                yield root

    @contextlib.contextmanager
    def server(self, mode='good'):
        stages = []
        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def response(self, status, body=b'{}', cookie=None):
                self.send_response(status)
                self.send_header('Content-Type', 'application/json')
                if cookie:
                    self.send_header('Set-Cookie', cookie)
                self.send_header('Content-Length', str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def identity(self):
                jar = SimpleCookie(); jar.load(self.headers.get('Cookie', ''))
                return {key: value.value for key, value in jar.items()}

            def do_POST(self):
                data = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
                host = self.headers['Host']
                public = host == 'isolation.invalid'
                expected = smoke.PUBLIC_ORIGIN if public else endpoint
                origin = self.headers.get('Origin')
                if host not in ('isolation.invalid', f'127.0.0.1:{self.server.server_port}') or origin != expected:
                    stages.append('origin-denied')
                    if mode == 'bad-opaque' and origin == 'null':
                        self.response(204)
                    else:
                        self.response(403)
                    return
                if self.path == '/api/v1/login':
                    self.response(200, b'{"id":"fixture-user"}',
                                  'saturn_user=fixture-user; Path=/; HttpOnly')
                elif self.path == '/api/v1/operator/session':
                    assert data['token'] == TOKEN
                    if mode == 'reflected-secret':
                        self.response(403, json.dumps({'secret': TOKEN}).encode())
                        return
                    capability = 'remote-cap' if public else 'local-cap'
                    secure = '; Secure' if public and mode != 'missing-secure' else ''
                    self.response(204, b'', 'saturn_operator=' + capability + '; Path=/api/v1; HttpOnly' + secure)
                else:
                    self.response(404)

            def do_GET(self):
                public = self.headers['Host'] == 'isolation.invalid'
                jar = self.identity()
                if 'saturn_user' not in jar:
                    stages.append('missing-identity')
                    self.response(401)
                    return
                expected = 'remote-cap' if public else 'local-cap'
                if jar.get('saturn_operator') != expected:
                    stages.append('missing-or-wrong-capability')
                    self.response(403)
                    return
                if self.path == '/api/v1/graph':
                    stages.append('public-management' if public else 'local-management')
                    self.response(200, b'{"nodes":[],"edges":[]}')
                elif self.path == '/api/v1/auth/github/app/new':
                    stages.append('guest-origin')
                    self.response(200, (smoke.PUBLIC_ORIGIN + '/api/v1/auth/github/callback').encode())
                else:
                    self.response(404)
        server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Handler)
        endpoint = f'http://127.0.0.1:{server.server_port}'
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield endpoint, stages
        finally:
            server.shutdown(); server.server_close(); thread.join(timeout=5)

    def test_public_and_local_capabilities_authority_and_origin_denials(self):
        with self.secrets() as root, self.server() as (endpoint, stages):
            smoke.public_origin_smoke(endpoint, root)
            self.assertIn('public-management', stages)
            self.assertIn('local-management', stages)
            self.assertIn('guest-origin', stages)
            self.assertIn('missing-identity', stages)
            self.assertEqual(stages.count('origin-denied'), 5)
            self.assertEqual(stages.count('missing-or-wrong-capability'), 3)

    def test_missing_secure_capability_cannot_pass(self):
        with self.secrets() as root, self.server('missing-secure') as (endpoint, _):
            with self.assertRaisesRegex(smoke.SmokeFailure, 'public-secure-capability'):
                smoke.public_origin_smoke(endpoint, root)

    def test_bad_opaque_policy_cannot_pass(self):
        with self.secrets() as root, self.server('bad-opaque') as (endpoint, _):
            with self.assertRaisesRegex(smoke.SmokeFailure, 'public-deny-opaque'):
                smoke.public_origin_smoke(endpoint, root)

    def test_reflected_credentials_never_reach_output(self):
        with self.secrets() as root, self.server('reflected-secret') as (endpoint, _):
            output, errors = io.StringIO(), io.StringIO()
            with mock.patch.object(smoke.sys, 'argv', ['verify-stack.py', '--origin', endpoint,
                                                       '--disposable-root', str(root), '--verify-public-origin']), \
                    mock.patch.object(smoke, 'smoke'), contextlib.redirect_stdout(output), \
                    contextlib.redirect_stderr(errors):
                self.assertEqual(smoke.main(), 1)
            self.assertEqual(errors.getvalue(), 'SATURN_STACK_SMOKE=FAIL (public-operator-exchange)\n')
            self.assertNotIn(TOKEN, output.getvalue() + errors.getvalue())
            self.assertNotIn('remote-cap', output.getvalue() + errors.getvalue())

    def test_public_fixture_cannot_change_network_destination(self):
        for endpoint in ('https://isolation.invalid', 'http://isolation.invalid:19000',
                         'http://127.0.0.1:19000/path', 'http://user@127.0.0.1:19000'):
            with self.assertRaises(smoke.SmokeFailure):
                smoke.public_origin_smoke(endpoint, '/unrelated')

    def test_boot_harness_sets_same_key_on_host_launcher_and_requires_public_probe(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            script = root / 'verify-isolation.sh'
            script.write_text((ROOT / 'selfhost/package/verify-isolation.sh').read_text())
            (root / 'verify-stack.py').write_text("import sys\nassert '--verify-public-origin' in sys.argv\nprint('SATURN_STACK_SMOKE=PASS')\n")
            launcher = root / 'launcher'
            launcher.write_text("""#!/usr/bin/env python3
import json, os, sys
with open(os.environ['CALLS'], 'a') as file:
 file.write(json.dumps({'cmd': sys.argv[1], 'url': os.environ.get('SATURN_API__EXTERNAL_BASE_URL'), 'args': sys.argv[1:]}) + '\\n')
if sys.argv[1] == 'logs': print('SATURN_ISOLATION_PROBE=PASS')
""")
            launcher.chmod(0o700)
            result = subprocess.run(['bash', str(script), str(launcher),
                                     'ghcr.io/zer0dot/saturn-tenant@sha256:' + 'b' * 64],
                                    env={**os.environ, 'HOME': temp, 'CALLS': str(root / 'calls'),
                                         'DOCKER_CONFIG': str(root / 'host-auth'),
                                         'SATURN_ISOLATION_EVIDENCE_DIR': str(root / 'evidence'),
                                         'SATURN_API__EXTERNAL_BASE_URL': 'https://live.invalid'},
                                    capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            calls = [json.loads(line) for line in (root / 'calls').read_text().splitlines()]
            self.assertEqual(calls[-1]['cmd'], 'down')
            self.assertEqual(calls[0]['cmd'], 'up')
            for call in calls:
                self.assertEqual(call['url'], smoke.PUBLIC_ORIGIN)
                self.assertNotIn(smoke.PUBLIC_ORIGIN, call['args'])


if __name__ == '__main__':
    unittest.main(verbosity=2)
