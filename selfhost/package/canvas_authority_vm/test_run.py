import hashlib
import json
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from protocol import atomic_json
from run import Failed, build_image, cleanup, prepare_skopeo_certs, remove_owned_docker


class RunnerContractTests(unittest.TestCase):
    def state(self, root):
        return {'uid': os.getuid(), 'root_name': root.name, 'sha': 'a' * 40,
                'builder': 'owned-builder', 'container': 'owned-container', 'registry_port': 1234}

    def test_skopeo_trust_directory_excludes_registry_private_keys(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            tls = root / 'tls'
            tls.mkdir()
            for name, content in {'ca.crt': b'CA trust', 'ca.key': b'private CA',
                                  'server.crt': b'not a trust anchor', 'server.key': b'private server'}.items():
                (tls / name).write_bytes(content)
            certs = prepare_skopeo_certs(root)
            self.assertEqual(certs, root / 'skopeo-certs')
            self.assertEqual([path.name for path in certs.iterdir()], ['ca.crt'])
            self.assertEqual((certs / 'ca.crt').read_bytes(), (tls / 'ca.crt').read_bytes())
            self.assertEqual((tls / 'server.key').read_bytes(), b'private server')
            self.assertEqual(certs.stat().st_mode & 0o777, 0o700)

    def test_skopeo_config_is_exact_raw_blob_not_reformatted(self):
        # Significant whitespace makes reserialization break the digest contract.
        config = (b'{ "os":"linux", "architecture":"amd64", "config":{"Labels":'
                  b'{"org.opencontainers.image.revision":"' + b'a' * 40 + b'"}} }\n')
        manifest = json.dumps({'mediaType': 'application/vnd.oci.image.manifest.v1+json',
                               'config': {'digest': 'sha256:' + hashlib.sha256(config).hexdigest()},
                               'layers': [{'digest': 'sha256:' + 'b' * 64,
                                           'mediaType': 'application/vnd.oci.image.layer.v1.tar+gzip'}]}).encode()
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            with patch('run.command') as command, patch('run.fingerprint', return_value={'sha256': 'c' * 64, 'bytes': 1}), \
                    patch('run.output', side_effect=[manifest, config]) as output:
                result = build_image(root, self.state(root))
            config_command = output.call_args_list[1].args[0]
            copy_command = command.call_args_list[2].args[0]
            self.assertEqual(copy_command[copy_command.index('--dest-cert-dir') + 1], str(root / 'skopeo-certs'))
            for call in output.call_args_list:
                inspect = call.args[0]
                self.assertEqual(inspect[inspect.index('--cert-dir') + 1], str(root / 'skopeo-certs'))
            self.assertIn('--config', config_command)
            self.assertIn('--raw', config_command)
            self.assertEqual(result['image']['config_digest'], 'sha256:' + hashlib.sha256(config).hexdigest())
            state = json.loads((root / 'state.json').read_text())
            self.assertTrue(state['image'].endswith(result['image']['manifest_digest']))

    def test_cleanup_confirms_absence_without_removal(self):
        with patch('run.command') as command, patch('run.output', side_effect=[b'unrelated\n', b'default\n']):
            remove_owned_docker(Path('/owned'), self.state(Path('/owned')))
        self.assertEqual(command.call_args_list[0].args[0], ['docker', 'info'])
        self.assertEqual(command.call_count, 1)

    def test_cleanup_removes_only_owned_names_and_confirms(self):
        with patch('run.command') as command, patch('run.output', side_effect=[
                b'unrelated\nowned-container\n', b'unrelated\n', b'owned-builder\n', b'default\n']):
            remove_owned_docker(Path('/owned'), self.state(Path('/owned')))
        self.assertEqual([call.args[0] for call in command.call_args_list], [
            ['docker', 'info'], ['docker', 'rm', '-f', 'owned-container'],
            ['docker', 'buildx', 'rm', '-f', 'owned-builder']])

    def test_cleanup_errors_and_incomplete_removal_are_not_absence(self):
        with patch('run.command', side_effect=Failed('daemon_failed')):
            with self.assertRaises(Failed):
                remove_owned_docker(Path('/owned'), self.state(Path('/owned')))
        with patch('run.command'), patch('run.output', side_effect=Failed('list_failed')):
            with self.assertRaises(Failed):
                remove_owned_docker(Path('/owned'), self.state(Path('/owned')))
        with patch('run.command', side_effect=[None, Failed('remove_failed')]), \
                patch('run.output', return_value=b'owned-container\n'):
            with self.assertRaises(Failed):
                remove_owned_docker(Path('/owned'), self.state(Path('/owned')))
        with patch('run.command'), patch('run.output', side_effect=[b'owned-container\n', b'owned-container\n']):
            with self.assertRaises(Failed):
                remove_owned_docker(Path('/owned'), self.state(Path('/owned')))

    def test_cleanup_failure_retains_retry_state(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            atomic_json(root / 'state.json', self.state(root))
            with patch('run.remove_owned_docker', side_effect=Failed('remove_failed')):
                self.assertFalse(cleanup(root))
            self.assertTrue((root / 'state.json').is_file())


if __name__ == '__main__':
    unittest.main()
