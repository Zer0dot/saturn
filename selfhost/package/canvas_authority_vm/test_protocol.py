import copy
import hashlib
import json
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from protocol import (atomic_json, capture_url, checked_browser_receipt, checked_image,
                      fingerprint, literal_sha)
from run import REQUIRED_CHECKS, launcher_env, port


class ProtocolTests(unittest.TestCase):
    def test_literal_source(self):
        self.assertEqual(literal_sha('a' * 40), 'a' * 40)
        for value in ('main', 'a' * 39, 'A' * 40, None, 'a' * 40 + '\n'):
            with self.assertRaises(ValueError):
                literal_sha(value)

    def test_capture_private_exact_origin_once(self):
        with tempfile.TemporaryDirectory() as directory:
            dest = Path(directory) / 'initial'
            url = 'http://localhost:8123#operator=' + 'x' * 32
            capture_url(url, 'http://localhost:8123', dest)
            self.assertEqual(dest.read_text(), url)
            self.assertEqual(dest.stat().st_mode & 0o777, 0o600)
            with self.assertRaises(FileExistsError):
                capture_url(url, 'http://localhost:8123', dest)

    def test_capture_rejects_other_origin_or_extra_authority(self):
        urls = ('http://evil.test:8123#operator=' + 'x' * 32,
                'http://localhost:8124#operator=' + 'x' * 32,
                'http://localhost:8123/c/child/#operator=' + 'x' * 32,
                'http://localhost:8123?leak=yes#operator=' + 'x' * 32,
                'http://localhost:8123#operator=x&invite=y',
                'http://localhost:8123#operator=' + 'x' * 32 + '&operator=y')
        with tempfile.TemporaryDirectory() as directory:
            for index, url in enumerate(urls):
                with self.assertRaises(ValueError):
                    capture_url(url, 'http://localhost:8123', Path(directory) / str(index))
            self.assertEqual(list(Path(directory).iterdir()), [])

    def test_closed_receipt_requires_every_real_check(self):
        valid = {'schema': 1, 'passed': True, 'chromium': '156.0.8078.4',
                 'served_wasm_sha256': 'b' * 64,
                 'checks': {name: True for name in REQUIRED_CHECKS}}
        self.assertEqual(checked_browser_receipt(valid, REQUIRED_CHECKS), valid['checks'])
        for mutate in (lambda r: r['checks'].pop(REQUIRED_CHECKS[0]),
                       lambda r: r['checks'].update(extra=True),
                       lambda r: r['checks'].update(launcher_default=1),
                       lambda r: r.update(passed=False),
                       lambda r: r.update(chromium='secret arbitrary text'),
                       lambda r: r.update(served_wasm_sha256='unknown')):
            raw = copy.deepcopy(valid)
            mutate(raw)
            with self.assertRaises(ValueError):
                checked_browser_receipt(raw, REQUIRED_CHECKS)

    def image(self, **overrides):
        config = {'os': 'linux', 'architecture': 'amd64', 'config': {'Labels': {
            'org.opencontainers.image.revision': 'a' * 40}}}
        config.update(overrides)
        raw_config = json.dumps(config).encode()
        manifest = {'mediaType': 'application/vnd.oci.image.manifest.v1+json',
                    'config': {'digest': 'sha256:' + hashlib.sha256(raw_config).hexdigest()},
                    'layers': [{'digest': 'sha256:' + 'b' * 64,
                                'mediaType': 'application/vnd.oci.image.layer.v1.tar+gzip'}]}
        return manifest, raw_config

    def test_image_exact_source_platform_config_digest_and_codec(self):
        manifest, config = self.image()
        result = checked_image(json.dumps(manifest).encode(), config, 'a' * 40)
        self.assertEqual(result['platform'], 'linux/amd64')
        self.assertTrue(result['manifest_digest'].startswith('sha256:'))
        for overrides in ({'architecture': 'arm64'}, {'config': {'Labels': {}}}):
            manifest, config = self.image(**overrides)
            with self.assertRaises(ValueError):
                checked_image(json.dumps(manifest).encode(), config, 'a' * 40)
        for mutate in (lambda r: r.update(mediaType='application/vnd.oci.image.index.v1+json'),
                       lambda r: r['config'].update(digest='sha256:' + 'f' * 64),
                       lambda r: r['layers'][0].update(mediaType='application/vnd.oci.image.layer.v1.tar+zstd')):
            manifest, config = self.image()
            mutate(manifest)
            with self.assertRaises(ValueError):
                checked_image(json.dumps(manifest).encode(), config, 'a' * 40)

    def test_atomic_receipt_and_fingerprint(self):
        with tempfile.TemporaryDirectory() as directory:
            dest = Path(directory) / 'receipt.json'
            atomic_json(dest, {'status': 'failed'})
            atomic_json(dest, {'status': 'passed'})
            self.assertEqual(json.loads(dest.read_text()), {'status': 'passed'})
            self.assertEqual(dest.stat().st_mode & 0o777, 0o600)
            self.assertEqual(fingerprint(dest)['bytes'], dest.stat().st_size)

    def test_launcher_never_inherits_host_credentials(self):
        with patch.dict(os.environ, {'GITHUB_TOKEN': 'do-not-forward', 'ANTHROPIC_API_KEY': 'no'}):
            env = launcher_env(Path('/owned'), {'image': '127.0.0.1:123/a@sha256:' + 'a' * 64,
                                               'app_port': 8123})
        self.assertNotIn('GITHUB_TOKEN', env)
        self.assertNotIn('ANTHROPIC_API_KEY', env)
        self.assertEqual(env['SATURN_CLAUDE_OAUTH'], '0')
        self.assertEqual(env['SATURN_CODEX_OAUTH'], '0')
        self.assertEqual(env['CANVAS_BASE_URL'], 'http://localhost:8123')
        self.assertEqual(env['SSL_CERT_FILE'], '/owned/tls/ca.crt')
        self.assertGreater(port(), 0)


if __name__ == '__main__':
    unittest.main()
