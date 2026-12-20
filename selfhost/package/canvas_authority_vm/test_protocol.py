import hashlib
import json
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from protocol import atomic_json, checked_image, literal_sha
from run import launcher_env, port


class ProtocolTests(unittest.TestCase):
    def test_literal_source(self):
        self.assertEqual(literal_sha('a' * 40), 'a' * 40)
        for value in ('main', 'a' * 39, 'A' * 40, None, 'a' * 40 + '\n'):
            with self.assertRaises(ValueError):
                literal_sha(value)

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

    def test_atomic_receipt(self):
        with tempfile.TemporaryDirectory() as directory:
            dest = Path(directory) / 'receipt.json'
            atomic_json(dest, {'status': 'failed'})
            atomic_json(dest, {'status': 'passed'})
            self.assertEqual(json.loads(dest.read_text()), {'status': 'passed'})
            self.assertEqual(dest.stat().st_mode & 0o777, 0o600)

    def test_launcher_never_inherits_host_credentials(self):
        with patch.dict(os.environ, {'GITHUB_TOKEN': 'do-not-forward', 'ANTHROPIC_API_KEY': 'no'}):
            env = launcher_env(Path('/owned'), {'image': '127.0.0.1:123/a@sha256:' + 'a' * 64,
                                               'app_port': 8123})
        self.assertNotIn('GITHUB_TOKEN', env)
        self.assertNotIn('ANTHROPIC_API_KEY', env)
        self.assertNotIn('DISPLAY', env)
        self.assertEqual(env['SATURN_CODEX_OAUTH'], '0')
        self.assertEqual(env['SATURN_PORT'], '8123')
        self.assertEqual(env['SSL_CERT_FILE'], '/owned/tls/ca.crt')
        self.assertGreater(port(), 0)


if __name__ == '__main__':
    unittest.main()
